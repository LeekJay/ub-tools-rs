//! Compile-once, low-CPU Rust Mutant Schemata runner using an external warm `CARGO_TARGET_DIR`,
//! error-span site pruning, baseline reachability probing, and direct single-threaded test
//! binary execution.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::time::Instant;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::model::Site;
use crate::overlay::{
    FileExecutionRequest, PlanExecutionOutcome, ProgressTracker, SiteRunOutcome, WorkerOverlaySpec,
    create_workers_with_extras, delete_tree, execute_subprocess_plan, mapped_cwd,
    outcome_from_command, tail_lines, write_overlay_file,
};
use crate::path_util::{relative_posix, resolve_path};
use crate::runner::{
    BaselineCache, Command, CommandResult, Runner, nearest, run_process_with_timeout,
    which_program,
};
use crate::rust_schemata::{
    RustErrorSpan, RustSchemataPlan, RustSchemataSiteMode, compile_rust_schemata_excluding,
    map_error_spans_to_site_ids,
};

const MAX_PRUNE_RETRIES: usize = 2;
const ENV_BUILD_JOBS: &str = "UB_TOOLS_RUST_BUILD_JOBS";
const ENV_ACTIVE: &str = "UB_MUTATOR_ACTIVE";
const ENV_PROBE_FILE: &str = "UB_MUTATOR_PROBE_FILE";
const JSON_STDOUT_LIMIT_BYTES: usize = 32 * 1024 * 1024;
const TEXT_CAPTURE_LIMIT_BYTES: usize = 4 * 1024 * 1024;

/// Telemetry collected during a Rust Schemata run (fields inspected in unit tests).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RustSchemataStats {
    #[cfg(test)]
    compile_attempts: usize,
    #[cfg(test)]
    successful_compiles: usize,
    #[cfg(test)]
    pruned_sites: usize,
    #[cfg(test)]
    probe_skipped: usize,
    #[cfg(test)]
    binaries_built: usize,
}

impl RustSchemataStats {
    #[cfg(test)]
    fn record_compile_attempt(&mut self) {
        self.compile_attempts += 1;
    }

    #[cfg(not(test))]
    fn record_compile_attempt(&mut self) {}

    #[cfg(test)]
    fn record_compile_ok(&mut self, binaries_built: usize) {
        self.successful_compiles += 1;
        self.binaries_built = binaries_built;
    }

    #[cfg(not(test))]
    fn record_compile_ok(&mut self, _binaries_built: usize) {}

    #[cfg(test)]
    fn add_pruned(&mut self, count: usize) {
        self.pruned_sites += count;
    }

    #[cfg(not(test))]
    fn add_pruned(&mut self, _count: usize) {}

    #[cfg(test)]
    fn set_probe_skipped(&mut self, count: usize) {
        self.probe_skipped = count;
    }

    #[cfg(not(test))]
    fn set_probe_skipped(&mut self, _count: usize) {}
}

/// Output of [`execute_rust_schemata_plan`].
#[derive(Debug)]
pub(crate) struct RustSchemataRunResult {
    pub plan_outcome: PlanExecutionOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompiledTestBinary {
    key: String,
    executable: PathBuf,
    priority: u8,
}

#[derive(Debug, Default)]
struct CargoJsonOutput {
    binaries: Vec<CompiledTestBinary>,
    error_spans: Vec<RustErrorSpan>,
}

/// Reusable scratch overlay and warm target metadata for a repository/package pair.
pub(crate) struct ReusableRustPool {
    root_resolved: PathBuf,
    pkg_dir: PathBuf,
    pkg_name: Option<String>,
    target_dir: PathBuf,
    build_jobs: usize,
    scratch_dir: PathBuf,
    overlay_dir: PathBuf,
    active_file: Option<(String, Vec<u8>)>,
    last_killer: Option<usize>,
    probe_seq: usize,
}

impl std::fmt::Debug for ReusableRustPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReusableRustPool")
            .field("pkg_dir", &self.pkg_dir)
            .field("pkg_name", &self.pkg_name)
            .field("target_dir", &self.target_dir)
            .field("build_jobs", &self.build_jobs)
            .finish()
    }
}

impl Drop for ReusableRustPool {
    fn drop(&mut self) {
        let _ = delete_tree(&self.scratch_dir);
    }
}

impl ReusableRustPool {
    fn matches(&self, root_resolved: &Path, pkg_dir: &Path) -> bool {
        self.root_resolved == root_resolved && self.pkg_dir == pkg_dir
    }

    fn create(
        root_resolved: &Path,
        pkg_dir: &Path,
        relative: &str,
        original: &[u8],
        importers: &HashSet<String>,
    ) -> std::io::Result<Self> {
        let scratch_dir = std::env::temp_dir().join(format!(
            "ub-rust-schemata-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&scratch_dir)?;
        let workers = match create_workers_with_extras(&WorkerOverlaySpec {
            base: &scratch_dir,
            root_resolved,
            relative,
            original,
            count: 1,
            importers,
            cwd: pkg_dir,
            extra_config: None,
        }) {
            Ok(w) => w,
            Err(err) => {
                let _ = delete_tree(&scratch_dir);
                return Err(err);
            }
        };
        let overlay_dir = workers
            .into_iter()
            .next()
            .ok_or_else(|| std::io::Error::other("missing overlay dir"))?;
        let target_dir = warm_target_dir(root_resolved);
        std::fs::create_dir_all(&target_dir)?;
        Ok(Self {
            root_resolved: root_resolved.to_path_buf(),
            pkg_dir: pkg_dir.to_path_buf(),
            pkg_name: detect_package_name(pkg_dir),
            target_dir,
            build_jobs: resolve_build_jobs(),
            scratch_dir,
            overlay_dir,
            active_file: Some((relative.to_string(), original.to_vec())),
            last_killer: None,
            probe_seq: 0,
        })
    }

    fn swap_mutated_file(
        &mut self,
        relative: &str,
        original: &[u8],
        transformed: &[u8],
    ) -> std::io::Result<()> {
        if let Some((prev_rel, prev_bytes)) = self.active_file.take()
            && prev_rel != relative
        {
            write_overlay_file(&self.overlay_dir, &prev_rel, &prev_bytes, &self.root_resolved, true)?;
        }
        write_overlay_file(
            &self.overlay_dir,
            relative,
            transformed,
            &self.root_resolved,
            true,
        )?;
        self.active_file = Some((relative.to_string(), original.to_vec()));
        Ok(())
    }

    fn restore_active_file(&mut self) {
        if let Some((prev_rel, prev_bytes)) = self.active_file.take() {
            let _ = write_overlay_file(
                &self.overlay_dir,
                &prev_rel,
                &prev_bytes,
                &self.root_resolved,
                true,
            );
        }
    }

    fn overlay_pkg_dir(&self) -> PathBuf {
        mapped_cwd(&self.overlay_dir, &self.root_resolved, &self.pkg_dir)
    }

    fn next_probe_path(&mut self, bin_idx: usize) -> PathBuf {
        self.probe_seq += 1;
        let path = self
            .scratch_dir
            .join(format!("probe-{}-{bin_idx}.txt", self.probe_seq));
        let _ = std::fs::remove_file(&path);
        path
    }
}

fn repo_hash(root: &Path) -> String {
    let resolved = resolve_path(root);
    let raw = resolved.to_string_lossy();
    #[cfg(windows)]
    let key = raw.to_lowercase();
    #[cfg(not(windows))]
    let key = raw.as_ref();
    let digest = Sha256::digest(key.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn warm_target_dir(root: &Path) -> PathBuf {
    ub_runtime::cache_dir()
        .join("rust-schemata-targets")
        .join(repo_hash(root))
}

pub(crate) fn resolve_build_jobs() -> usize {
    let env_val = std::env::var(ENV_BUILD_JOBS).ok();
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    resolve_build_jobs_from(env_val.as_deref(), cores)
}

fn resolve_build_jobs_from(raw: Option<&str>, cores: usize) -> usize {
    if let Some(parsed) = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        return parsed;
    }
    (cores / 2).clamp(1, 2)
}

fn strip_toml_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let quote = trimmed.chars().next().filter(|&c| c == '"' || c == '\'')?;
    let rest = &trimmed[1..];
    let end = rest.find(quote)?;
    let name = &rest[..end];
    (!name.is_empty()).then(|| name.to_string())
}

pub(crate) fn parse_package_name_toml(toml: &str) -> Option<String> {
    let mut in_package = false;
    for line in toml.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package
            && let Some(rhs) = trimmed.strip_prefix("name")
            && let Some(value) = rhs.trim_start().strip_prefix('=')
        {
            return strip_toml_value(value);
        }
    }
    None
}

pub(crate) fn detect_package_name(pkg_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(pkg_dir.join("Cargo.toml")).ok()?;
    parse_package_name_toml(&text)
}

fn exec_process_merged(
    proc: ProcessCommand,
    timeout: Option<f64>,
    output_limit: usize,
) -> CommandResult {
    let started = Instant::now();
    match run_process_with_timeout(proc, timeout, output_limit) {
        Ok((code, timed_out, output)) => CommandResult {
            code,
            timed_out,
            seconds: started.elapsed().as_secs_f64(),
            output,
        },
        Err(err) => CommandResult {
            code: 127,
            timed_out: false,
            seconds: started.elapsed().as_secs_f64(),
            output: err.to_string(),
        },
    }
}

fn normalize_slash_path(raw: &str) -> String {
    let s = raw.replace('\\', "/");
    s.strip_prefix("./").unwrap_or(&s).to_string()
}

fn span_matches_target(
    file_name: &str,
    target_rel_root: &str,
    target_rel_pkg: &str,
    overlay_root: &Path,
) -> bool {
    let norm = normalize_slash_path(file_name);
    if norm == target_rel_root || norm == target_rel_pkg {
        return true;
    }
    let path = Path::new(file_name);
    path.is_absolute() && relative_posix(path, overlay_root).as_deref() == Some(target_rel_root)
}

const ARTIFACT_PRIORITY: &[(&str, u8)] = &[
    ("lib", 0),
    ("bin", 1),
    ("proc-macro", 2),
    ("test", 3),
];

fn artifact_priority(kinds: &[&str]) -> (u8, &'static str) {
    for &(kind, priority) in ARTIFACT_PRIORITY {
        if kinds.contains(&kind) {
            return (priority, kind);
        }
    }
    (4, "other")
}

fn parse_artifact(val: &Value) -> Option<CompiledTestBinary> {
    if val.pointer("/profile/test").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let exe = val.get("executable")?.as_str()?;
    let target = val.get("target")?;
    let name = target.get("name").and_then(Value::as_str).unwrap_or("test");
    let kinds: Vec<&str> = target
        .get("kind")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let (priority, primary_kind) = artifact_priority(&kinds);
    let key = if primary_kind == "lib" {
        "lib".to_string()
    } else {
        format!("{primary_kind}:{name}")
    };
    Some(CompiledTestBinary {
        key,
        executable: PathBuf::from(exe),
        priority,
    })
}

fn parse_error_message(
    msg: &Value,
    target_rel_root: &str,
    target_rel_pkg: &str,
    overlay_root: &Path,
    out: &mut CargoJsonOutput,
) {
    if msg.get("level").and_then(Value::as_str) != Some("error") {
        return;
    }
    let Some(spans) = msg.get("spans").and_then(Value::as_array) else {
        return;
    };
    let matching: Vec<&Value> = spans
        .iter()
        .filter(|sp| {
            sp.get("file_name")
                .and_then(Value::as_str)
                .is_some_and(|f| span_matches_target(f, target_rel_root, target_rel_pkg, overlay_root))
        })
        .collect();
    let primary: Vec<&Value> = matching
        .iter()
        .copied()
        .filter(|sp| sp.get("is_primary").and_then(Value::as_bool) == Some(true))
        .collect();
    let chosen = if primary.is_empty() { matching } else { primary };
    for sp in chosen {
        out.error_spans.push(RustErrorSpan {
            byte_start: sp.get("byte_start").and_then(Value::as_u64).unwrap_or(0) as usize,
            byte_end: sp.get("byte_end").and_then(Value::as_u64).unwrap_or(0) as usize,
            line_start: sp.get("line_start").and_then(Value::as_u64).unwrap_or(0) as usize,
            line_end: sp.get("line_end").and_then(Value::as_u64).unwrap_or(0) as usize,
        });
    }
}

fn parse_cargo_json(
    stdout: &str,
    target_rel_root: &str,
    target_rel_pkg: &str,
    overlay_root: &Path,
) -> CargoJsonOutput {
    let mut out = CargoJsonOutput::default();
    let mut seen_exes = HashSet::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        let candidate = trimmed
            .find("{\"reason\":")
            .map(|i| &trimmed[i..])
            .unwrap_or(trimmed);
        if !candidate.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(candidate) else {
            continue;
        };
        match val.get("reason").and_then(Value::as_str) {
            Some("compiler-artifact") => {
                if let Some(bin) = parse_artifact(&val)
                    && seen_exes.insert(bin.executable.clone())
                {
                    out.binaries.push(bin);
                }
            }
            Some("compiler-message") => {
                if let Some(msg) = val.get("message") {
                    parse_error_message(msg, target_rel_root, target_rel_pkg, overlay_root, &mut out);
                }
            }
            _ => {}
        }
    }
    out.binaries
        .sort_by(|a, b| (a.priority, &a.key, &a.executable).cmp(&(b.priority, &b.key, &b.executable)));
    out
}

fn compile_rust_once(
    pool: &ReusableRustPool,
    target_rel_root: &str,
    target_rel_pkg: &str,
) -> (i32, CargoJsonOutput) {
    let cwd = pool.overlay_pkg_dir();
    let mut proc = ProcessCommand::new("cargo");
    proc.args(["test", "--no-run", "--message-format=json"]);
    if let Some(pkg) = pool.pkg_name.as_deref() {
        proc.args(["--package", pkg]);
    }
    proc.current_dir(&cwd)
        .env("CARGO_TARGET_DIR", &pool.target_dir)
        .env("CARGO_BUILD_JOBS", pool.build_jobs.to_string());
    let res = exec_process_merged(proc, None, JSON_STDOUT_LIMIT_BYTES);
    let parsed = parse_cargo_json(&res.output, target_rel_root, target_rel_pkg, &pool.overlay_dir);
    (res.code, parsed)
}

fn run_binary_direct(
    exe: &Path,
    cwd: &Path,
    active_id: usize,
    probe_file: Option<&Path>,
    timeout: Option<f64>,
) -> CommandResult {
    let mut proc = ProcessCommand::new(exe);
    proc.arg("--test-threads=1")
        .current_dir(cwd)
        .env(ENV_ACTIVE, active_id.to_string());
    match probe_file {
        Some(path) => {
            proc.env(ENV_PROBE_FILE, path);
        }
        None => {
            proc.env_remove(ENV_PROBE_FILE);
        }
    }
    exec_process_merged(proc, timeout, TEXT_CAPTURE_LIMIT_BYTES)
}

struct CompileLoopOutcome {
    plan: RustSchemataPlan,
    binaries: Vec<CompiledTestBinary>,
}

struct CompileTarget<'a> {
    source_str: &'a str,
    original_bytes: &'a [u8],
    selected: &'a [Site],
    rel_root: &'a str,
    rel_pkg: &'a str,
}

fn compile_with_pruning(
    pool: &mut ReusableRustPool,
    target: &CompileTarget<'_>,
    stats: &mut RustSchemataStats,
) -> CompileLoopOutcome {
    let mut excluded_ids = HashSet::new();
    let mut last_plan =
        compile_rust_schemata_excluding(target.source_str, target.selected, &excluded_ids);

    for attempt in 0..=MAX_PRUNE_RETRIES {
        if last_plan.schematized_count == 0 {
            return CompileLoopOutcome {
                plan: last_plan,
                binaries: Vec::new(),
            };
        }
        if pool
            .swap_mutated_file(
                target.rel_root,
                target.original_bytes,
                last_plan.transformed_source.as_bytes(),
            )
            .is_err()
        {
            return CompileLoopOutcome {
                plan: last_plan,
                binaries: Vec::new(),
            };
        }
        let (code, parsed) = compile_rust_once(pool, target.rel_root, target.rel_pkg);
        stats.record_compile_attempt();
        if code == 0 && !parsed.binaries.is_empty() {
            stats.record_compile_ok(parsed.binaries.len());
            return CompileLoopOutcome {
                plan: last_plan,
                binaries: parsed.binaries,
            };
        }
        let new_excludes: Vec<usize> = map_error_spans_to_site_ids(&last_plan, &parsed.error_spans)
            .into_iter()
            .filter(|id| excluded_ids.insert(*id))
            .collect();
        if new_excludes.is_empty() || attempt == MAX_PRUNE_RETRIES {
            break;
        }
        stats.add_pruned(new_excludes.len());
        last_plan =
            compile_rust_schemata_excluding(target.source_str, target.selected, &excluded_ids);
    }

    CompileLoopOutcome {
        plan: last_plan,
        binaries: Vec::new(),
    }
}

fn read_probe_hits(path: &Path) -> Vec<usize> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| line.trim().parse::<usize>().ok())
        .filter(|&id| id > 0)
        .collect()
}

struct BaselineProbe {
    ok: bool,
    seconds: f64,
    failed_display: String,
    failure_tail: String,
    hit_map: HashMap<usize, Vec<usize>>,
    any_probe_hits: bool,
}

fn run_baseline_and_probe(
    pool: &mut ReusableRustPool,
    binaries: &[CompiledTestBinary],
) -> BaselineProbe {
    let cwd = pool.overlay_pkg_dir();
    let mut total_seconds = 0.0;
    let mut hit_map: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut any_probe_hits = false;

    for (bin_idx, bin) in binaries.iter().enumerate() {
        let probe_path = pool.next_probe_path(bin_idx);
        let res = run_binary_direct(&bin.executable, &cwd, 0, Some(&probe_path), None);
        total_seconds += res.seconds;
        if res.code != 0 || res.timed_out {
            let _ = std::fs::remove_file(&probe_path);
            return BaselineProbe {
                ok: false,
                seconds: total_seconds,
                failed_display: bin.key.clone(),
                failure_tail: tail_lines(&res.output, 20),
                hit_map,
                any_probe_hits,
            };
        }
        for id in read_probe_hits(&probe_path) {
            any_probe_hits = true;
            let list = hit_map.entry(id).or_default();
            if !list.contains(&bin_idx) {
                list.push(bin_idx);
            }
        }
        let _ = std::fs::remove_file(&probe_path);
    }

    BaselineProbe {
        ok: true,
        seconds: total_seconds,
        failed_display: String::new(),
        failure_tail: String::new(),
        hit_map,
        any_probe_hits,
    }
}

fn ordered_binaries_for_site(
    site_id: usize,
    binaries_len: usize,
    probe: &BaselineProbe,
    last_killer: Option<usize>,
) -> Vec<usize> {
    let mut order: Vec<usize> = if probe.any_probe_hits {
        probe.hit_map.get(&site_id).cloned().unwrap_or_default()
    } else {
        (0..binaries_len).collect()
    };
    if let Some(prev) = last_killer
        && let Some(pos) = order.iter().position(|&idx| idx == prev)
        && pos > 0
    {
        order.swap(0, pos);
    }
    order
}

fn run_single_schematized_site(
    binaries: &[CompiledTestBinary],
    cwd: &Path,
    site_id: usize,
    order: &[usize],
    mutant_timeout: f64,
) -> (SiteRunOutcome, Option<usize>) {
    let mut elapsed = 0.0;
    for &bin_idx in order {
        let res = run_binary_direct(&binaries[bin_idx].executable, cwd, site_id, None, Some(mutant_timeout));
        elapsed += res.seconds;
        if res.timed_out || res.code != 0 {
            let outcome = outcome_from_command(elapsed, res.timed_out, res.code);
            let killer = (!res.timed_out).then_some(bin_idx);
            return (outcome, killer);
        }
    }
    (outcome_from_command(elapsed, false, 0), None)
}

fn run_schematized_sites(
    req: &FileExecutionRequest<'_>,
    pool: &mut ReusableRustPool,
    plan: &RustSchemataPlan,
    binaries: &[CompiledTestBinary],
    probe: &BaselineProbe,
    mutant_timeout: f64,
) -> (HashMap<String, String>, HashMap<String, String>, usize) {
    let cwd = pool.overlay_pkg_dir();
    let schematized_entries: Vec<(usize, &Site)> = plan
        .site_plans
        .iter()
        .zip(req.selected.iter())
        .filter(|(sp, _)| sp.mode == RustSchemataSiteMode::Schematized)
        .map(|(sp, site)| (sp.site_index, site))
        .collect();

    let tracker = ProgressTracker::new(
        req.file_key,
        schematized_entries.len(),
        1,
        Some(probe.seconds),
        Some("rust-schemata"),
        req.checkpoint,
    );
    let mut killers = HashMap::new();
    let mut probe_skipped = 0usize;

    for (site_id, site) in schematized_entries {
        let order = ordered_binaries_for_site(site_id, binaries.len(), probe, pool.last_killer);
        if order.is_empty() {
            probe_skipped += 1;
            tracker.record(
                site,
                SiteRunOutcome {
                    status: "survived".to_string(),
                    label: "SURVIVED",
                    seconds: 0.0,
                },
            );
            continue;
        }
        let (outcome, killer) =
            run_single_schematized_site(binaries, &cwd, site_id, &order, mutant_timeout);
        if let Some(bin_idx) = killer {
            pool.last_killer = Some(bin_idx);
            killers.insert(site.mutation_id.clone(), binaries[bin_idx].key.clone());
        }
        tracker.record(site, outcome);
    }

    let mut outcomes = HashMap::new();
    tracker.finish(&mut outcomes);
    (outcomes, killers, probe_skipped)
}

struct FallbackRunner<'a, R> {
    inner: &'a R,
    target_dir: &'a Path,
    build_jobs: usize,
}

fn build_fallback_process(command: &Command, cwd: &Path) -> ProcessCommand {
    match command {
        Command::Argv(args) if !args.is_empty() => {
            #[cfg(windows)]
            if let Some(resolved) = which_program(&args[0], cwd) {
                let mut proc = ProcessCommand::new(resolved);
                proc.args(&args[1..]);
                return proc;
            }
            let _ = cwd;
            let mut proc = ProcessCommand::new(&args[0]);
            proc.args(&args[1..]);
            proc
        }
        Command::Argv(_) => ProcessCommand::new(""),
        Command::Shell(cmd) => {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let mut proc = ProcessCommand::new("cmd.exe");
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

impl<R: Runner + Sync> Runner for FallbackRunner<'_, R> {
    fn is_verbose(&self) -> bool {
        self.inner.is_verbose()
    }

    fn allows_persistent_sessions(&self) -> bool {
        self.inner.allows_persistent_sessions()
    }

    fn run(&self, command: &Command, cwd: &Path, timeout: Option<f64>) -> CommandResult {
        if !self.inner.allows_persistent_sessions() {
            return self.inner.run(command, cwd, timeout);
        }
        let mut proc = build_fallback_process(command, cwd);
        proc.current_dir(cwd)
            .env("CARGO_TARGET_DIR", self.target_dir)
            .env("CARGO_BUILD_JOBS", self.build_jobs.to_string());
        exec_process_merged(proc, timeout, TEXT_CAPTURE_LIMIT_BYTES)
    }
}

struct FallbackTarget<'a> {
    command: &'a Command,
    cwd: &'a Path,
    target_dir: &'a Path,
    build_jobs: usize,
}

fn run_fallback_sites<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    fallback_sites: Vec<Site>,
    runner: &R,
    baselines: &mut BaselineCache,
    fb: &FallbackTarget<'_>,
) -> PlanExecutionOutcome {
    let fallback_req = FileExecutionRequest {
        root: req.root,
        source: req.source,
        file_key: req.file_key,
        language: req.language,
        original: req.original,
        selected: &fallback_sites,
        plan: req.plan,
        importers: req.importers,
        tiered_specs: None,
        full_graph: req.full_graph,
        timeout_policy: req.timeout_policy,
        max_workers: Some(1),
        schemata_mode: req.schemata_mode,
        checkpoint: req.checkpoint,
    };
    let wrapped = FallbackRunner {
        inner: runner,
        target_dir: fb.target_dir,
        build_jobs: fb.build_jobs,
    };
    execute_subprocess_plan(&fallback_req, &wrapped, baselines, fb.command, fb.cwd, None)
}

fn ensure_pool<'a>(
    slot: &'a mut Option<ReusableRustPool>,
    root_resolved: &Path,
    pkg_dir: &Path,
    relative: &str,
    original: &[u8],
    importers: &HashSet<String>,
) -> std::io::Result<&'a mut ReusableRustPool> {
    let matches = slot
        .as_ref()
        .is_some_and(|p| p.matches(root_resolved, pkg_dir));
    if !matches {
        *slot = Some(ReusableRustPool::create(
            root_resolved,
            pkg_dir,
            relative,
            original,
            importers,
        )?);
    }
    Ok(slot.as_mut().expect("pool initialized"))
}

fn resolve_target_paths(root: &Path, source: &Path, cwd: &Path) -> Option<(PathBuf, PathBuf, String, String)> {
    let root_resolved = resolve_path(root);
    let relative = relative_posix(source, &root_resolved)?;
    let pkg_dir = nearest(source, "Cargo.toml", &root_resolved).unwrap_or_else(|| resolve_path(cwd));
    let target_rel_pkg = relative_posix(source, &pkg_dir).unwrap_or_else(|| relative.clone());
    Some((root_resolved, pkg_dir, relative, target_rel_pkg))
}

fn fallback_all<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    fb: &FallbackTarget<'_>,
) -> PlanExecutionOutcome {
    run_fallback_sites(req, req.selected.to_vec(), runner, baselines, fb)
}

fn prepare_schemata_context<'a>(
    req: &'a FileExecutionRequest<'a>,
    cwd: &Path,
) -> Option<(PathBuf, PathBuf, String, String, &'a str)> {
    let source_str = std::str::from_utf8(req.original).ok()?;
    let (root_resolved, pkg_dir, relative, target_rel_pkg) =
        resolve_target_paths(req.root, req.source, cwd)?;
    Some((root_resolved, pkg_dir, relative, target_rel_pkg, source_str))
}

fn collect_fallback_sites(plan: &RustSchemataPlan, selected: &[Site]) -> Vec<Site> {
    plan.site_plans
        .iter()
        .zip(selected.iter())
        .filter(|(sp, _)| sp.mode == RustSchemataSiteMode::FallbackSubprocess)
        .map(|(_, site)| site.clone())
        .collect()
}

fn merge_fallback_outcomes<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    fallback_sites: Vec<Site>,
    mut outcomes: HashMap<String, String>,
    killers: HashMap<String, String>,
    runner: &R,
    baselines: &mut BaselineCache,
    fb: &FallbackTarget<'_>,
) -> PlanExecutionOutcome {
    if !fallback_sites.is_empty() {
        match run_fallback_sites(req, fallback_sites, runner, baselines, fb) {
            PlanExecutionOutcome::Completed {
                outcomes: fb_outcomes,
                ..
            } => {
                outcomes.extend(fb_outcomes);
            }
            other => return other,
        }
    }
    PlanExecutionOutcome::Completed { outcomes, killers }
}

fn run_compiled_schemata<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    pool: &mut ReusableRustPool,
    compiled: CompileLoopOutcome,
    runner: &R,
    baselines: &mut BaselineCache,
    fb: &FallbackTarget<'_>,
    stats: &mut RustSchemataStats,
) -> PlanExecutionOutcome {
    let probe = run_baseline_and_probe(pool, &compiled.binaries);
    if !probe.ok {
        return PlanExecutionOutcome::BaselineFailed {
            command_display: probe.failed_display,
            output_tail: probe.failure_tail,
        };
    }
    let mutant_timeout = match req.timeout_policy.validate_against_baseline(probe.seconds) {
        Ok(t) => t,
        Err(message) => return PlanExecutionOutcome::TimeoutCapTooLow { message },
    };
    let (outcomes, killers, probe_skipped) = run_schematized_sites(
        req,
        pool,
        &compiled.plan,
        &compiled.binaries,
        &probe,
        mutant_timeout,
    );
    stats.set_probe_skipped(probe_skipped);
    pool.restore_active_file();
    let fallback_sites = collect_fallback_sites(&compiled.plan, req.selected);
    merge_fallback_outcomes(req, fallback_sites, outcomes, killers, runner, baselines, fb)
}

fn execute_rust_schemata_inner<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    pool_slot: &mut Option<ReusableRustPool>,
    command: &Command,
    cwd: &Path,
) -> (PlanExecutionOutcome, RustSchemataStats) {
    let mut stats = RustSchemataStats::default();
    let target_dir = warm_target_dir(req.root);
    let fb = FallbackTarget {
        command,
        cwd,
        target_dir: &target_dir,
        build_jobs: resolve_build_jobs(),
    };
    let Some((root_resolved, pkg_dir, relative, target_rel_pkg, source_str)) =
        prepare_schemata_context(req, cwd)
    else {
        return (fallback_all(req, runner, baselines, &fb), stats);
    };
    let Ok(pool) = ensure_pool(
        pool_slot,
        &root_resolved,
        &pkg_dir,
        &relative,
        req.original,
        req.importers,
    ) else {
        return (fallback_all(req, runner, baselines, &fb), stats);
    };
    let target = CompileTarget {
        source_str,
        original_bytes: req.original,
        selected: req.selected,
        rel_root: &relative,
        rel_pkg: &target_rel_pkg,
    };
    let compiled = compile_with_pruning(pool, &target, &mut stats);
    if compiled.binaries.is_empty() {
        pool.restore_active_file();
        return (fallback_all(req, runner, baselines, &fb), stats);
    }
    let outcome = run_compiled_schemata(req, pool, compiled, runner, baselines, &fb, &mut stats);
    (outcome, stats)
}

/// Execute Rust mutation sites using compile-once Mutant Schemata and direct binary execution,
/// falling back cleanly to `execute_subprocess_plan` for excluded or uncompilable sites.
pub(crate) fn execute_rust_schemata_plan<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    pool_slot: &mut Option<ReusableRustPool>,
    command: &Command,
    cwd: &Path,
) -> RustSchemataRunResult {
    let (plan_outcome, _stats) =
        execute_rust_schemata_inner(req, runner, baselines, pool_slot, command, cwd);
    RustSchemataRunResult { plan_outcome }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{CommandRunner, TestPlan, TimeoutPolicy};
    use crate::sites::discover_raw;

    fn make_site(file: &str, raw: &crate::sites::RawSite, idx: usize) -> Site {
        Site {
            file: file.to_string(),
            namespace: "demo".to_string(),
            form_id: format!("fn/f{idx}"),
            name: format!("f{idx}"),
            line: raw.line,
            start: raw.start,
            end: raw.end,
            original: raw.original.clone(),
            mutant: raw.mutant.clone(),
            category: raw.category.clone(),
            mutation_id: format!("m-{idx}"),
            anchor_line: raw.anchor_line,
        }
    }

    fn create_fixture_crate() -> (PathBuf, PathBuf, String) {
        let root = std::env::temp_dir().join(format!(
            "ub-rust-runner-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(root.join("src")).expect("create src");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo_schemata\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo.toml");
        let source = concat!(
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
            "pub fn gt_check(x: i32) -> bool { x > 0 }\n",
            "pub fn join_msg(prefix: String, tail: &str) -> String { prefix + tail }\n",
            "pub fn never_called(x: i32) -> i32 { x + 1 }\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use super::*;\n",
            "    #[test]\n",
            "    fn checks() {\n",
            "        assert_eq!(add(2, 3), 5);\n",
            "        assert!(gt_check(5));\n",
            "        assert_eq!(join_msg(\"a\".to_string(), \"b\"), \"ab\");\n",
            "    }\n",
            "}\n",
        )
        .to_string();
        let src_path = root.join("src").join("lib.rs");
        std::fs::write(&src_path, &source).expect("write lib.rs");
        (root, src_path, source)
    }

    #[test]
    fn parses_package_name_and_build_jobs() {
        let toml = "[workspace]\nmembers = [\"a\"]\n[package]\nname = \"my-pkg\" # comment\n";
        assert_eq!(parse_package_name_toml(toml).as_deref(), Some("my-pkg"));
        assert_eq!(resolve_build_jobs_from(Some("3"), 16), 3);
        assert_eq!(resolve_build_jobs_from(None, 16), 2);
        assert_eq!(resolve_build_jobs_from(None, 2), 1);
        assert_eq!(resolve_build_jobs_from(None, 1), 1);
    }

    #[test]
    fn parse_artifact_filters_non_test_and_orders_all_priorities() {
        assert_eq!(artifact_priority(&["lib"]), (0, "lib"));
        assert_eq!(artifact_priority(&["bin"]), (1, "bin"));
        assert_eq!(artifact_priority(&["proc-macro"]), (2, "proc-macro"));
        assert_eq!(artifact_priority(&["test"]), (3, "test"));
        assert_eq!(artifact_priority(&["custom-kind"]), (4, "other"));

        let non_test_bin = serde_json::json!({
            "reason": "compiler-artifact",
            "executable": "/tmp/mutator",
            "profile": { "test": false },
            "target": { "kind": ["bin"], "name": "mutator" }
        });
        assert!(parse_artifact(&non_test_bin).is_none());

        let missing_profile = serde_json::json!({
            "reason": "compiler-artifact",
            "executable": "/tmp/mutator",
            "target": { "kind": ["bin"], "name": "mutator" }
        });
        assert!(parse_artifact(&missing_profile).is_none());

        let lib_test = serde_json::json!({
            "reason": "compiler-artifact",
            "executable": "/tmp/lib-test",
            "profile": { "test": true },
            "target": { "kind": ["lib"], "name": "demo" }
        });
        assert_eq!(parse_artifact(&lib_test).map(|b| b.key), Some("lib".to_string()));

        let bin_test = serde_json::json!({
            "reason": "compiler-artifact",
            "executable": "/tmp/bin-test",
            "profile": { "test": true },
            "target": { "kind": ["bin"], "name": "demo" }
        });
        assert_eq!(
            parse_artifact(&bin_test).map(|b| b.key),
            Some("bin:demo".to_string())
        );

        let merged = "Blocking waiting for file lock\n{\"reason\":\"compiler-artifact\",\"executable\":\"/tmp/it\",\"profile\":{\"test\":true},\"target\":{\"kind\":[\"test\"],\"name\":\"it\"}}\n";
        let parsed = parse_cargo_json(merged, "src/lib.rs", "src/lib.rs", Path::new("/tmp"));
        assert_eq!(parsed.binaries.len(), 1);
        assert_eq!(parsed.binaries[0].key, "test:it");
    }

    #[test]
    fn end_to_end_prunes_uncompilable_skips_unhit_and_records_killers() {
        let (root, src_path, source) = create_fixture_crate();
        let raws = discover_raw(&source, "rust", "src/lib.rs").expect("discover");
        let pick = |line: usize, orig: &str, idx: usize| {
            let raw = raws
                .iter()
                .find(|r| r.line == line && r.original == orig)
                .unwrap_or_else(|| panic!("missing site line {line} orig {orig} in {raws:?}"));
            make_site("src/lib.rs", raw, idx)
        };
        let selected = vec![
            pick(1, "+", 1), // killed: add(2,3) != 2-3
            pick(2, ">", 2), // survived: gt_check(5) is true for both > and >=
            pick(3, "+", 3), // uncompilable: String - &str -> auto-pruned to FallbackSubprocess
            pick(4, "+", 4), // unhit: never_called -> skipped in 0ms by probe
        ];
        let cmd = Command::Argv(vec!["cargo".into(), "test".into()]);
        let plan = TestPlan::subprocess(cmd.clone(), root.clone());
        let importers = HashSet::new();
        let req = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/lib.rs",
            language: "rust",
            original: source.as_bytes(),
            selected: &selected,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: crate::runner::SchemataMode::Auto,
            checkpoint: None,
        };
        let mut baselines = BaselineCache::new();
        let mut pool = None;
        let runner = CommandRunner::new(false);
        let (plan_outcome, stats) =
            execute_rust_schemata_inner(&req, &runner, &mut baselines, &mut pool, &cmd, &root);

        assert_eq!(stats.pruned_sites, 1, "expected String + &str auto-pruned: {stats:?}");
        assert_eq!(stats.successful_compiles, 1, "expected 1 passing compile after pruning: {stats:?}");
        assert_eq!(stats.probe_skipped, 1, "expected unhit site skipped by probe: {stats:?}");

        let (outcomes, killers) = match plan_outcome {
            PlanExecutionOutcome::Completed { outcomes, killers } => (outcomes, killers),
            other => panic!("expected Completed, got {other:?}"),
        };
        assert_eq!(killers.get("m-1").map(String::as_str), Some("lib"));
        assert_eq!(outcomes.get("m-1").map(String::as_str), Some("killed"));
        assert_eq!(outcomes.get("m-2").map(String::as_str), Some("survived"));
        assert_eq!(outcomes.get("m-3").map(String::as_str), Some("killed"));
        assert_eq!(outcomes.get("m-4").map(String::as_str), Some("survived"));

        drop(pool);
        let _ = std::fs::remove_dir_all(&root);
    }
}
