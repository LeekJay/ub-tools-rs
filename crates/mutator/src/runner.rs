//! Run a project's tests, and decide the command for each language.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::path_util::{relative_posix, resolve_path};

/// Cached baseline key `(command_identity, working_directory_string)`.
pub type BaselineKey = (Vec<String>, String);
/// Cached baseline outcome `(passed, duration_seconds, failure_tail)`.
pub type BaselineEntry = (bool, f64, String);
/// Cache of baselines across files in a run.
pub type BaselineCache = HashMap<BaselineKey, BaselineEntry>;

/// Per-mutant timeout policy combining baseline-relative scaling and optional hard cap.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeoutPolicy {
    /// Multiplier over measured baseline duration (default 10.0, floor 2.0s).
    pub factor: f64,
    /// Hard upper bound in seconds from `--timeout <seconds>`.
    pub max_seconds: Option<f64>,
}

impl Default for TimeoutPolicy {
    fn default() -> Self {
        Self {
            factor: 10.0,
            max_seconds: None,
        }
    }
}

impl TimeoutPolicy {
    pub const FLOOR_SECONDS: f64 = 2.0;
    pub const MIN_SAFE_BASELINE_RATIO: f64 = 1.5;
    const PERSISTENT_BOOT_FLOOR_SECONDS: f64 = 30.0;
    const PERSISTENT_BOOT_DEFAULT_SECONDS: f64 = 60.0;

    /// Mutant execution timeout: `max(2.0, baseline * factor)`, capped by `max_seconds`.
    pub fn compute_mutant(&self, baseline_seconds: f64) -> f64 {
        let scaled = Self::FLOOR_SECONDS.max((baseline_seconds * self.factor).max(0.0));
        match self.max_seconds {
            Some(cap) => scaled.min(cap),
            None => scaled,
        }
    }

    /// Guard against mutant timeouts `<= baseline * 1.5`, which would otherwise cause guaranteed
    /// timeouts to silently pass as `KILLED` (`exit 0`).
    pub fn validate_against_baseline(&self, baseline_seconds: f64) -> Result<f64, String> {
        let mutant_timeout = self.compute_mutant(baseline_seconds);
        let min_safe = baseline_seconds * Self::MIN_SAFE_BASELINE_RATIO;
        if baseline_seconds > 0.0 && mutant_timeout <= min_safe {
            let cap_desc = self
                .max_seconds
                .map(|c| format!("--timeout {c:.1}s"))
                .unwrap_or_else(|| format!("--timeout-factor {:.2}", self.factor));
            return Err(format!(
                "Unsafe mutant timeout ({mutant_timeout:.1}s via {cap_desc}) is <= {:.1}x measured baseline ({baseline_seconds:.1}s; requires > {min_safe:.1}s). Refusing to run mutants because guaranteed timeouts would silently pass as KILLED (false PASS). Raise --timeout or narrow test scope.",
                Self::MIN_SAFE_BASELINE_RATIO
            ));
        }
        Ok(mutant_timeout)
    }

    /// Generous cold-boot timeout for persistent Vitest startup so a tight `--timeout`
    /// never kills cold config/Vite loading.
    pub fn persistent_boot(&self) -> f64 {
        match self.max_seconds {
            Some(cap) => Self::PERSISTENT_BOOT_FLOOR_SECONDS.max(cap * 2.0),
            None => Self::PERSISTENT_BOOT_DEFAULT_SECONDS,
        }
    }
}

/// Whether persistent per-worker runners may be used (`--no-persistent-runner`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PersistentRunnerMode {
    #[default]
    Auto,
    Disabled,
}

/// Execution mode for zero-overlay in-memory Vitest Mutant Schemata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SchemataMode {
    /// Default: in-memory Mutant Schemata with `isolate: false` + state guard + canary auto-fallback.
    #[default]
    Auto,
    /// In-memory Mutant Schemata with explicit `isolate: true` (`--isolate`).
    Isolated,
    /// Opt out of Schemata and use disk-overlay workers (`--no-schemata`).
    Disabled,
}

/// Either a shell command string (`--test-command`) or an argument vector.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Command {
    Shell(String),
    Argv(Vec<String>),
}

pub(crate) fn command_key(command: &Command) -> Vec<String> {
    match command {
        Command::Shell(s) => vec!["sh".to_string(), s.clone()],
        Command::Argv(args) => std::iter::once("argv".to_string())
            .chain(args.iter().cloned())
            .collect(),
    }
}

/// Discriminated test execution strategy for a single source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TestPlan {
    Subprocess {
        command: Command,
        cwd: PathBuf,
    },
    PythonPersistent {
        command: Command,
        cwd: PathBuf,
    },
    RustSchemata {
        command: Command,
        cwd: PathBuf,
    },
    VitestPersistent {
        config: Box<crate::vitest::VitestConfig>,
        fallback: Command,
        unfiltered_fallback: Command,
        cwd: PathBuf,
    },
}

impl TestPlan {
    pub(crate) fn subprocess(command: Command, cwd: PathBuf) -> Self {
        Self::Subprocess { command, cwd }
    }
}

/// Inputs for Vitest-aware test planning.
pub(crate) struct TestPlanRequest<'a> {
    pub root: &'a Path,
    pub source: &'a Path,
    pub language: &'a str,
    pub override_cmd: Option<&'a str>,
    pub importers: &'a HashSet<String>,
    pub persistent_mode: PersistentRunnerMode,
    pub allows_persistent: bool,
}

/// Output and status from running one command.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandResult {
    pub code: i32,
    pub timed_out: bool,
    pub seconds: f64,
    pub output: String,
}

fn worker_home(cwd: &Path) -> Option<PathBuf> {
    for candidate in cwd.ancestors() {
        let Some(name) = candidate.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("worker-") {
            continue;
        }
        let Some(parent) = candidate.parent() else {
            continue;
        };
        let Some(parent_name) = parent.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !parent_name.starts_with("run-") {
            continue;
        }
        if parent
            .parent()
            .and_then(|gp| gp.file_name())
            .and_then(|n| n.to_str())
            == Some("mutation-workers")
        {
            return Some(candidate.to_path_buf());
        }
    }
    None
}

fn source_entries(cwd: &Path, worker: &Path) -> Vec<OsString> {
    let candidates = [
        cwd.join("src"),
        cwd.to_path_buf(),
        worker.join("src"),
        worker.to_path_buf(),
    ];
    let mut found = Vec::new();
    for directory in candidates {
        let os = directory.as_os_str().to_os_string();
        if found.contains(&os) {
            continue;
        }
        if directory.is_dir() {
            found.push(os);
        }
    }
    found
}

fn prefer_worker_sources(cwd: &Path, environment: &mut HashMap<OsString, OsString>) {
    let Some(worker) = worker_home(cwd) else {
        return;
    };
    let mut entries = source_entries(cwd, &worker);
    if entries.is_empty() {
        return;
    }
    if let Some(current) = environment.get(std::ffi::OsStr::new("PYTHONPATH"))
        && !current.is_empty()
    {
        entries.push(current.clone());
    }
    if let Ok(joined) = std::env::join_paths(entries) {
        environment.insert(OsString::from("PYTHONPATH"), joined);
    }
}

/// Render a command for display; argument vectors are POSIX shell-quoted.
pub fn display_command(command: &Command) -> String {
    match command {
        Command::Shell(s) => s.clone(),
        Command::Argv(parts) => parts
            .iter()
            .map(|part| shlex_quote(part))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn shlex_quote(part: &str) -> String {
    if part.is_empty() {
        return "''".to_string();
    }
    let safe = part.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        return part.to_string();
    }
    format!("'{}'", part.replace('\'', "'\"'\"'"))
}

const OUTPUT_CAPTURE_LIMIT_BYTES: usize = 4 * 1024 * 1024;
const TIMEOUT_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(250);
const NORMAL_PIPE_MAX_DRAIN: Duration = Duration::from_secs(2);
const POST_KILL_WAIT_LIMIT: Duration = Duration::from_millis(500);

pub(crate) fn apply_process_group(cmd: &mut ProcessCommand) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(ub_runtime::child_creation_flags(CREATE_NEW_PROCESS_GROUP));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

pub(crate) fn terminate_process_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(windows)]
    {
        let _ = ProcessCommand::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
    }
    #[cfg(unix)]
    {
        let _ = ProcessCommand::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
    }
}

fn check_candidate_file(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    }
    #[cfg(windows)]
    {
        if path.extension().is_none() {
            let exts: Vec<String> = std::env::var("PATHEXT")
                .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
                .split(';')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase())
                .collect();
            let base = path.to_string_lossy();
            for ext in &exts {
                let with_ext = PathBuf::from(format!("{base}{ext}"));
                if with_ext.is_file() {
                    return Some(std::path::absolute(&with_ext).unwrap_or(with_ext));
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
    None
}

/// Resolve an executable name or relative path against `cwd` and `PATH` (including Windows `PATHEXT`).
pub(crate) fn which_program(name: &str, cwd: &Path) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let candidate = Path::new(name);
    if candidate.is_absolute() {
        return check_candidate_file(candidate);
    }
    if candidate.components().count() > 1 {
        return check_candidate_file(&cwd.join(candidate));
    }
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        if let Some(found) = check_candidate_file(&dir.join(name)) {
            return Some(found);
        }
    }
    None
}

#[cfg(windows)]
fn resolve_windows_comspec(comspec: Option<OsString>, system_root: Option<OsString>) -> OsString {
    comspec
        .filter(|v| !v.is_empty())
        .or_else(|| system_root.map(|root| PathBuf::from(root).join("System32").join("cmd.exe").into()))
        .unwrap_or_else(|| OsString::from("cmd.exe"))
}

#[cfg(windows)]
fn windows_comspec() -> OsString {
    resolve_windows_comspec(std::env::var_os("ComSpec"), std::env::var_os("SystemRoot"))
}

#[cfg(windows)]
fn is_windows_batch_shim(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

fn build_process_command(command: &Command, cwd: &Path) -> ProcessCommand {
    match command {
        Command::Argv(args) => {
            if args.is_empty() {
                return ProcessCommand::new("");
            }
            #[cfg(windows)]
            {
                if let Some(resolved) = which_program(&args[0], cwd) {
                    if is_windows_batch_shim(&resolved) {
                        let mut proc = ProcessCommand::new(windows_comspec());
                        proc.args(["/d", "/c"]).arg(&resolved).args(&args[1..]);
                        return proc;
                    }
                    let mut proc = ProcessCommand::new(resolved);
                    proc.args(&args[1..]);
                    return proc;
                }
            }
            #[cfg(not(windows))]
            let _ = cwd;
            let mut proc = ProcessCommand::new(&args[0]);
            proc.args(&args[1..]);
            proc
        }
        Command::Shell(cmd) => {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let mut proc = ProcessCommand::new(windows_comspec());
                proc.raw_arg(format!("/c \"{cmd}\""));
                proc
            }
            #[cfg(not(windows))]
            {
                let mut proc = ProcessCommand::new("/bin/sh");
                proc.arg("-c").arg(cmd);
                proc
            }
        }
    }
}

fn reap_bounded_with<E>(max_wait: Duration, mut try_exited: impl FnMut() -> Result<bool, E>) {
    let deadline = Instant::now() + max_wait;
    let mut sleep_ms = 2u64;
    loop {
        match try_exited() {
            Ok(true) | Err(_) => return,
            Ok(false) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(sleep_ms)));
                sleep_ms = (sleep_ms * 2).min(20);
            }
        }
    }
}

pub(crate) fn reap_bounded(child: &mut Child, max_wait: Duration) {
    reap_bounded_with(max_wait, || child.try_wait().map(|status| status.is_some()));
}

fn wait_with_timeout(child: &mut Child, timeout: Option<f64>) -> (i32, bool) {
    let Some(secs) = timeout else {
        let code = child
            .wait()
            .ok()
            .and_then(|status| status.code())
            .unwrap_or(1);
        return (code, false);
    };

    let deadline = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
    let mut sleep_ms = 1u64;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (status.code().unwrap_or(1), false),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    terminate_process_tree(child);
                    reap_bounded(child, POST_KILL_WAIT_LIMIT);
                    return (124, true);
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(Duration::from_millis(sleep_ms)));
                sleep_ms = (sleep_ms * 2).min(15);
            }
            Err(_) => {
                reap_bounded(child, POST_KILL_WAIT_LIMIT);
                return (1, false);
            }
        }
    }
}

struct PipeCapture {
    bytes: Arc<Mutex<Vec<u8>>>,
    eof_rx: mpsc::Receiver<()>,
    reader_thread: std::thread::JoinHandle<()>,
}

fn spawn_pipe_capture_with_limit(mut reader: std::io::PipeReader, limit: usize) -> PipeCapture {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let bytes_ref = Arc::clone(&bytes);
    let (eof_tx, eof_rx) = mpsc::channel::<()>();
    let reader_thread = std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut guard = bytes_ref.lock().unwrap_or_else(|e| e.into_inner());
                    let room = limit.saturating_sub(guard.len());
                    guard.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
        }
        let _ = eof_tx.send(());
    });
    PipeCapture {
        bytes,
        eof_rx,
        reader_thread,
    }
}

fn spawn_pipe_capture(reader: std::io::PipeReader) -> PipeCapture {
    spawn_pipe_capture_with_limit(reader, OUTPUT_CAPTURE_LIMIT_BYTES)
}

fn finish_pipe_capture(capture: PipeCapture, child: &mut Child, timed_out: bool) -> (String, bool) {
    let PipeCapture {
        bytes,
        eof_rx,
        reader_thread,
    } = capture;
    let drained = if timed_out {
        !matches!(
            eof_rx.recv_timeout(TIMEOUT_PIPE_DRAIN_GRACE),
            Err(mpsc::RecvTimeoutError::Timeout)
        )
    } else if !matches!(
        eof_rx.recv_timeout(NORMAL_PIPE_MAX_DRAIN),
        Err(mpsc::RecvTimeoutError::Timeout)
    ) {
        true
    } else {
        terminate_process_tree(child);
        reap_bounded(child, POST_KILL_WAIT_LIMIT);
        !matches!(
            eof_rx.recv_timeout(TIMEOUT_PIPE_DRAIN_GRACE),
            Err(mpsc::RecvTimeoutError::Timeout)
        )
    };
    if drained {
        let _ = reader_thread.join();
    } else {
        // An orphaned grandchild holds the write end open; detach instead of blocking past timeout.
        drop(reader_thread);
    }
    let snapshot = bytes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    (String::from_utf8_lossy(&snapshot).into_owned(), drained)
}

/// Trait abstracting test execution for `workers` and `engine` unit testing.
pub trait Runner {
    fn is_verbose(&self) -> bool;
    fn run(&self, command: &Command, cwd: &Path, timeout: Option<f64>) -> CommandResult;

    /// Real OS runners override to `true`; test doubles default to `false` so unit tests never spawn Node.
    fn allows_persistent_sessions(&self) -> bool {
        false
    }
}

/// Real subprocess runner with process-tree timeout killing.
#[derive(Debug, Clone, Default)]
pub struct CommandRunner {
    pub verbose: bool,
}

impl CommandRunner {
    pub fn new(verbose: bool) -> Self {
        Self { verbose }
    }
}

fn is_cargo_command(command: &Command) -> bool {
    match command {
        Command::Argv(args) => args.first().is_some_and(|prog| {
            Path::new(prog)
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem.eq_ignore_ascii_case("cargo"))
        }),
        Command::Shell(text) => {
            let first = text.split_whitespace().next().unwrap_or("");
            Path::new(first)
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem.eq_ignore_ascii_case("cargo"))
        }
    }
}

fn env_var_non_empty(env: &HashMap<OsString, OsString>, key: &str) -> bool {
    env.get(std::ffi::OsStr::new(key))
        .and_then(|v| v.to_str())
        .is_some_and(|s| !s.trim().is_empty())
}

fn maybe_cap_cargo_build_jobs(command: &Command, env: &mut HashMap<OsString, OsString>) {
    if !is_cargo_command(command) {
        return;
    }
    if env_var_non_empty(env, "CARGO_BUILD_JOBS")
        || env_var_non_empty(env, "UB_TOOLS_RUST_BUILD_JOBS")
    {
        return;
    }
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let jobs = (cores / 2).clamp(1, 2).to_string();
    env.insert(OsString::from("CARGO_BUILD_JOBS"), OsString::from(jobs));
}

impl Runner for CommandRunner {
    fn is_verbose(&self) -> bool {
        self.verbose
    }

    fn allows_persistent_sessions(&self) -> bool {
        true
    }

    fn run(&self, command: &Command, cwd: &Path, timeout: Option<f64>) -> CommandResult {
        if self.verbose {
            eprintln!("+ ({}) {}", cwd.display(), display_command(command));
        }
        let started = Instant::now();
        let mut environment: HashMap<OsString, OsString> = std::env::vars_os().collect();
        environment.insert(
            OsString::from("PYTHONDONTWRITEBYTECODE"),
            OsString::from("1"),
        );
        maybe_cap_cargo_build_jobs(command, &mut environment);
        prefer_worker_sources(cwd, &mut environment);

        let Ok((reader, writer)) = std::io::pipe() else {
            return CommandResult {
                code: 127,
                timed_out: false,
                seconds: started.elapsed().as_secs_f64(),
                output: "failed to create output pipe".to_string(),
            };
        };
        let Ok(writer_err) = writer.try_clone() else {
            return CommandResult {
                code: 127,
                timed_out: false,
                seconds: started.elapsed().as_secs_f64(),
                output: "failed to clone pipe writer".to_string(),
            };
        };

        let mut proc = build_process_command(command, cwd);
        proc.current_dir(cwd)
            .env_clear()
            .envs(environment)
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer))
            .stderr(Stdio::from(writer_err));
        apply_process_group(&mut proc);

        let mut child = match proc.spawn() {
            Ok(child) => child,
            Err(exc) => {
                return CommandResult {
                    code: 127,
                    timed_out: false,
                    seconds: started.elapsed().as_secs_f64(),
                    output: exc.to_string(),
                };
            }
        };
        // Drop parent's pipe write ends by dropping `proc` so EOF arrives once child exits.
        drop(proc);

        let capture = spawn_pipe_capture(reader);
        let (code, timed_out) = wait_with_timeout(&mut child, timeout);
        let (output, _drained) = finish_pipe_capture(capture, &mut child, timed_out);
        CommandResult {
            code,
            timed_out,
            seconds: started.elapsed().as_secs_f64(),
            output,
        }
    }
}

/// Walk upward from `start` until a directory containing `marker` is found, stopping at `stop`.
pub fn nearest(start: &Path, marker: &str, stop: &Path) -> Option<PathBuf> {
    let base = if start.is_dir() {
        start
    } else {
        start.parent().unwrap_or(start)
    };
    let stop_resolved = resolve_path(stop);
    let mut current = resolve_path(base);
    loop {
        if current.join(marker).is_file() {
            return Some(current);
        }
        if current == stop_resolved {
            return None;
        }
        let parent = current.parent()?;
        if parent == current {
            return None;
        }
        current = parent.to_path_buf();
    }
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Determine Clojure test command in `directory`.
pub fn clojure_command(directory: &Path) -> Vec<String> {
    let deps = directory.join("deps.edn");
    let bb = directory.join("bb.edn");
    if bb.is_file() && !deps.is_file() {
        let text = read_text(&bb);
        if text.contains("spec") {
            return vec!["bb", "spec", "--tag", "~no-mutate"]
                .into_iter()
                .map(str::to_string)
                .collect();
        }
        return vec!["bb", "test"].into_iter().map(str::to_string).collect();
    }
    let text = read_text(&deps);
    if text.contains(":spec") && text.contains("speclj") {
        return vec!["clj", "-M:spec", "--tag", "~no-mutate"]
            .into_iter()
            .map(str::to_string)
            .collect();
    }
    if text.contains(":spec") {
        return vec!["clj", "-M:spec"]
            .into_iter()
            .map(str::to_string)
            .collect();
    }
    vec!["clj", "-M:test"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn interpreter_path(directory: &Path, name: &str, windows: bool) -> PathBuf {
    let path = if windows {
        directory.join(name).join("Scripts").join("python.exe")
    } else {
        directory.join(name).join("bin").join("python")
    };
    std::path::absolute(&path).unwrap_or(path)
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn fallback_python() -> String {
    #[cfg(windows)]
    {
        "python".to_string()
    }
    #[cfg(not(windows))]
    {
        "python3".to_string()
    }
}

fn project_interpreter(directory: &Path) -> String {
    let windows = cfg!(windows);
    for name in [".venv", "venv"] {
        let candidate = interpreter_path(directory, name, windows);
        if is_executable_file(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    fallback_python()
}

/// Determine Python test command in `directory`, preferring `.venv`/`venv` Python.
pub fn python_command(directory: &Path) -> Vec<String> {
    let interpreter = project_interpreter(directory);
    let pyproject = read_text(&directory.join("pyproject.toml"));
    let has_pytest = directory.join("pytest.ini").is_file()
        || directory.join("conftest.py").is_file()
        || pyproject.contains("pytest")
        || (directory.join("setup.cfg").is_file()
            && read_text(&directory.join("setup.cfg")).contains("pytest"));
    if has_pytest {
        vec![interpreter, "-m".into(), "pytest".into(), "-x".into()]
    } else {
        vec![
            interpreter,
            "-m".into(),
            "unittest".into(),
            "discover".into(),
        ]
    }
}

fn nearest_marker(source: &Path, root: &Path, markers: &[&str]) -> PathBuf {
    for marker in markers {
        if let Some(found) = nearest(source, marker, root) {
            return found;
        }
    }
    root.to_path_buf()
}

fn go_package(directory: &Path, source: &Path) -> String {
    let parent = source.parent().unwrap_or(source);
    let Some(rel) = relative_posix(parent, directory) else {
        return ".".to_string();
    };
    if rel.is_empty() || rel == "." {
        ".".to_string()
    } else {
        format!("./{rel}")
    }
}

fn default_language_test_plan(root: &Path, source: &Path, language: &str) -> (Command, PathBuf) {
    match language {
        "clojure" => {
            let dir = nearest_marker(source, root, &["deps.edn", "bb.edn"]);
            (Command::Argv(clojure_command(&dir)), dir)
        }
        "java" => {
            let dir = nearest_marker(source, root, &["pom.xml"]);
            (
                Command::Argv(
                    ["mvn", "-q", "test", "-DexcludeTags=no-mutate"]
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                ),
                dir,
            )
        }
        "go" => {
            let dir = nearest_marker(source, root, &["go.mod"]);
            let pkg = go_package(&dir, source);
            (
                Command::Argv(vec!["go".into(), "test".into(), "-count=1".into(), pkg]),
                dir,
            )
        }
        "typescript" | "vue" => {
            let dir = nearest_marker(source, root, &["package.json"]);
            (Command::Argv(vec!["npm".into(), "test".into()]), dir)
        }
        "rust" => {
            let dir = nearest_marker(source, root, &["Cargo.toml"]);
            (Command::Argv(vec!["cargo".into(), "test".into()]), dir)
        }
        "python" => {
            let dir = nearest_marker(
                source,
                root,
                &["pyproject.toml", "pytest.ini", "setup.cfg"],
            );
            (Command::Argv(python_command(&dir)), dir)
        }
        _ => (Command::Argv(vec!["false".into()]), root.to_path_buf()),
    }
}

/// Compute the test command and working directory for a source file.
///
/// Swift projects delegate discovery to `xcode_finder` (`crapper::runners`).
pub fn test_plan_with<F>(
    root: &Path,
    source: &Path,
    language: &str,
    override_cmd: Option<&str>,
    xcode_scheme: Option<&str>,
    xcode_destination: Option<&str>,
    swift_resolver: F,
) -> (Command, PathBuf)
where
    F: FnOnce(&Path, &Path, Option<&str>, Option<&str>) -> (Command, PathBuf),
{
    let root = resolve_path(root);
    if let Some(cmd) = override_cmd
        && !cmd.is_empty()
    {
        return (Command::Shell(cmd.to_string()), root);
    }
    if language == "swift" {
        return swift_resolver(
            &root,
            &resolve_path(source),
            xcode_scheme,
            xcode_destination,
        );
    }
    default_language_test_plan(&root, source, language)
}

/// Helper building an `xcodebuild` command once Swift package/project resolution is available.
pub fn xcode_command(
    project: &Path,
    scheme: Option<&str>,
    destination: Option<&str>,
    schemes: &[String],
) -> Vec<String> {
    let flag = if project.extension().and_then(|e| e.to_str()) == Some("xcworkspace") {
        "-workspace"
    } else {
        "-project"
    };
    let chosen_scheme = match scheme {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => schemes.first().cloned().unwrap_or_else(|| {
            project
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        }),
    };
    let mut cmd = vec![
        "xcodebuild".to_string(),
        "test".to_string(),
        flag.to_string(),
        project
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string(),
        "-scheme".to_string(),
        chosen_scheme,
    ];
    if let Some(dest) = destination
        && !dest.is_empty()
    {
        cmd.push("-destination".to_string());
        cmd.push(dest.to_string());
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mutator_runner_test_{name}_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn nearest_walks_up_to_marker() {
        let root = temp_dir("nearest");
        let nested = root.join("src").join("demo");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        let source = nested.join("app.py");
        std::fs::write(&source, "x = 1\n").unwrap();

        assert_eq!(
            nearest(&source, "pyproject.toml", &root),
            Some(resolve_path(&root))
        );
        assert_eq!(
            nearest(&nested, "pyproject.toml", &root),
            Some(resolve_path(&root))
        );
        assert_eq!(nearest(&source, "missing.toml", &root), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clojure_and_python_commands_match() {
        let root = temp_dir("cmds");
        let bb = root.join("bb-spec");
        std::fs::create_dir_all(&bb).unwrap();
        std::fs::write(bb.join("bb.edn"), "{:tasks {spec \"spec\"}}").unwrap();
        assert_eq!(
            clojure_command(&bb),
            vec!["bb", "spec", "--tag", "~no-mutate"]
        );

        let spec = root.join("spec");
        std::fs::create_dir_all(&spec).unwrap();
        std::fs::write(
            spec.join("deps.edn"),
            "{:aliases {:spec {:extra-deps {speclj/speclj {}}}}}",
        )
        .unwrap();
        assert_eq!(
            clojure_command(&spec),
            vec!["clj", "-M:spec", "--tag", "~no-mutate"]
        );

        let py = root.join("py");
        std::fs::create_dir_all(&py).unwrap();
        let venv_py = if cfg!(windows) {
            py.join(".venv").join("Scripts").join("python.exe")
        } else {
            py.join(".venv").join("bin").join("python")
        };
        std::fs::create_dir_all(venv_py.parent().unwrap()).unwrap();
        std::fs::write(&venv_py, "").unwrap();
        std::fs::write(py.join("pytest.ini"), "[pytest]\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&venv_py, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cmd = python_command(&py);
        assert_eq!(
            cmd,
            vec![
                std::path::absolute(&venv_py)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                "-m".into(),
                "pytest".into(),
                "-x".into()
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn command_runner_kills_timed_out_process_tree() {
        let worker = temp_dir("timeout");
        let child_script = "import subprocess, sys; proc = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']); proc.wait()";
        let result = CommandRunner::new(false).run(
            &Command::Argv(vec![fallback_python(), "-c".into(), child_script.into()]),
            &worker,
            Some(0.3),
        );
        assert!(result.timed_out);
        assert_eq!(result.code, 124);
        assert!(
            result.seconds < 15.0,
            "timed out process tree took {:.2}s (30s grandchild may have survived)",
            result.seconds
        );
        let _ = std::fs::remove_dir_all(&worker);
    }

    #[test]
    fn worker_overlay_sets_pythonpath_ahead_of_environment() {
        let root = temp_dir("worker_py");
        let worker = root
            .join("target")
            .join("mutation-workers")
            .join("run-1")
            .join("worker-0");
        std::fs::create_dir_all(worker.join("src")).unwrap();
        std::fs::write(worker.join("src").join("demo.py"), "VALUE = 'worker'\n").unwrap();
        let cmd = Command::Shell(format!(
            "{} -c \"import demo; print(demo.VALUE)\"",
            fallback_python()
        ));
        let res = CommandRunner::new(false).run(&cmd, &worker, Some(5.0));
        assert_eq!(res.code, 0, "output: {}", res.output);
        assert_eq!(res.output.trim(), "worker");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_plan_routes_all_non_swift_languages() {
        let root = temp_dir("plan");
        let sub = root.join("svc");
        std::fs::create_dir_all(sub.join("pkg")).unwrap();
        std::fs::write(sub.join("go.mod"), "module example.com/demo\n").unwrap();
        let go_file = sub.join("pkg").join("widget.go");
        std::fs::write(&go_file, "package pkg\n").unwrap();

        let (cmd, dir) = test_plan_with(
            &root,
            &go_file,
            "go",
            None,
            None,
            None,
            |_, _, _, _| unreachable!(),
        );
        assert_eq!(
            cmd,
            Command::Argv(vec![
                "go".into(),
                "test".into(),
                "-count=1".into(),
                "./pkg".into()
            ])
        );
        assert_eq!(dir, resolve_path(&sub));

        let (ovr, ovr_dir) = test_plan_with(
            &root,
            &go_file,
            "go",
            Some("go test ./..."),
            None,
            None,
            |_, _, _, _| unreachable!(),
        );
        assert_eq!(ovr, Command::Shell("go test ./...".into()));
        assert_eq!(ovr_dir, resolve_path(&root));

        std::fs::write(sub.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
        let (rs_cmd, rs_dir) =
            test_plan_with(&root, &go_file, "rust", None, None, None, |_, _, _, _| unreachable!());
        assert_eq!(rs_cmd, Command::Argv(vec!["cargo".into(), "test".into()]));
        assert_eq!(rs_dir, resolve_path(&sub));

        std::fs::write(sub.join("package.json"), "{}\n").unwrap();
        let (ts_cmd, _) = test_plan_with(&root, &go_file, "typescript", None, None, None, |_, _, _, _| unreachable!());
        let (vue_cmd, _) = test_plan_with(&root, &go_file, "vue", None, None, None, |_, _, _, _| unreachable!());
        assert_eq!(ts_cmd, Command::Argv(vec!["npm".into(), "test".into()]));
        assert_eq!(vue_cmd, ts_cmd);

        std::fs::write(sub.join("pom.xml"), "<project/>\n").unwrap();
        let (java_cmd, _) =
            test_plan_with(&root, &go_file, "java", None, None, None, |_, _, _, _| unreachable!());
        assert_eq!(
            java_cmd,
            Command::Argv(["mvn", "-q", "test", "-DexcludeTags=no-mutate"].into_iter().map(str::to_string).collect())
        );

        std::fs::write(sub.join("deps.edn"), "{}\n").unwrap();
        let (clj_cmd, clj_dir) =
            test_plan_with(&root, &go_file, "clojure", None, None, None, |_, _, _, _| unreachable!());
        assert_eq!(clj_dir, resolve_path(&sub));
        assert!(matches!(clj_cmd, Command::Argv(_)));

        std::fs::write(sub.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
        let (py_cmd, py_dir) =
            test_plan_with(&root, &go_file, "python", None, None, None, |_, _, _, _| unreachable!());
        assert_eq!(py_dir, resolve_path(&sub));
        assert!(matches!(py_cmd, Command::Argv(ref v) if v.ends_with(&["pytest".into(), "-x".into()])));

        let (swift_cmd, swift_dir) = test_plan_with(
            &root,
            &go_file,
            "swift",
            None,
            Some("App"),
            Some("macOS"),
            |r, _, s, d| (Command::Shell(format!("{}:{}:{}", r.display(), s.unwrap(), d.unwrap())), r.to_path_buf()),
        );
        assert!(matches!(swift_cmd, Command::Shell(ref s) if s.contains(":App:macOS")));
        assert_eq!(swift_dir, resolve_path(&root));

        let (unk_cmd, unk_dir) =
            test_plan_with(&root, &go_file, "unknown", None, None, None, |_, _, _, _| unreachable!());
        assert_eq!(unk_cmd, Command::Argv(vec!["false".into()]));
        assert_eq!(unk_dir, resolve_path(&root));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn timeout_policy_scales_floors_and_caps() {
        let default = TimeoutPolicy::default();
        assert!((default.compute_mutant(0.05) - 2.0).abs() < f64::EPSILON);
        assert!((default.compute_mutant(3.7) - 37.0).abs() < 1e-9);
        assert!((default.persistent_boot() - 60.0).abs() < f64::EPSILON);

        let capped = TimeoutPolicy {
            factor: 10.0,
            max_seconds: Some(5.0),
        };
        assert!((capped.compute_mutant(3.7) - 5.0).abs() < f64::EPSILON);
        assert!((capped.persistent_boot() - 30.0).abs() < f64::EPSILON);

        let sub_floor_cap = TimeoutPolicy {
            factor: 10.0,
            max_seconds: Some(1.0),
        };
        assert!((sub_floor_cap.compute_mutant(3.7) - 1.0).abs() < f64::EPSILON);

        let large_cap = TimeoutPolicy {
            factor: 10.0,
            max_seconds: Some(25.0),
        };
        assert!((large_cap.persistent_boot() - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn which_program_resolves_cwd_relative_and_cmd_shims() {
        let dir = temp_dir("which_cmd");
        let bin = dir.join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).unwrap();
        #[cfg(windows)]
        {
            let shim = bin.join("vitest.cmd");
            std::fs::write(&shim, "@echo off\r\necho shim:%1\r\n").unwrap();
            assert!(which_program("vitest", &bin).is_none());
            assert!(which_program(&fallback_python(), &dir).is_some());
            let resolved = which_program("node_modules\\.bin\\vitest", &dir).unwrap();
            assert_eq!(resolved, std::path::absolute(&shim).unwrap());

            let res = CommandRunner::new(false).run(
                &Command::Argv(vec![
                    "node_modules/.bin/vitest".into(),
                    "hello".into(),
                ]),
                &dir,
                Some(5.0),
            );
            assert_eq!(res.code, 0, "output: {}", res.output);
            assert!(res.output.contains("shim:hello"), "output: {}", res.output);
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let shim = bin.join("vitest");
            std::fs::write(&shim, "#!/bin/sh\necho shim:$1\n").unwrap();
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(which_program("vitest", &bin).is_none());
            assert!(which_program(&fallback_python(), &dir).is_some());
            let resolved = which_program("node_modules/.bin/vitest", &dir).unwrap();
            assert_eq!(resolved, std::path::absolute(&shim).unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_runner_does_not_hang_when_escaped_grandchild_holds_pipe_open() {
        let worker = temp_dir("orphan_pipe");
        // Double-fork so the middle process exits immediately, leaving a 12s sleeper holding stdout open.
        let script = "import subprocess, sys; mid = subprocess.Popen([sys.executable, '-c', 'import subprocess, sys; subprocess.Popen([sys.executable, \"-c\", \"import time; time.sleep(12)\"])']); mid.wait()";
        let result = CommandRunner::new(false).run(
            &Command::Argv(vec![fallback_python(), "-c".into(), script.into()]),
            &worker,
            None,
        );
        assert_eq!(result.code, 0);
        assert!(
            result.seconds < 8.0,
            "pipe capture waited {:.2}s for 12s orphan sleeper instead of detaching",
            result.seconds
        );
        let _ = std::fs::remove_dir_all(&worker);
    }

    #[test]
    fn command_runner_does_not_hang_on_timeout_with_escaped_grandchild() {
        let worker = temp_dir("orphan_pipe_timeout");
        // Parent sleeps past the 2s timeout while an escaped grandchild keeps stdout open for 12s.
        let script = "import subprocess, sys, time; mid = subprocess.Popen([sys.executable, '-c', 'import subprocess, sys; subprocess.Popen([sys.executable, \"-c\", \"import time; time.sleep(12)\"])']); mid.wait(); time.sleep(10)";
        let result = CommandRunner::new(false).run(
            &Command::Argv(vec![fallback_python(), "-c".into(), script.into()]),
            &worker,
            Some(2.0),
        );
        assert!(result.timed_out, "expected command to time out");
        assert!(
            result.seconds < 7.0,
            "timed-out capture waited {:.2}s for 12s orphan sleeper instead of returning after grace period",
            result.seconds
        );
        let _ = std::fs::remove_dir_all(&worker);
    }

    #[test]
    fn runner_edge_helpers_and_pipe_capture_bounds_work() {
        use std::ffi::OsString;
        use std::io::Write;
        use std::time::{Duration, Instant};

        struct DummyRunner;
        impl Runner for DummyRunner {
            fn is_verbose(&self) -> bool {
                false
            }

            fn run(&self, _command: &Command, _cwd: &Path, _timeout: Option<f64>) -> CommandResult {
                unreachable!()
            }
        }

        assert_eq!(
            command_key(&Command::Shell("echo hi".into())),
            vec!["sh".to_string(), "echo hi".to_string()]
        );
        assert_eq!(
            command_key(&Command::Argv(vec!["node".into(), "-v".into()])),
            vec!["argv".to_string(), "node".to_string(), "-v".to_string()]
        );
        assert!(!DummyRunner.allows_persistent_sessions());
        assert!(CommandRunner::new(false).allows_persistent_sessions());

        #[cfg(windows)]
        {
            assert_eq!(
                resolve_windows_comspec(
                    Some(OsString::from("")),
                    Some(OsString::from(r"C:\Win")),
                ),
                OsString::from(r"C:\Win\System32\cmd.exe")
            );
            assert_eq!(
                resolve_windows_comspec(
                    Some(OsString::from(r"C:\Custom\cmd.exe")),
                    Some(OsString::from(r"C:\Win")),
                ),
                OsString::from(r"C:\Custom\cmd.exe")
            );
            assert_eq!(resolve_windows_comspec(None, None), OsString::from("cmd.exe"));
            assert!(is_windows_batch_shim(Path::new("tool.CMD")));
            assert!(is_windows_batch_shim(Path::new("tool.bat")));
            assert!(!is_windows_batch_shim(Path::new("tool.exe")));
        }

        let mut polls = 0usize;
        let poll_started = Instant::now();
        reap_bounded_with(Duration::from_millis(80), || {
            polls += 1;
            Ok::<bool, ()>(false)
        });
        assert!(poll_started.elapsed() >= Duration::from_millis(40));
        assert!(
            (2..=15).contains(&polls),
            "exponential backoff should stay bounded without busy-spinning, saw {polls} polls"
        );

        let mut ok_polls = 0usize;
        reap_bounded_with(Duration::from_millis(80), || {
            ok_polls += 1;
            Ok::<bool, ()>(ok_polls >= 2)
        });
        assert_eq!(ok_polls, 2);

        let mut err_polls = 0usize;
        reap_bounded_with(Duration::from_millis(80), || {
            err_polls += 1;
            Err::<bool, ()>(())
        });
        assert_eq!(err_polls, 1);

        let mut sleepy_child = ProcessCommand::new(fallback_python())
            .args(["-c", "import time; time.sleep(5)"])
            .spawn()
            .unwrap();
        let started = Instant::now();
        reap_bounded(&mut sleepy_child, Duration::from_millis(80));
        assert!(started.elapsed() >= Duration::from_millis(40));
        assert!(sleepy_child.try_wait().unwrap().is_none());
        let _ = sleepy_child.kill();
        let _ = sleepy_child.wait();

        let (rx_small, mut tx_small) = std::io::pipe().unwrap();
        tx_small.write_all(b"a").unwrap();
        drop(tx_small);
        let mut quick_child = ProcessCommand::new(fallback_python())
            .args(["-c", "pass"])
            .spawn()
            .unwrap();
        assert_eq!(
            finish_pipe_capture(spawn_pipe_capture_with_limit(rx_small, 10), &mut quick_child, false),
            ("a".to_string(), true)
        );

        let (rx_capped, mut tx_capped) = std::io::pipe().unwrap();
        tx_capped.write_all(&[b'x'; 20]).unwrap();
        drop(tx_capped);
        let mut quick_child2 = ProcessCommand::new(fallback_python())
            .args(["-c", "pass"])
            .spawn()
            .unwrap();
        assert_eq!(
            finish_pipe_capture(spawn_pipe_capture_with_limit(rx_capped, 10), &mut quick_child2, true),
            ("xxxxxxxxxx".to_string(), true)
        );
    }

    #[test]
    fn timeout_policy_guard_refuses_cap_at_or_below_1_5x_baseline() {
        let slow_cap = TimeoutPolicy {
            factor: 10.0,
            max_seconds: Some(30.0),
        };
        // 30s cap vs 231.6s baseline (ai-reply-blacklist-status scenario) MUST refuse!
        let err = slow_cap
            .validate_against_baseline(231.6)
            .expect_err("30s timeout <= 1.5 * 231.6s must fail");
        assert!(err.contains("false PASS"), "unexpected message: {err}");
        // Exact boundary 30.0 <= 20.0 * 1.5 (= 30.0) MUST refuse!
        assert!(slow_cap.validate_against_baseline(20.0).is_err());
        // Safe cap: 30.0 > 19.0 * 1.5 (= 28.5) MUST succeed!
        let ok = slow_cap
            .validate_against_baseline(19.0)
            .expect("30s > 28.5s should pass");
        assert!((ok - 30.0).abs() < f64::EPSILON);
        // Zero baseline (sub-ms stub) never falsely rejects.
        assert!(slow_cap.validate_against_baseline(0.0).is_ok());
    }

    #[test]
    fn caps_cargo_build_jobs_only_when_unset() {
        let mut env = HashMap::new();
        maybe_cap_cargo_build_jobs(
            &Command::Argv(vec!["cargo".into(), "test".into()]),
            &mut env,
        );
        let jobs: usize = env
            .get(std::ffi::OsStr::new("CARGO_BUILD_JOBS"))
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=2).contains(&jobs));

        let mut env_override = HashMap::from([(
            OsString::from("CARGO_BUILD_JOBS"),
            OsString::from("5"),
        )]);
        maybe_cap_cargo_build_jobs(&Command::Shell("cargo test".into()), &mut env_override);
        assert_eq!(
            env_override.get(std::ffi::OsStr::new("CARGO_BUILD_JOBS")),
            Some(&OsString::from("5"))
        );

        let mut env_ub = HashMap::from([(
            OsString::from("UB_TOOLS_RUST_BUILD_JOBS"),
            OsString::from("3"),
        )]);
        maybe_cap_cargo_build_jobs(
            &Command::Argv(vec!["cargo".into(), "test".into()]),
            &mut env_ub,
        );
        assert!(!env_ub.contains_key(std::ffi::OsStr::new("CARGO_BUILD_JOBS")));

        let mut env_py = HashMap::new();
        maybe_cap_cargo_build_jobs(
            &Command::Argv(vec!["python".into(), "-m".into(), "pytest".into()]),
            &mut env_py,
        );
        assert!(!env_py.contains_key(std::ffi::OsStr::new("CARGO_BUILD_JOBS")));
    }
}
