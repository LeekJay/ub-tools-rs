//! Vitest and Vite+ (`vp test`) detection, command parsing, and persistent Node worker IPC.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as ProcessCommand, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::path_util::{relative_posix, resolve_path};
use crate::runner::{
    Command, PersistentRunnerMode, TestPlan, TestPlanRequest, apply_process_group, reap_bounded,
    terminate_process_tree, which_program,
};
use crate::sources::DiscoverProvider;

/// Vite / Vitest config files copied privately into worker overlays so `import.meta.dirname`
/// resolves inside the worker directory instead of the real repository root.
pub(crate) const CONFIG_FILES: &[&str] = &[
    "vite.config.ts",
    "vite.config.mts",
    "vite.config.cts",
    "vite.config.js",
    "vite.config.mjs",
    "vite.config.cjs",
    "vitest.config.ts",
    "vitest.config.mts",
    "vitest.config.cts",
    "vitest.config.js",
    "vitest.config.mjs",
    "vitest.config.cjs",
    "vitest.workspace.ts",
    "vitest.workspace.mts",
    "vitest.workspace.cts",
    "vitest.workspace.js",
    "vitest.workspace.mjs",
    "vitest.workspace.cjs",
    "vitest.workspace.json",
];

const DRIVER_SCRIPT: &str = include_str!("vitest_driver.mjs");
const SCHEMATA_DRIVER_SCRIPT: &str = include_str!("vitest_schemata.mjs");
const DRIVER_FILENAME: &str = ".mutator-vitest-driver.mjs";
const SCHEMATA_DRIVER_FILENAME: &str = "vitest_schemata.mjs";
const PROBE_SETUP_FILENAME: &str = ".mutator-probe-setup.mjs";
const NON_VITEST_RUNNERS: &[&str] = &[
    "jest",
    "mocha",
    "playwright",
    "cypress",
    "ava",
    "tap",
    "bun test",
    "node --test",
];
const REJECTED_SUBCOMMANDS: &[&str] = &["watch", "bench", "typecheck", "list", "related", "init"];
const DIAGNOSTIC_TAIL_LIMIT: usize = 64 * 1024;
const CLOSE_GRACE: Duration = Duration::from_millis(800);
const POST_KILL_REAP: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FilterSource {
    Unfiltered,
    Explicit,
    ImportGraph,
    RelatedFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum VitestLauncher {
    VitePlus,
    VitestCli,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct VitestConfig {
    pub test_filters: Vec<String>,
    pub filter_source: FilterSource,
    pub related_source: Option<String>,
    pub launcher: VitestLauncher,
    pub config_file: Option<String>,
    pub projects: Vec<String>,
    pub test_name_pattern: Option<String>,
    pub environment: Option<String>,
    pub pool: Option<String>,
    pub isolate: Option<bool>,
    pub globals: Option<bool>,
    pub dir: Option<String>,
    pub vitest_root: Option<String>,
    pub pass_with_no_tests: bool,
    pub test_timeout_ms: Option<u64>,
}

impl VitestConfig {
    pub(crate) fn baseline_identity(&self) -> Vec<String> {
        let mut key = vec![
            "vitest-persistent".to_string(),
            format!("{:?}", self.launcher),
            format!("{:?}", self.filter_source),
            self.related_source.clone().unwrap_or_default(),
            self.config_file.clone().unwrap_or_default(),
            self.test_name_pattern.clone().unwrap_or_default(),
            self.environment.clone().unwrap_or_default(),
            self.pool.clone().unwrap_or_default(),
            self.isolate.map_or(String::new(), |b| b.to_string()),
            self.globals.map_or(String::new(), |b| b.to_string()),
            self.dir.clone().unwrap_or_default(),
            self.vitest_root.clone().unwrap_or_default(),
            self.pass_with_no_tests.to_string(),
            self.test_timeout_ms
                .map_or(String::new(), |ms| ms.to_string()),
        ];
        key.push(format!("projects:{}", self.projects.len()));
        key.extend(self.projects.iter().cloned());
        key.push(format!("filters:{}", self.test_filters.len()));
        key.extend(self.test_filters.iter().cloned());
        key
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestCaseDiag {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub duration_ms: f64,
    #[serde(default)]
    pub hits: Vec<usize>,
    #[serde(default)]
    pub infects: Vec<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpecDiag {
    #[serde(default)]
    pub rel_path: String,
    #[serde(default)]
    pub duration_ms: f64,
    #[serde(default)]
    pub has_concurrent: bool,
    #[serde(default)]
    pub probe_loaded: bool,
    #[serde(default)]
    pub module_hits: Vec<usize>,
    #[serde(default)]
    pub module_infects: Vec<usize>,
    #[serde(default)]
    pub tests: Vec<TestCaseDiag>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RouteSpec {
    pub rel_path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub test_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetargetOutcome {
    Ready,
    NoSpecs,
    PrunedProjectMiss,
}

#[derive(Debug)]
pub(crate) enum VitestRunOutcome {
    Completed {
        passed: bool,
        seconds: f64,
        failed_tests: usize,
        total_tests: usize,
        unhandled_errors: usize,
        dirty: bool,
        output_tail: String,
        failing_spec_rel: Option<String>,
        failing_test_ids: Vec<String>,
        failing_spec_rels: Vec<String>,
        spec_diagnostics: Vec<SpecDiag>,
    },
    TimedOut {
        seconds: f64,
    },
}

#[derive(Debug)]
pub(crate) enum VitestDriverError {
    SpawnFailed(String),
    BootTimeout { seconds: f64 },
    InitFailed { reason: String, output_tail: String },
    ProtocolError { detail: String, output_tail: String },
    ProcessExitedEarly { code: Option<i32>, output_tail: String },
}

fn format_with_tail(prefix: &str, tail: &str) -> String {
    if tail.is_empty() {
        prefix.to_string()
    } else {
        let last = tail.lines().last().unwrap_or(tail);
        format!("{prefix} ({last})")
    }
}

fn non_empty_or(value: String, fallback: impl FnOnce() -> String) -> String {
    if value.is_empty() {
        fallback()
    } else {
        value
    }
}

impl std::fmt::Display for VitestDriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SpawnFailed(msg) => write!(f, "failed to spawn node: {msg}"),
            Self::BootTimeout { seconds } => write!(f, "Vitest boot timed out after {seconds:.1}s"),
            Self::InitFailed { reason, output_tail } => {
                f.write_str(&format_with_tail(reason, output_tail))
            }
            Self::ProtocolError { detail, output_tail } => {
                f.write_str(&format_with_tail(&format!("IPC protocol error: {detail}"), output_tail))
            }
            Self::ProcessExitedEarly { code, output_tail } => {
                f.write_str(&format_with_tail(
                    &format!("Vitest worker exited unexpectedly ({code:?})"),
                    output_tail,
                ))
            }
        }
    }
}

pub(crate) enum SpawnOutcome {
    Ready(VitestWorker),
    NoSpecs(VitestWorker),
}

struct EnvCapabilities {
    has_node: bool,
    has_vitest_pkg: bool,
    has_vp: bool,
}

fn detect_env(cwd: &Path, root: &Path) -> EnvCapabilities {
    EnvCapabilities {
        has_node: which_program("node", cwd).is_some(),
        has_vitest_pkg: has_vitest_package(cwd, root),
        has_vp: which_program("vp", cwd).is_some(),
    }
}

fn has_vitest_package(cwd: &Path, root: &Path) -> bool {
    let resolved_root = resolve_path(root);
    let mut current = resolve_path(cwd);
    loop {
        let nm = current.join("node_modules");
        if nm.join("vitest").join("package.json").is_file()
            || nm.join("vite-plus").join("package.json").is_file()
        {
            return true;
        }
        if current == resolved_root {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    false
}

/// Plan Vitest / Vite+ execution (persistent when eligible, else optimized subprocess).
/// Returns `None` when the project/command is not a supported Vitest invocation.
pub(crate) fn plan<D: DiscoverProvider + ?Sized>(
    req: &TestPlanRequest<'_>,
    discover: &D,
) -> Option<TestPlan> {
    let root = resolve_path(req.root);
    if let Some(cmd) = req.override_cmd
        && !cmd.is_empty()
    {
        let pkg_dir = nearest_package_dir(req.source, &root);
        let env = detect_env(&root, &root);
        let has_pkg = env.has_vitest_pkg || has_vitest_package(&pkg_dir, &root);
        return plan_override(
            cmd,
            &root,
            req.persistent_mode,
            req.allows_persistent,
            env.has_node && has_pkg,
        );
    }
    if !matches!(req.language, "typescript" | "vue") {
        return None;
    }
    let pkg_dir = nearest_package_dir(req.source, &root);
    let env = detect_env(&pkg_dir, &root);
    plan_default(req, &root, &pkg_dir, discover, &env)
}

fn nearest_package_dir(source: &Path, root: &Path) -> PathBuf {
    crate::runner::nearest(source, "package.json", root).unwrap_or_else(|| root.to_path_buf())
}

fn plan_override(
    raw_cmd: &str,
    root: &Path,
    persistent_mode: PersistentRunnerMode,
    allows_persistent: bool,
    can_run_persistent: bool,
) -> Option<TestPlan> {
    let tokens = tokenize_simple_shell(raw_cmd)?;
    let (launcher, rest) = match_launcher(&tokens)?;
    let config = parse_vitest_args(rest, launcher)?;
    let fallback = build_subprocess_command(launcher, &config, root, true);
    let unfiltered_fallback = build_subprocess_command(launcher, &config, root, false);
    if persistent_mode == PersistentRunnerMode::Auto && allows_persistent && can_run_persistent {
        Some(TestPlan::VitestPersistent {
            config: Box::new(config),
            fallback,
            unfiltered_fallback,
            cwd: root.to_path_buf(),
        })
    } else {
        Some(TestPlan::Subprocess {
            command: fallback,
            cwd: root.to_path_buf(),
        })
    }
}

fn plan_default<D: DiscoverProvider + ?Sized>(
    req: &TestPlanRequest<'_>,
    root: &Path,
    pkg_dir: &Path,
    discover: &D,
    env: &EnvCapabilities,
) -> Option<TestPlan> {
    let launcher = detect_default_launcher(pkg_dir, env.has_vp)?;
    let test_filters = scope_test_importers(req.importers, root, pkg_dir, discover);
    let (filter_source, related_source) = if test_filters.is_empty() {
        (
            FilterSource::RelatedFallback,
            relative_posix(&resolve_path(req.source), pkg_dir),
        )
    } else {
        (FilterSource::ImportGraph, None)
    };
    let config = VitestConfig {
        test_filters,
        filter_source,
        related_source,
        launcher,
        config_file: None,
        projects: Vec::new(),
        test_name_pattern: None,
        environment: None,
        pool: None,
        isolate: None,
        globals: None,
        dir: None,
        vitest_root: None,
        pass_with_no_tests: false,
        test_timeout_ms: None,
    };
    let fallback = build_subprocess_command(launcher, &config, pkg_dir, true);
    let unfiltered_fallback = build_subprocess_command(launcher, &config, pkg_dir, false);
    if req.persistent_mode == PersistentRunnerMode::Auto
        && req.allows_persistent
        && env.has_node
        && env.has_vitest_pkg
    {
        Some(TestPlan::VitestPersistent {
            config: Box::new(config),
            fallback,
            unfiltered_fallback,
            cwd: pkg_dir.to_path_buf(),
        })
    } else {
        Some(TestPlan::Subprocess {
            command: fallback,
            cwd: pkg_dir.to_path_buf(),
        })
    }
}

fn has_vitest_or_vite_config(pkg_dir: &Path) -> (bool, bool) {
    let has_vitest_cfg = CONFIG_FILES
        .iter()
        .filter(|name| name.starts_with("vitest."))
        .any(|name| pkg_dir.join(name).is_file());
    let has_vite_test_cfg = CONFIG_FILES
        .iter()
        .filter(|name| name.starts_with("vite.config."))
        .filter_map(|name| std::fs::read_to_string(pkg_dir.join(name)).ok())
        .any(|body| body.contains("test"));
    (has_vitest_cfg, has_vite_test_cfg)
}

struct ProjectVitestSignals {
    has_dep: bool,
    has_vp_dep: bool,
    has_vitest_cfg: bool,
    has_vite_test_cfg: bool,
}

impl ProjectVitestSignals {
    fn has_any_vitest_marker(&self) -> bool {
        self.has_dep || self.has_vitest_cfg || self.has_vite_test_cfg
    }
}

fn select_launcher_from_signals(
    signals: &ProjectVitestSignals,
    lower_script: &str,
    has_vp: bool,
) -> Option<VitestLauncher> {
    if contains_word(lower_script, "vp test") {
        return Some(VitestLauncher::VitePlus);
    }
    if signals.has_vp_dep && has_vp && signals.has_any_vitest_marker() {
        return Some(VitestLauncher::VitePlus);
    }
    if contains_word(lower_script, "vitest") || signals.has_vitest_cfg {
        return Some(VitestLauncher::VitestCli);
    }
    (signals.has_dep && signals.has_vite_test_cfg).then_some(VitestLauncher::VitestCli)
}

fn detect_default_launcher(pkg_dir: &Path, has_vp: bool) -> Option<VitestLauncher> {
    let pkg_text = std::fs::read_to_string(pkg_dir.join("package.json")).ok()?;
    let pkg_val: Value = serde_json::from_str(&pkg_text).ok()?;
    let lower_script = pkg_val
        .pointer("/scripts/test")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if NON_VITEST_RUNNERS
        .iter()
        .any(|other| contains_word(&lower_script, other))
    {
        return None;
    }

    let (has_vitest_cfg, has_vite_test_cfg) = has_vitest_or_vite_config(pkg_dir);
    let signals = ProjectVitestSignals {
        has_dep: has_package_dep(&pkg_val, "vitest"),
        has_vp_dep: has_package_dep(&pkg_val, "vite-plus"),
        has_vitest_cfg,
        has_vite_test_cfg,
    };
    select_launcher_from_signals(&signals, &lower_script, has_vp)
}

fn has_package_dep(pkg_val: &Value, name: &str) -> bool {
    ["dependencies", "devDependencies", "peerDependencies"]
        .into_iter()
        .any(|section| {
            pkg_val
                .get(section)
                .and_then(Value::as_object)
                .is_some_and(|map| map.contains_key(name))
        })
}

fn is_word_boundary(bytes: &[u8], idx: Option<usize>) -> bool {
    match idx.and_then(|i| bytes.get(i)) {
        Some(&b) => !b.is_ascii_alphanumeric() && b != b'_',
        None => true,
    }
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    haystack.match_indices(needle).any(|(idx, _)| {
        is_word_boundary(bytes, idx.checked_sub(1)) && is_word_boundary(bytes, Some(idx + needle.len()))
    })
}

pub(crate) fn scope_test_importers<D: DiscoverProvider + ?Sized>(
    importers: &HashSet<String>,
    root: &Path,
    pkg_dir: &Path,
    discover: &D,
) -> Vec<String> {
    let resolved_pkg = resolve_path(pkg_dir);
    let mut matched = BTreeSet::new();
    for rel in importers {
        let abs = root.join(rel);
        let Some(name) = abs.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !discover.is_test_filename(name) {
            continue;
        }
        if let Some(pkg_rel) = relative_posix(&resolve_path(&abs), &resolved_pkg) {
            matched.insert(pkg_rel);
        }
    }
    matched.into_iter().collect()
}

fn base_launcher_args(launcher: VitestLauncher, cwd: &Path) -> Vec<String> {
    let mut args = match launcher {
        VitestLauncher::VitePlus => vec!["vp".into(), "test".into(), "run".into()],
        VitestLauncher::VitestCli => {
            if cwd.join("node_modules").join("vitest").join("vitest.mjs").is_file() {
                vec!["node".into(), "node_modules/vitest/vitest.mjs".into(), "run".into()]
            } else {
                vec!["npx".into(), "vitest".into(), "run".into()]
            }
        }
    };
    args.extend(["--bail=1", "--maxWorkers=1", "--no-file-parallelism"].into_iter().map(str::to_string));
    args
}

fn push_toggle(args: &mut Vec<String>, flag: Option<bool>, on: &str, off: &str) {
    if let Some(enabled) = flag {
        args.push(if enabled { on } else { off }.into());
    }
}

fn build_subprocess_command(
    launcher: VitestLauncher,
    config: &VitestConfig,
    cwd: &Path,
    include_filters: bool,
) -> Command {
    let mut args = base_launcher_args(launcher, cwd);
    if let Some(cfg) = &config.config_file {
        args.push("--config".into());
        args.push(cfg.clone());
    }
    for proj in &config.projects {
        args.push("--project".into());
        args.push(proj.clone());
    }
    let optional_kv = [
        ("--testNamePattern", config.test_name_pattern.as_deref()),
        ("--environment", config.environment.as_deref()),
        ("--pool", config.pool.as_deref()),
        ("--dir", config.dir.as_deref()),
        ("--root", config.vitest_root.as_deref()),
    ];
    for (flag, val) in optional_kv {
        if let Some(v) = val {
            args.push(flag.into());
            args.push(v.into());
        }
    }
    push_toggle(&mut args, config.isolate, "--isolate", "--no-isolate");
    push_toggle(&mut args, config.globals, "--globals", "--no-globals");
    if config.pass_with_no_tests {
        args.push("--passWithNoTests".into());
    }
    if let Some(ms) = config.test_timeout_ms {
        args.push(format!("--testTimeout={ms}"));
    }
    if include_filters {
        args.extend(config.test_filters.iter().cloned());
    }
    Command::Argv(args)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellQuote {
    None,
    Single,
    Double,
}

fn is_shell_expansion(ch: char, next: Option<char>) -> bool {
    ch == '`' || (ch == '$' && matches!(next, Some('(' | '{')))
}

fn step_unquoted(
    ch: char,
    next: Option<char>,
    current: &mut String,
    has_token: &mut bool,
    tokens: &mut Vec<String>,
    quote: &mut ShellQuote,
) -> bool {
    if ch.is_whitespace() {
        if *has_token {
            tokens.push(std::mem::take(current));
            *has_token = false;
        }
        return true;
    }
    let bad_meta = matches!(ch, ';' | '|' | '&' | '>' | '<' | '(' | ')')
        || is_shell_expansion(ch, next)
        || (ch == '%' && !current.contains(['\\', '/']));
    if bad_meta {
        return false;
    }
    *has_token = true;
    match ch {
        '\'' => *quote = ShellQuote::Single,
        '"' => *quote = ShellQuote::Double,
        _ => current.push(ch),
    }
    true
}

fn step_double_quoted(
    ch: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    current: &mut String,
    quote: &mut ShellQuote,
) -> bool {
    if ch == '"' {
        *quote = ShellQuote::None;
        return true;
    }
    if is_shell_expansion(ch, chars.peek().copied()) {
        return false;
    }
    if ch == '\\' && matches!(chars.peek(), Some('"' | '\\')) {
        current.push(chars.next().unwrap_or(ch));
        return true;
    }
    current.push(ch);
    true
}

fn step_shell_char(
    quote: &mut ShellQuote,
    ch: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    current: &mut String,
    has_token: &mut bool,
    tokens: &mut Vec<String>,
) -> bool {
    match *quote {
        ShellQuote::None => step_unquoted(ch, chars.peek().copied(), current, has_token, tokens, quote),
        ShellQuote::Single => {
            if ch == '\'' { *quote = ShellQuote::None; } else { current.push(ch); }
            true
        }
        ShellQuote::Double => step_double_quoted(ch, chars, current, quote),
    }
}

fn finalize_shell_tokens(
    mut tokens: Vec<String>,
    current: String,
    has_token: bool,
) -> Option<Vec<String>> {
    if has_token {
        tokens.push(current);
    }
    let first = tokens.first()?;
    if (first.contains('=') && !first.contains(['/', '\\'])) || exe_stem(first) == "cross-env" {
        return None;
    }
    Some(tokens)
}

fn tokenize_simple_shell(raw: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote = ShellQuote::None;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if !step_shell_char(&mut quote, ch, &mut chars, &mut current, &mut has_token, &mut tokens) {
            return None;
        }
    }
    if quote != ShellQuote::None {
        return None;
    }
    finalize_shell_tokens(tokens, current, has_token)
}

fn exe_stem(token: &str) -> String {
    let base = token.rsplit(['/', '\\']).next().unwrap_or(token);
    let lower = base.to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(stem) = lower.strip_suffix(suffix) {
            return stem.to_string();
        }
    }
    lower
}

fn skip_runner_prefix(tokens: &[String]) -> usize {
    let Some(first) = tokens.first() else {
        return 0;
    };
    let stem = exe_stem(first);
    if !matches!(stem.as_str(), "npx" | "pnpm" | "pnpx" | "yarn") {
        return 0;
    }
    let mut idx = 1;
    while tokens
        .get(idx)
        .is_some_and(|a| matches!(a.as_str(), "exec" | "--no-install" | "--yes" | "-y"))
    {
        idx += 1;
    }
    idx
}

fn is_vitest_node_script(tokens: &[String], idx: usize) -> bool {
    let Some(raw) = tokens.get(idx + 1) else {
        return false;
    };
    let script = raw.replace('\\', "/").to_ascii_lowercase();
    script == "vitest.mjs" || script.ends_with("/vitest.mjs")
}

fn match_launcher(tokens: &[String]) -> Option<(VitestLauncher, &[String])> {
    let idx = skip_runner_prefix(tokens);
    let stem = exe_stem(tokens.get(idx)?);
    if stem == "vp" && tokens.get(idx + 1).map(String::as_str) == Some("test") {
        return check_subcommand(VitestLauncher::VitePlus, &tokens[idx + 2..]);
    }
    if stem == "vitest" {
        return check_subcommand(VitestLauncher::VitestCli, &tokens[idx + 1..]);
    }
    if stem == "node" && is_vitest_node_script(tokens, idx) {
        return check_subcommand(VitestLauncher::VitestCli, &tokens[idx + 2..]);
    }
    None
}

fn check_subcommand(launcher: VitestLauncher, rest: &[String]) -> Option<(VitestLauncher, &[String])> {
    if let Some(first) = rest.first() {
        if first == "run" {
            return Some((launcher, &rest[1..]));
        }
        if REJECTED_SUBCOMMANDS.contains(&first.as_str()) {
            return None;
        }
    }
    Some((launcher, rest))
}

fn split_flag(token: &str) -> (&str, Option<&str>) {
    match token.split_once('=') {
        Some((flag, val)) => (flag, Some(val)),
        None => (token, None),
    }
}

fn take_opt_value<'a>(
    args: &'a [String],
    idx: &mut usize,
    inline: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(val) = inline {
        return (!val.is_empty()).then_some(val);
    }
    *idx += 1;
    args.get(*idx).map(String::as_str).filter(|s| !s.is_empty())
}

fn has_line_filter_suffix(token: &str) -> bool {
    let rest = token
        .strip_prefix(|ch: char| ch.is_ascii_alphabetic())
        .and_then(|s| s.strip_prefix(':'))
        .unwrap_or(token);
    rest.rsplit_once(':')
        .is_some_and(|(_, suffix)| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

fn is_noop_vitest_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--run"
            | "--no-watch"
            | "--silent"
            | "--color"
            | "--no-color"
            | "--fileParallelism"
            | "--file-parallelism"
            | "--no-file-parallelism"
            | "--no-fileParallelism"
    )
}

fn validate_bail_flag(args: &[String], idx: &mut usize, inline: Option<&str>) -> Option<()> {
    if let Some(val) = inline {
        return (val.parse::<usize>().ok()? > 0).then_some(());
    }
    if let Some(next) = args.get(*idx + 1)
        && let Ok(n) = next.parse::<usize>()
    {
        *idx += 1;
        return (n > 0).then_some(());
    }
    Some(())
}

fn apply_vitest_path_flag(cfg: &mut VitestConfig, flag: &str, val: &str) -> bool {
    match flag {
        "-c" | "--config" => cfg.config_file = Some(val.replace('\\', "/")),
        "--dir" => cfg.dir = Some(val.replace('\\', "/")),
        "-r" | "--root" => cfg.vitest_root = Some(val.replace('\\', "/")),
        _ => return false,
    }
    true
}

fn apply_vitest_runtime_flag(cfg: &mut VitestConfig, flag: &str, val: &str) -> Option<bool> {
    match flag {
        "--project" => cfg.projects.push(val.to_string()),
        "-t" | "--testNamePattern" | "--test-name-pattern" => cfg.test_name_pattern = Some(val.to_string()),
        "--environment" => cfg.environment = Some(val.to_string()),
        "--pool" => cfg.pool = Some(val.to_string()),
        "--testTimeout" | "--test-timeout" => {
            let ms: u64 = val.parse().ok()?;
            if ms == 0 { return None; }
            cfg.test_timeout_ms = Some(ms);
        }
        "--reporter" | "--reporters" | "--maxWorkers" | "--max-workers" => {}
        _ => return Some(false),
    }
    Some(true)
}

fn apply_vitest_toggle_flag(cfg: &mut VitestConfig, flag: &str) -> bool {
    match flag {
        "--isolate" => cfg.isolate = Some(true),
        "--no-isolate" => cfg.isolate = Some(false),
        "--globals" => cfg.globals = Some(true),
        "--no-globals" => cfg.globals = Some(false),
        "--passWithNoTests" | "--pass-with-no-tests" => cfg.pass_with_no_tests = true,
        _ => return false,
    }
    true
}

fn apply_vitest_flag(
    cfg: &mut VitestConfig,
    args: &[String],
    idx: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Option<()> {
    if is_noop_vitest_flag(flag) || apply_vitest_toggle_flag(cfg, flag) {
        return Some(());
    }
    if flag == "--bail" {
        return validate_bail_flag(args, idx, inline);
    }
    let val = take_opt_value(args, idx, inline)?;
    if apply_vitest_path_flag(cfg, flag, val) || apply_vitest_runtime_flag(cfg, flag, val)? {
        return Some(());
    }
    None
}

fn parse_vitest_args(args: &[String], launcher: VitestLauncher) -> Option<VitestConfig> {
    let mut cfg = VitestConfig {
        test_filters: Vec::new(),
        filter_source: FilterSource::Unfiltered,
        related_source: None,
        launcher,
        config_file: None,
        projects: Vec::new(),
        test_name_pattern: None,
        environment: None,
        pool: None,
        isolate: None,
        globals: None,
        dir: None,
        vitest_root: None,
        pass_with_no_tests: false,
        test_timeout_ms: None,
    };

    let mut idx = 0usize;
    while let Some(token) = args.get(idx) {
        if !token.starts_with('-') {
            if has_line_filter_suffix(token) {
                return None;
            }
            cfg.test_filters.push(token.replace('\\', "/"));
            idx += 1;
            continue;
        }
        let (flag, inline) = split_flag(token);
        apply_vitest_flag(&mut cfg, args, &mut idx, flag, inline)?;
        idx += 1;
    }

    if !cfg.test_filters.is_empty() {
        cfg.filter_source = FilterSource::Explicit;
    }
    Some(cfg)
}

/// True when `--test-command` is a supported Vitest command with explicit test file filters.
pub(crate) fn override_has_explicit_vitest_filters(raw: &str) -> bool {
    let Some(tokens) = tokenize_simple_shell(raw) else {
        return false;
    };
    let Some((launcher, rest)) = match_launcher(&tokens) else {
        return false;
    };
    parse_vitest_args(rest, launcher).is_some_and(|cfg| !cfg.test_filters.is_empty())
}

pub(crate) enum RunScript {
    Driver,
    ProbeSetup,
}

/// Write an embedded Vitest helper script (`vitest_driver.mjs` + `vitest_schemata.mjs`,
/// or hit-probe setupFile) into `run_dir`.
pub(crate) fn write_run_script(run_dir: &Path, kind: RunScript) -> std::io::Result<PathBuf> {
    match kind {
        RunScript::Driver => {
            std::fs::write(run_dir.join(SCHEMATA_DRIVER_FILENAME), SCHEMATA_DRIVER_SCRIPT)?;
            let path = run_dir.join(DRIVER_FILENAME);
            std::fs::write(&path, DRIVER_SCRIPT)?;
            Ok(path)
        }
        RunScript::ProbeSetup => {
            let path = run_dir.join(PROBE_SETUP_FILENAME);
            std::fs::write(&path, crate::probe::PROBE_SETUP_SCRIPT)?;
            Ok(path)
        }
    }
}

/// Lazily write `.mutator-probe-setup.mjs` once into `dir`, caching its path in `slot`.
pub(crate) fn ensure_probe_setup_in(dir: &Path, slot: &mut Option<PathBuf>) -> std::io::Result<PathBuf> {
    if let Some(p) = slot
        && p.is_file()
    {
        return Ok(p.clone());
    }
    let p = write_run_script(dir, RunScript::ProbeSetup)?;
    *slot = Some(p.clone());
    Ok(p)
}

static RESOLVED_NODE_CACHE: std::sync::LazyLock<Mutex<std::collections::HashMap<PathBuf, PathBuf>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn read_vite_plus_data_dir(shim_path: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(shim_path.with_extension("shim")).ok()?;
    if !text.contains("vite-plus-shim") {
        return None;
    }
    text.lines()
        .find_map(|line| line.strip_prefix("data="))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn lookup_cache_entry<'a>(entries: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a Value> {
    if let Some(found) = entries.get(key) {
        return Some(found);
    }
    #[cfg(windows)]
    {
        entries
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn find_cached_node_version(data_dir: &Path, work_dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(data_dir.join("cache").join("resolve_cache.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let entries = val.get("entries")?.as_object()?;
    let mut cur = Some(resolve_path(work_dir));
    while let Some(dir) = cur {
        let key = dir.to_string_lossy();
        if let Some(ver) = lookup_cache_entry(entries, key.as_ref())
            .and_then(|e| e.get("version"))
            .and_then(Value::as_str)
        {
            return Some(ver.to_string());
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
    None
}

fn resolve_vite_plus_shim_fast(shim_path: &Path, work_dir: &Path) -> Option<PathBuf> {
    let data_dir = read_vite_plus_data_dir(shim_path)?;
    let ver = find_cached_node_version(&data_dir, work_dir)?;
    let node_rel = if cfg!(windows) {
        PathBuf::from("js_runtime").join("node").join(&ver).join("node.exe")
    } else {
        PathBuf::from("js_runtime").join("node").join(&ver).join("bin").join("node")
    };
    let candidate = data_dir.join(node_rel);
    candidate.is_file().then_some(candidate)
}

fn probe_node_exec_path(shim_path: &Path, work_dir: &Path) -> Option<PathBuf> {
    let output = ProcessCommand::new(shim_path)
        .args(["-p", "process.execPath"])
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let resolved = PathBuf::from(trimmed);
    resolved.is_file().then_some(resolved)
}

/// Resolve the underlying real `node` binary, bypassing multi-layer shims (`vite-plus/bin/node.exe -> vp.exe -> node`).
pub(crate) fn resolve_node_binary(work_dir: &Path) -> Option<PathBuf> {
    let shim = which_program("node", work_dir)?;
    if let Ok(guard) = RESOLVED_NODE_CACHE.lock()
        && let Some(cached) = guard.get(&shim)
        && cached.is_file()
    {
        return Some(cached.clone());
    }
    let resolved = resolve_vite_plus_shim_fast(&shim, work_dir)
        .or_else(|| probe_node_exec_path(&shim, work_dir))
        .unwrap_or_else(|| shim.clone());
    if let Ok(mut guard) = RESOLVED_NODE_CACHE.lock() {
        guard.insert(shim, resolved.clone());
    }
    Some(resolved)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DriverCliOptions<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    config: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    project: &'a Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_name_pattern: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dir: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    root: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pool: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    isolate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    globals: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_timeout: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pass_with_no_tests: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SchemataFileSpec {
    pub target_file_rel: String,
    pub target_file_abs: String,
    pub schemata_source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SchemataInit {
    pub shared_vite_server: bool,
    pub prune_projects: bool,
    pub fs_module_cache: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs_module_cache_path: Option<String>,
    pub files: Vec<SchemataFileSpec>,
    pub isolate: bool,
    pub persistent_pool: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InitRequest<'a> {
    v: u32,
    id: u64,
    op: &'static str,
    cwd: &'a str,
    worker_cache_dir: &'a str,
    filters: &'a [String],
    related_source: Option<&'a str>,
    prune_projects: bool,
    cli_options: DriverCliOptions<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schemata: Option<&'a SchemataInit>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SetSchemataFilesRequest<'a> {
    v: u32,
    id: u64,
    op: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<&'a [SchemataFileSpec]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filters: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    related_source: Option<&'a str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RestoreFileEntry {
    rel: String,
    abs: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RetargetRequest<'a> {
    v: u32,
    id: u64,
    op: &'static str,
    filters: &'a [String],
    related_source: Option<&'a str>,
    restore_files: Vec<RestoreFileEntry>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SimpleOpRequest {
    v: u32,
    id: u64,
    op: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunRequest<'a> {
    v: u32,
    id: u64,
    op: &'static str,
    mutated_file_rel: Option<&'a str>,
    mutated_file_abs: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    extra_mutated_files: Vec<RestoreFileEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_setup_file: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    collect_diagnostics: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    sort_shortest_first: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    route_specs: Option<&'a [RouteSpec]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_mutant_id: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    active_mutant_ids: Vec<usize>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    disable_bail: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_source: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_file_rel: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_file_abs: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    probing: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriverReply {
    id: i64,
    ok: bool,
    kind: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    passed: bool,
    #[serde(default)]
    dirty: bool,
    #[serde(default)]
    failed_tests: usize,
    #[serde(default)]
    total_tests: usize,
    #[serde(default)]
    unhandled_errors: usize,
    #[serde(default)]
    seconds: f64,
    #[serde(default)]
    output_tail: String,
    #[serde(default)]
    failing_spec_rel: Option<String>,
    #[serde(default)]
    failing_test_ids: Vec<String>,
    #[serde(default)]
    failing_spec_rels: Vec<String>,
    #[serde(default)]
    spec_diagnostics: Vec<SpecDiag>,
}

#[derive(Clone, Default)]
pub(crate) struct TailBuffer {
    inner: Arc<Mutex<VecDeque<u8>>>,
}

impl TailBuffer {
    pub(crate) fn push_line(&self, line: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for b in line.as_bytes() {
            if guard.len() >= DIAGNOSTIC_TAIL_LIMIT {
                guard.pop_front();
            }
            guard.push_back(*b);
        }
        if guard.len() >= DIAGNOSTIC_TAIL_LIMIT {
            guard.pop_front();
        }
        guard.push_back(b'\n');
    }

    pub(crate) fn snapshot_tail(&self, max_bytes: usize) -> String {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let len = guard.len();
        let skip = len.saturating_sub(max_bytes);
        let bytes: Vec<u8> = guard.iter().skip(skip).copied().collect();
        String::from_utf8_lossy(&bytes).trim().to_string()
    }
}

/// Live handle to one per-worker persistent Node + Vitest process.
pub(crate) struct VitestWorker {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    events_rx: mpsc::Receiver<DriverReply>,
    tail: TailBuffer,
    _stdout_thread: Option<JoinHandle<()>>,
    _stderr_thread: Option<JoinHandle<()>>,
    next_id: u64,
    alive: bool,
}

pub(crate) struct WorkerSpawnSpec<'a> {
    pub driver_path: &'a Path,
    pub worker_root: &'a Path,
    pub work_dir: &'a Path,
    pub config: &'a VitestConfig,
    pub boot_timeout: f64,
    pub verbose: bool,
    pub prune_projects: bool,
    pub schemata: Option<&'a SchemataInit>,
}

#[derive(Default)]
struct RunOnceArgs<'a> {
    mutated_file_rel: Option<&'a str>,
    mutated_file_abs: Option<&'a Path>,
    extra_mutated_files: &'a [(String, PathBuf)],
    timeout: Option<f64>,
    probe_setup_file: Option<&'a Path>,
    collect_diagnostics: bool,
    sort_shortest_first: bool,
    route_specs: Option<&'a [RouteSpec]>,
    active_mutant_id: Option<usize>,
    active_mutant_ids: &'a [usize],
    disable_bail: bool,
    fallback_source: Option<&'a str>,
    fallback_file_rel: Option<&'a str>,
    fallback_file_abs: Option<&'a str>,
    probing: bool,
}

impl VitestWorker {
    #[cfg(test)]
    pub(crate) fn spawn(
        driver_path: &Path,
        worker_root: &Path,
        work_dir: &Path,
        config: &VitestConfig,
        boot_timeout: f64,
        verbose: bool,
    ) -> Result<SpawnOutcome, VitestDriverError> {
        Self::spawn_with_spec(&WorkerSpawnSpec {
            driver_path,
            worker_root,
            work_dir,
            config,
            boot_timeout,
            verbose,
            prune_projects: true,
            schemata: None,
        })
    }

    pub(crate) fn spawn_with_spec(spec: &WorkerSpawnSpec<'_>) -> Result<SpawnOutcome, VitestDriverError> {
        let worker = Self::spawn_process(spec.driver_path, spec.work_dir, spec.verbose)?;
        let cache_dir = spec.worker_root.join(".mutator-vite-cache");
        let work_dir_posix = spec.work_dir.to_string_lossy().replace('\\', "/");
        let cache_dir_posix = cache_dir.to_string_lossy().replace('\\', "/");
        worker.init_session(
            &work_dir_posix,
            &cache_dir_posix,
            spec.config,
            spec.boot_timeout,
            spec.prune_projects,
            spec.schemata,
        )
    }

    fn spawn_process(
        driver_path: &Path,
        work_dir: &Path,
        verbose: bool,
    ) -> Result<Self, VitestDriverError> {
        let node_bin = resolve_node_binary(work_dir)
            .ok_or_else(|| VitestDriverError::SpawnFailed("node executable not found".into()))?;
        let sentinel = format!("__MUTATOR_VITEST_{}__ ", uuid::Uuid::new_v4().simple());
        if verbose {
            eprintln!("+ ({}) {} {}", work_dir.display(), node_bin.display(), driver_path.display());
        }
        let mut proc = ProcessCommand::new(&node_bin);
        proc.arg(driver_path)
            .current_dir(work_dir)
            .env("MUTATOR_VITEST_SENTINEL", &sentinel)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_process_group(&mut proc);

        let mut child = proc
            .spawn()
            .map_err(|e| VitestDriverError::SpawnFailed(e.to_string()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| VitestDriverError::SpawnFailed("missing child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| VitestDriverError::SpawnFailed("missing child stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| VitestDriverError::SpawnFailed("missing child stderr".into()))?;

        let tail = TailBuffer::default();
        let (events_tx, events_rx) = mpsc::channel();
        let stdout_thread = spawn_protocol_reader(stdout, sentinel, events_tx, tail.clone());
        let stderr_thread = spawn_stderr_drain(stderr, tail.clone(), verbose);
        Ok(Self {
            child,
            stdin: Some(BufWriter::new(stdin)),
            events_rx,
            tail,
            _stdout_thread: Some(stdout_thread),
            _stderr_thread: Some(stderr_thread),
            next_id: 1,
            alive: true,
        })
    }

    fn init_session(
        mut self,
        work_dir_posix: &str,
        cache_dir_posix: &str,
        config: &VitestConfig,
        boot_timeout: f64,
        prune_projects: bool,
        schemata: Option<&SchemataInit>,
    ) -> Result<SpawnOutcome, VitestDriverError> {
        let id = self.alloc_id();
        let req = InitRequest {
            v: 1,
            id,
            op: "init",
            cwd: work_dir_posix,
            worker_cache_dir: cache_dir_posix,
            filters: &config.test_filters,
            related_source: config.related_source.as_deref(),
            prune_projects,
            cli_options: DriverCliOptions {
                config: config.config_file.as_deref(),
                project: &config.projects,
                test_name_pattern: config.test_name_pattern.as_deref(),
                dir: config.dir.as_deref(),
                root: config.vitest_root.as_deref(),
                environment: config.environment.as_deref(),
                pool: config.pool.as_deref(),
                isolate: config.isolate,
                globals: config.globals,
                test_timeout: config.test_timeout_ms,
                pass_with_no_tests: config.pass_with_no_tests,
            },
            schemata,
        };
        if let Err(err) = self.write_json_line(&req) {
            self.kill_and_reap();
            return Err(err);
        }
        let started = Instant::now();
        match self.recv_reply(id, Some(boot_timeout)) {
            Ok(Some(reply)) if reply.ok && reply.kind == "ready" => Ok(SpawnOutcome::Ready(self)),
            Ok(Some(reply)) if reply.kind == "no_specs" => Ok(SpawnOutcome::NoSpecs(self)),
            Ok(Some(reply)) => {
                let output_tail = self.tail.snapshot_tail(4096);
                let reason = non_empty_or(reply.error, || format!("driver {} failed", reply.kind));
                self.close();
                Err(VitestDriverError::InitFailed { reason, output_tail })
            }
            Ok(None) => {
                self.kill_and_reap();
                Err(VitestDriverError::BootTimeout {
                    seconds: started.elapsed().as_secs_f64(),
                })
            }
            Err(err) => {
                self.kill_and_reap();
                Err(err)
            }
        }
    }

    fn interpret_retarget_reply(
        &mut self,
        reply: Result<Option<DriverReply>, VitestDriverError>,
        timeout: f64,
    ) -> Result<RetargetOutcome, VitestDriverError> {
        match reply {
            Ok(Some(r)) if r.ok && r.kind == "ready" => Ok(RetargetOutcome::Ready),
            Ok(Some(r)) if r.kind == "no_specs" => Ok(RetargetOutcome::NoSpecs),
            Ok(Some(r)) if r.kind == "pruned_project_miss" => {
                Ok(RetargetOutcome::PrunedProjectMiss)
            }
            Ok(Some(r)) => Err(VitestDriverError::InitFailed {
                reason: non_empty_or(r.error, || "retarget failed".into()),
                output_tail: self.tail.snapshot_tail(4096),
            }),
            Ok(None) => {
                self.kill_and_reap();
                Err(VitestDriverError::BootTimeout { seconds: timeout })
            }
            Err(err) => {
                self.kill_and_reap();
                Err(err)
            }
        }
    }

    /// Retarget an already-booted Vitest worker to a new set of filters/source file without restarting Node/Vite.
    pub(crate) fn retarget(
        &mut self,
        config: &VitestConfig,
        restore_files: &[(String, PathBuf)],
        timeout: f64,
    ) -> Result<RetargetOutcome, VitestDriverError> {
        if !self.alive {
            return Err(VitestDriverError::ProcessExitedEarly {
                code: None,
                output_tail: self.tail.snapshot_tail(4096),
            });
        }
        let id = self.alloc_id();
        let req = RetargetRequest {
            v: 1,
            id,
            op: "retarget",
            filters: &config.test_filters,
            related_source: config.related_source.as_deref(),
            restore_files: restore_files
                .iter()
                .map(|(rel, abs)| RestoreFileEntry {
                    rel: rel.clone(),
                    abs: abs.to_string_lossy().replace('\\', "/"),
                })
                .collect(),
        };
        if let Err(err) = self.write_json_line(&req) {
            self.kill_and_reap();
            return Err(err);
        }
        let reply = self.recv_reply(id, Some(timeout));
        self.interpret_retarget_reply(reply, timeout)
    }

    /// Retarget an already-booted Schemata worker to new transformed file(s) and/or spec filters
    /// without restarting Node/Vite. Passing `files: None` only updates filters (zero invalidation).
    pub(crate) fn set_schemata_files(
        &mut self,
        files: Option<&[SchemataFileSpec]>,
        filters: Option<&[String]>,
        related_source: Option<&str>,
        timeout: f64,
    ) -> Result<RetargetOutcome, VitestDriverError> {
        if !self.alive {
            return Err(VitestDriverError::ProcessExitedEarly {
                code: None,
                output_tail: self.tail.snapshot_tail(4096),
            });
        }
        let id = self.alloc_id();
        let req = SetSchemataFilesRequest {
            v: 1,
            id,
            op: "set_schemata_files",
            files,
            filters,
            related_source,
        };
        if let Err(err) = self.write_json_line(&req) {
            self.kill_and_reap();
            return Err(err);
        }
        let reply = self.recv_reply(id, Some(timeout));
        self.interpret_retarget_reply(reply, timeout)
    }

    fn send_simple_ready_op(
        &mut self,
        op: &'static str,
        fallback_reason: &'static str,
        timeout: f64,
    ) -> Result<(), VitestDriverError> {
        let id = self.alloc_id();
        let req = SimpleOpRequest { v: 1, id, op };
        self.write_json_line(&req)?;
        match self.recv_reply(id, Some(timeout))? {
            Some(reply) if reply.ok && reply.kind == "ready" => Ok(()),
            Some(reply) => Err(VitestDriverError::InitFailed {
                reason: non_empty_or(reply.error, || fallback_reason.into()),
                output_tail: self.tail.snapshot_tail(4096),
            }),
            None => {
                self.kill_and_reap();
                Err(VitestDriverError::BootTimeout { seconds: timeout })
            }
        }
    }

    /// Re-initialize an active Schemata worker in `isolate: true` mode inside the same Node process.
    pub(crate) fn switch_isolate(&mut self, timeout: f64) -> Result<(), VitestDriverError> {
        self.send_simple_ready_op("switch_isolate", "switch_isolate failed", timeout)
    }

    pub(crate) fn widen_to_unfiltered(&mut self, timeout: f64) -> Result<(), VitestDriverError> {
        self.send_simple_ready_op("widen", "widening matched no specs", timeout)
    }

    #[cfg(test)]
    pub(crate) fn run_baseline(
        &mut self,
        timeout: Option<f64>,
    ) -> Result<VitestRunOutcome, VitestDriverError> {
        self.run_once(RunOnceArgs {
            timeout,
            ..RunOnceArgs::default()
        })
    }

    pub(crate) fn run_baseline_probed(
        &mut self,
        mutated_file_rel: Option<&str>,
        mutated_file_abs: Option<&Path>,
        extra_mutated_files: &[(String, PathBuf)],
        timeout: Option<f64>,
        probe_setup_file: Option<&Path>,
    ) -> Result<VitestRunOutcome, VitestDriverError> {
        self.run_once(RunOnceArgs {
            mutated_file_rel,
            mutated_file_abs,
            extra_mutated_files,
            timeout,
            probe_setup_file,
            collect_diagnostics: true,
            sort_shortest_first: true,
            ..RunOnceArgs::default()
        })
    }

    pub(crate) fn run_schemata_baseline_probed(
        &mut self,
        timeout: Option<f64>,
        probe_setup_file: Option<&Path>,
        route_specs: Option<&[RouteSpec]>,
    ) -> Result<VitestRunOutcome, VitestDriverError> {
        let probing = probe_setup_file.is_some();
        self.run_once(RunOnceArgs {
            timeout,
            probe_setup_file,
            collect_diagnostics: probing,
            sort_shortest_first: probing,
            route_specs,
            active_mutant_id: Some(0),
            probing,
            ..RunOnceArgs::default()
        })
    }

    pub(crate) fn run_schemata_mutant_routed(
        &mut self,
        active_mutant_id: usize,
        fallback_file_rel: Option<&str>,
        fallback_file_abs: Option<&str>,
        fallback_source: Option<&str>,
        timeout: f64,
        route_specs: Option<&[RouteSpec]>,
    ) -> Result<VitestRunOutcome, VitestDriverError> {
        self.run_once(RunOnceArgs {
            timeout: Some(timeout),
            route_specs,
            active_mutant_id: Some(active_mutant_id),
            fallback_source,
            fallback_file_rel,
            fallback_file_abs,
            ..RunOnceArgs::default()
        })
    }

    pub(crate) fn run_schemata_batch_routed(
        &mut self,
        active_mutant_ids: &[usize],
        timeout: f64,
        route_specs: &[RouteSpec],
    ) -> Result<VitestRunOutcome, VitestDriverError> {
        self.run_once(RunOnceArgs {
            timeout: Some(timeout),
            route_specs: Some(route_specs),
            active_mutant_id: Some(0),
            active_mutant_ids,
            disable_bail: true,
            ..RunOnceArgs::default()
        })
    }

    #[cfg(test)]
    pub(crate) fn run_mutant(
        &mut self,
        mutated_file_rel: &str,
        mutated_file_abs: &Path,
        timeout: f64,
    ) -> Result<VitestRunOutcome, VitestDriverError> {
        self.run_mutant_routed(mutated_file_rel, mutated_file_abs, timeout, None)
    }

    pub(crate) fn run_mutant_routed(
        &mut self,
        mutated_file_rel: &str,
        mutated_file_abs: &Path,
        timeout: f64,
        route_specs: Option<&[RouteSpec]>,
    ) -> Result<VitestRunOutcome, VitestDriverError> {
        self.run_once(RunOnceArgs {
            mutated_file_rel: Some(mutated_file_rel),
            mutated_file_abs: Some(mutated_file_abs),
            timeout: Some(timeout),
            route_specs,
            ..RunOnceArgs::default()
        })
    }

    fn run_once(&mut self, args: RunOnceArgs<'_>) -> Result<VitestRunOutcome, VitestDriverError> {
        if !self.alive {
            return Err(VitestDriverError::ProcessExitedEarly {
                code: None,
                output_tail: self.tail.snapshot_tail(4096),
            });
        }
        let abs_posix = args.mutated_file_abs.map(|p| p.to_string_lossy().replace('\\', "/"));
        let probe_posix = args.probe_setup_file.map(|p| p.to_string_lossy().replace('\\', "/"));
        let extra_entries: Vec<RestoreFileEntry> = args
            .extra_mutated_files
            .iter()
            .map(|(rel, abs)| RestoreFileEntry {
                rel: rel.clone(),
                abs: abs.to_string_lossy().replace('\\', "/"),
            })
            .collect();
        let id = self.alloc_id();
        let req = RunRequest {
            v: 1,
            id,
            op: "run",
            mutated_file_rel: args.mutated_file_rel,
            mutated_file_abs: abs_posix.as_deref(),
            extra_mutated_files: extra_entries,
            probe_setup_file: probe_posix.as_deref(),
            collect_diagnostics: args.collect_diagnostics,
            sort_shortest_first: args.sort_shortest_first,
            route_specs: args.route_specs,
            active_mutant_id: args.active_mutant_id,
            active_mutant_ids: args.active_mutant_ids.to_vec(),
            disable_bail: args.disable_bail,
            fallback_source: args.fallback_source,
            fallback_file_rel: args.fallback_file_rel,
            fallback_file_abs: args.fallback_file_abs,
            probing: args.probing,
        };
        if let Err(err) = self.write_json_line(&req) {
            self.kill_and_reap();
            return Err(err);
        }
        let started = Instant::now();
        match self.recv_reply(id, args.timeout) {
            Ok(Some(reply)) if reply.ok && reply.kind == "result" => Ok(VitestRunOutcome::Completed {
                passed: reply.passed,
                seconds: reply.seconds.max(0.0),
                failed_tests: reply.failed_tests,
                total_tests: reply.total_tests,
                unhandled_errors: reply.unhandled_errors,
                dirty: reply.dirty,
                output_tail: non_empty_or(reply.output_tail, || self.tail.snapshot_tail(4096)),
                failing_spec_rel: reply.failing_spec_rel,
                failing_test_ids: reply.failing_test_ids,
                failing_spec_rels: reply.failing_spec_rels,
                spec_diagnostics: reply.spec_diagnostics,
            }),
            Ok(Some(reply)) => Err(VitestDriverError::ProtocolError {
                detail: non_empty_or(reply.error, || format!("unexpected driver reply kind={}", reply.kind)),
                output_tail: self.tail.snapshot_tail(4096),
            }),
            Ok(None) => {
                self.kill_and_reap();
                Ok(VitestRunOutcome::TimedOut {
                    seconds: started.elapsed().as_secs_f64(),
                })
            }
            Err(err) => {
                self.kill_and_reap();
                Err(err)
            }
        }
    }

    pub(crate) fn close(mut self) {
        self.shutdown_gracefully();
    }

    fn alloc_id(&mut self) -> u64 {
        alloc_ipc_id(&mut self.next_id)
    }

    fn write_json_line<T: Serialize>(&mut self, payload: &T) -> Result<(), VitestDriverError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(VitestDriverError::ProcessExitedEarly {
                code: None,
                output_tail: self.tail.snapshot_tail(4096),
            });
        };
        let encoded = serde_json::to_string(payload).map_err(|e| VitestDriverError::ProtocolError {
            detail: e.to_string(),
            output_tail: String::new(),
        })?;
        if let Err(err) = writeln!(stdin, "{encoded}").and_then(|()| stdin.flush()) {
            return Err(VitestDriverError::ProcessExitedEarly {
                code: self.exit_code(),
                output_tail: format!("stdin write failed: {err}\n{}", self.tail.snapshot_tail(4096)),
            });
        }
        Ok(())
    }

    fn recv_next_event(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Option<DriverReply>, VitestDriverError> {
        let res = match deadline {
            Some(dl) => {
                let remaining = dl.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(None);
                }
                self.events_rx.recv_timeout(remaining)
            }
            None => self.events_rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match res {
            Ok(reply) => Ok(Some(reply)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                reap_bounded(&mut self.child, Duration::from_millis(200));
                Err(VitestDriverError::ProcessExitedEarly {
                    code: self.exit_code(),
                    output_tail: self.tail.snapshot_tail(4096),
                })
            }
        }
    }

    fn recv_reply(
        &mut self,
        expected_id: u64,
        timeout: Option<f64>,
    ) -> Result<Option<DriverReply>, VitestDriverError> {
        let deadline = timeout.map(|s| Instant::now() + Duration::from_secs_f64(s.max(0.0)));
        while let Some(received) = self.recv_next_event(deadline)? {
            if received.id == expected_id as i64 || received.id < 0 {
                return Ok(Some(received));
            }
        }
        Ok(None)
    }

    fn exit_code(&mut self) -> Option<i32> {
        self.child.try_wait().ok().flatten().and_then(|s| s.code())
    }

    fn kill_and_reap(&mut self) {
        kill_worker_state(
            &mut self.alive,
            &mut self.child,
            WorkerIo {
                stdin: &mut self.stdin,
                stdout_thread: &mut self._stdout_thread,
                stderr_thread: &mut self._stderr_thread,
            },
            POST_KILL_REAP,
        );
    }

    fn shutdown_gracefully(&mut self) {
        if !self.alive {
            return;
        }
        self.alive = false;
        let id = self.alloc_id();
        let _ = self.write_json_line(&SimpleOpRequest {
            v: 1,
            id,
            op: "close",
        });
        let _ = self.stdin.take();
        reap_bounded(&mut self.child, CLOSE_GRACE);
        if matches!(self.child.try_wait(), Ok(None)) {
            terminate_process_tree(&mut self.child);
            reap_bounded(&mut self.child, POST_KILL_REAP);
        }
        let _ = self._stdout_thread.take();
        let _ = self._stderr_thread.take();
    }
}

impl Drop for VitestWorker {
    fn drop(&mut self) {
        self.shutdown_gracefully();
    }
}

fn spawn_protocol_reader<R: Read + Send + 'static>(
    stdout: R,
    sentinel: String,
    events_tx: mpsc::Sender<DriverReply>,
    tail: TailBuffer,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if let Some(json_str) = trimmed.strip_prefix(&sentinel) {
                        if let Ok(reply) = serde_json::from_str::<DriverReply>(json_str) {
                            let _ = events_tx.send(reply);
                        } else {
                            tail.push_line(trimmed);
                        }
                    } else if !trimmed.is_empty() {
                        tail.push_line(trimmed);
                    }
                }
            }
        }
    })
}

pub(crate) fn alloc_ipc_id(next_id: &mut u64) -> u64 {
    let id = *next_id;
    *next_id += 1;
    id
}

pub(crate) struct WorkerIo<'a> {
    pub stdin: &'a mut Option<BufWriter<ChildStdin>>,
    pub stdout_thread: &'a mut Option<JoinHandle<()>>,
    pub stderr_thread: &'a mut Option<JoinHandle<()>>,
}

pub(crate) fn kill_worker_state(
    alive: &mut bool,
    child: &mut Child,
    io: WorkerIo<'_>,
    reap_wait: Duration,
) {
    *alive = false;
    kill_and_reap_worker(
        child,
        io.stdin,
        (io.stdout_thread, io.stderr_thread),
        reap_wait,
    );
}

pub(crate) fn kill_and_reap_worker(
    child: &mut Child,
    stdin: &mut Option<BufWriter<ChildStdin>>,
    threads: (&mut Option<JoinHandle<()>>, &mut Option<JoinHandle<()>>),
    reap_wait: Duration,
) {
    let _ = stdin.take();
    terminate_process_tree(child);
    reap_bounded(child, reap_wait);
    let _ = threads.0.take();
    let _ = threads.1.take();
}

pub(crate) fn spawn_tagged_stderr_drain<R: Read + Send + 'static>(
    stderr: R,
    tail: TailBuffer,
    verbose: bool,
    tag: &'static str,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if !trimmed.is_empty() {
                        if verbose {
                            eprintln!("[{tag}] {trimmed}");
                        }
                        tail.push_line(trimmed);
                    }
                }
            }
        }
    })
}

fn spawn_stderr_drain<R: Read + Send + 'static>(
    stderr: R,
    tail: TailBuffer,
    verbose: bool,
) -> JoinHandle<()> {
    spawn_tagged_stderr_drain(stderr, tail, verbose, "vitest-worker")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct JsTestDiscover;
    impl DiscoverProvider for JsTestDiscover {
        fn language_of(&self, path: &Path) -> Option<&'static str> {
            let ext = path.extension()?.to_str()?;
            match ext {
                "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some("typescript"),
                "vue" => Some("vue"),
                _ => None,
            }
        }
        fn is_test_filename(&self, file_name: &str) -> bool {
            file_name.ends_with(".spec.ts")
                || file_name.ends_with(".test.ts")
                || file_name.ends_with(".spec.vue")
        }
        fn skip_dirs(&self) -> &[&str] {
            &["node_modules", "dist", "target"]
        }
        fn test_dirs(&self) -> &[&str] {
            &["tests", "__tests__"]
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mutator_vitest_test_{name}_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn override_parser_handles_vp_and_vitest_and_rejects_unsafe_flags() {
        let root = temp_dir("override");
        std::fs::create_dir_all(root.join("node_modules").join("vitest")).unwrap();
        std::fs::write(
            root.join("node_modules").join("vitest").join("package.json"),
            "{}",
        )
        .unwrap();

        let vp_plan = plan_override(
            "vp test run src/platforms/adapters/pinduoduo/injected/__tests__/store-mutation-watch.spec.ts",
            &root,
            PersistentRunnerMode::Auto,
            true,
            true,
        )
        .unwrap();
        match vp_plan {
            TestPlan::VitestPersistent {
                config,
                fallback,
                unfiltered_fallback,
                cwd,
            } => {
                assert_eq!(cwd, root);
                assert_eq!(config.filter_source, FilterSource::Explicit);
                assert_eq!(
                    config.test_filters,
                    vec!["src/platforms/adapters/pinduoduo/injected/__tests__/store-mutation-watch.spec.ts"]
                );
                assert_eq!(config.launcher, VitestLauncher::VitePlus);
                assert_eq!(
                    fallback,
                    Command::Argv(vec![
                        "vp".into(),
                        "test".into(),
                        "run".into(),
                        "--bail=1".into(),
                        "--maxWorkers=1".into(),
                        "--no-file-parallelism".into(),
                        "src/platforms/adapters/pinduoduo/injected/__tests__/store-mutation-watch.spec.ts".into(),
                    ])
                );
                assert_eq!(
                    unfiltered_fallback,
                    Command::Argv(vec![
                        "vp".into(),
                        "test".into(),
                        "run".into(),
                        "--bail=1".into(),
                        "--maxWorkers=1".into(),
                        "--no-file-parallelism".into(),
                    ])
                );
            }
            other => panic!("expected VitestPersistent, got {other:?}"),
        }

        let vitest_plan = plan_override(
            r#"vitest run src\a\b.spec.ts --project default -t "case name" --testTimeout=3000"#,
            &root,
            PersistentRunnerMode::Disabled,
            true,
            true,
        )
        .unwrap();
        match vitest_plan {
            TestPlan::Subprocess { command, .. } => {
                assert_eq!(
                    command,
                    Command::Argv(vec![
                        "npx".into(),
                        "vitest".into(),
                        "run".into(),
                        "--bail=1".into(),
                        "--maxWorkers=1".into(),
                        "--no-file-parallelism".into(),
                        "--project".into(),
                        "default".into(),
                        "--testNamePattern".into(),
                        "case name".into(),
                        "--testTimeout=3000".into(),
                        "src/a/b.spec.ts".into(),
                    ])
                );
            }
            other => panic!("expected Subprocess when Disabled, got {other:?}"),
        }

        for rejected in [
            "vp test run foo.spec.ts && echo done",
            "vp test --watch",
            "vitest run --coverage",
            "vitest run --bail=0",
            "vitest run --unknown-flag foo",
            "vitest run foo.spec.ts:42",
            "FOO=1 vitest run",
            "vitest bench foo.bench.ts",
        ] {
            assert!(
                plan_override(rejected, &root, PersistentRunnerMode::Auto, true, true).is_none(),
                "expected rejection for {rejected:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn default_detection_scopes_importers_and_skips_non_vitest_runners() {
        let root = temp_dir("default_detect");
        let pkg = root.join("packages").join("app");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"scripts":{"test":"vp test run"},"devDependencies":{"vite-plus":"^1.8.0"}}"#,
        )
        .unwrap();
        std::fs::write(pkg.join("vite.config.ts"), "export default { test: {} }\n").unwrap();
        let src = pkg.join("src").join("calc.ts");
        std::fs::write(&src, "export const x = 1;\n").unwrap();

        let importers = HashSet::from([
            "tests/setup/node-runtime.ts".to_string(),
            "packages/other/src/other.spec.ts".to_string(),
            "packages/app/src/calc.spec.ts".to_string(),
            "packages/app/src/helper.ts".to_string(),
        ]);
        let req = TestPlanRequest {
            root: &root,
            source: &src,
            language: "typescript",
            override_cmd: None,
            importers: &importers,
            persistent_mode: PersistentRunnerMode::Auto,
            allows_persistent: true,
        };
        let env = EnvCapabilities {
            has_node: true,
            has_vitest_pkg: true,
            has_vp: true,
        };
        let planned = plan_default(&req, &resolve_path(&root), &resolve_path(&pkg), &JsTestDiscover, &env)
            .expect("expected vitest plan");
        match planned {
            TestPlan::VitestPersistent { config, cwd, .. } => {
                assert_eq!(cwd, resolve_path(&pkg));
                assert_eq!(config.filter_source, FilterSource::ImportGraph);
                assert_eq!(config.test_filters, vec!["src/calc.spec.ts".to_string()]);
            }
            other => panic!("expected VitestPersistent, got {other:?}"),
        }

        std::fs::write(
            pkg.join("package.json"),
            r#"{"scripts":{"test":"jest --runInBand"}}"#,
        )
        .unwrap();
        assert!(detect_default_launcher(&pkg, true).is_none());

        std::fs::write(
            pkg.join("package.json"),
            r#"{"scripts":{"test":"custom"},"devDependencies":{"vite-plus":"^1.8.0"}}"#,
        )
        .unwrap();
        assert_eq!(detect_default_launcher(&pkg, true), Some(VitestLauncher::VitePlus));

        std::fs::write(pkg.join("package.json"), r#"{"scripts":{"test":"vitest"}}"#).unwrap();
        assert_eq!(detect_default_launcher(&pkg, false), Some(VitestLauncher::VitestCli));

        std::fs::write(
            pkg.join("package.json"),
            r#"{"devDependencies":{"vitest":"^3.0.0"}}"#,
        )
        .unwrap();
        assert_eq!(detect_default_launcher(&pkg, false), Some(VitestLauncher::VitestCli));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn worker_ipc_handles_stdout_noise_widen_fail_and_timeout() {
        let dir = temp_dir("worker_ipc");
        if which_program("node", &dir).is_none() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let fake_driver = dir.join("fake_driver.mjs");
        std::fs::write(
            &fake_driver,
            r#"
import readline from 'node:readline';
const S = process.env.MUTATOR_VITEST_SENTINEL;
const raw = process.stdout.write.bind(process.stdout);
const send = (o) => raw('\n' + S + JSON.stringify(o) + '\n');
console.log('noisy experimental warning on stdout');
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
let mode = 'narrow';
rl.on('line', (line) => {
  const msg = JSON.parse(line);
  if (msg.op === 'init') {
    send({ v: 1, id: msg.id, ok: false, kind: 'no_specs', error: 'none' });
  } else if (msg.op === 'widen') {
    mode = 'wide';
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: 1 });
  } else if (msg.op === 'run') {
    process.stdout.write('test console noise\n');
    if (msg.mutatedFileRel === 'hang.ts') {
      return; // triggers Rust timeout and tree termination
    }
    const passed = msg.mutatedFileRel === null || mode === 'narrow';
    send({
      v: 1, id: msg.id, ok: true, kind: 'result',
      passed, dirty: false, failedTests: passed ? 0 : 1,
      seconds: 0.01, outputTail: passed ? '' : 'assertion failed',
    });
  } else if (msg.op === 'close') {
    send({ v: 1, id: msg.id, ok: true, kind: 'closed' });
    process.exit(0);
  }
});
"#,
        )
        .unwrap();

        let cfg = VitestConfig {
            test_filters: vec!["missing.spec.ts".into()],
            filter_source: FilterSource::ImportGraph,
            related_source: None,
            launcher: VitestLauncher::VitePlus,
            config_file: None,
            projects: Vec::new(),
            test_name_pattern: None,
            environment: None,
            pool: None,
            isolate: None,
            globals: None,
            dir: None,
            vitest_root: None,
            pass_with_no_tests: false,
            test_timeout_ms: None,
        };
        let mut worker = match VitestWorker::spawn(&fake_driver, &dir, &dir, &cfg, 5.0, false).unwrap() {
            SpawnOutcome::NoSpecs(w) => w,
            SpawnOutcome::Ready(_) => panic!("expected NoSpecs"),
        };
        worker.widen_to_unfiltered(5.0).unwrap();

        match worker.run_baseline(Some(5.0)).unwrap() {
            VitestRunOutcome::Completed { passed, .. } => assert!(passed),
            other => panic!("expected baseline pass, got {other:?}"),
        }
        match worker
            .run_mutant("src/app.ts", &dir.join("src/app.ts"), 5.0)
            .unwrap()
        {
            VitestRunOutcome::Completed {
                passed,
                failed_tests,
                ..
            } => {
                assert!(!passed);
                assert_eq!(failed_tests, 1);
            }
            other => panic!("expected mutant failure, got {other:?}"),
        }
        match worker
            .run_mutant("hang.ts", &dir.join("hang.ts"), 0.25)
            .unwrap()
        {
            VitestRunOutcome::TimedOut { seconds } => {
                assert!(seconds < 3.0, "timeout took {seconds:.2}s");
            }
            other => panic!("expected TimedOut, got {other:?}"),
        }
        worker.close();

        // Cover widen_to_unfiltered InitFailed error path.
        let fail_widen_driver = dir.join("fail_widen.mjs");
        std::fs::write(
            &fail_widen_driver,
            r#"import readline from 'node:readline';
const S = process.env.MUTATOR_VITEST_SENTINEL;
const send = (o) => process.stdout.write('\n' + S + JSON.stringify(o) + '\n');
readline.createInterface({ input: process.stdin, crlfDelay: Infinity }).on('line', (line) => {
  const msg = JSON.parse(line);
  if (msg.op === 'init') send({ v: 1, id: msg.id, ok: false, kind: 'no_specs', error: 'none' });
  else if (msg.op === 'widen') send({ v: 1, id: msg.id, ok: false, kind: 'no_specs', error: 'still none' });
  else process.exit(0);
});
"#,
        )
        .unwrap();
        let mut failing_worker = match VitestWorker::spawn(&fail_widen_driver, &dir, &dir, &cfg, 5.0, false).unwrap() {
            SpawnOutcome::NoSpecs(w) => w,
            SpawnOutcome::Ready(_) => panic!("expected NoSpecs"),
        };
        assert!(matches!(
            failing_worker.widen_to_unfiltered(5.0),
            Err(VitestDriverError::InitFailed { .. })
        ));
        failing_worker.close();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_tokenizer_and_flag_parser_handle_advanced_options_and_error_display() {
        let node_tokens = tokenize_simple_shell("node node_modules/vitest/vitest.mjs run src/a.spec.ts").unwrap();
        let (node_launcher, node_rest) = match_launcher(&node_tokens).unwrap();
        assert_eq!(node_launcher, VitestLauncher::VitestCli);
        assert_eq!(node_rest, &["src/a.spec.ts"]);
        assert!(match_launcher(&["node".into()]).is_none());
        let tokens = tokenize_simple_shell(
            r#"pnpm exec vitest run --project web -t "my test" --environment jsdom --pool forks --isolate --no-globals --dir apps/web -r . --testTimeout=1200 --passWithNoTests --reporter=dot --maxWorkers 2 --bail 1 "a\\b" 'c d' src\a.spec.ts"#,
        )
        .unwrap();
        let (launcher, rest) = match_launcher(&tokens).unwrap();
        assert_eq!(launcher, VitestLauncher::VitestCli);
        let cfg = parse_vitest_args(rest, launcher).unwrap();
        assert_eq!(cfg.projects, vec!["web"]);
        assert_eq!(cfg.test_name_pattern.as_deref(), Some("my test"));
        assert_eq!(cfg.environment.as_deref(), Some("jsdom"));
        assert_eq!(cfg.pool.as_deref(), Some("forks"));
        assert_eq!(cfg.isolate, Some(true));
        assert_eq!(cfg.globals, Some(false));
        assert_eq!(cfg.dir.as_deref(), Some("apps/web"));
        assert_eq!(cfg.vitest_root.as_deref(), Some("."));
        assert_eq!(cfg.test_timeout_ms, Some(1200));
        assert!(cfg.pass_with_no_tests);
        assert_eq!(cfg.test_filters, vec!["a/b", "c d", "src/a.spec.ts"]);

        let cmd = build_subprocess_command(launcher, &cfg, Path::new("."), true);
        let Command::Argv(argv) = cmd else { panic!("expected argv") };
        assert!(argv.contains(&"--isolate".into()));
        assert!(argv.contains(&"--no-globals".into()));
        assert!(argv.contains(&"--testTimeout=1200".into()));
        assert!(argv.contains(&"--passWithNoTests".into()));

        assert!(tokenize_simple_shell("").is_none());
        assert!(tokenize_simple_shell("vitest 'unclosed").is_none());
        assert!(tokenize_simple_shell("vitest \"$(whoami)\"").is_none());
        assert!(tokenize_simple_shell("cross-env FOO=1 vitest").is_none());
        assert!(tokenize_simple_shell("vitest %APPDATA%").is_none());
        assert!(parse_vitest_args(&["--unknown-flag".into()], VitestLauncher::VitePlus).is_none());
        assert!(parse_vitest_args(&["--bail=0".into()], VitestLauncher::VitePlus).is_none());
        assert!(parse_vitest_args(&["--testTimeout=0".into()], VitestLauncher::VitePlus).is_none());
        assert!(parse_vitest_args(&["a.spec.ts:42".into()], VitestLauncher::VitePlus).is_none());

        assert!(VitestDriverError::SpawnFailed("missing".into()).to_string().contains("missing"));
        assert!(VitestDriverError::BootTimeout { seconds: 5.0 }.to_string().contains("5.0s"));
        assert!(VitestDriverError::InitFailed { reason: "bad".into(), output_tail: "l1\nl2".into() }.to_string().contains("l2"));
        assert!(VitestDriverError::ProtocolError { detail: "oops".into(), output_tail: String::new() }.to_string().contains("oops"));
        assert!(VitestDriverError::ProcessExitedEarly { code: Some(9), output_tail: String::new() }.to_string().contains("Some(9)"));
    }

    #[test]
    fn vitest_edge_branches_planning_and_worker_protocol_work() {
        let outer = temp_dir("edges_outer");
        std::fs::create_dir_all(outer.join("node_modules/vitest")).unwrap();
        std::fs::write(outer.join("node_modules/vitest/package.json"), "{}").unwrap();
        let root = outer.join("repo");
        let sub_pkg = root.join("apps/web");
        std::fs::create_dir_all(sub_pkg.join("src")).unwrap();
        let app_ts = sub_pkg.join("src/a.ts");
        std::fs::write(&app_ts, "export const x = 1;").unwrap();

        // Bound check: node_modules/vitest outside `root` must not be matched.
        assert!(!has_vitest_package(&sub_pkg, &root));
        assert!(!has_vitest_package(&root, &root));

        // Detect vite-plus inside root from nested package dir.
        std::fs::create_dir_all(root.join("node_modules/vite-plus")).unwrap();
        std::fs::write(root.join("node_modules/vite-plus/package.json"), "{}").unwrap();
        assert!(has_vitest_package(&sub_pkg, &root));

        // Nested vitest pkg with no root node_modules exercises override fallback lookup.
        let nested_root = outer.join("nested_repo");
        let nested_pkg = nested_root.join("apps/web");
        std::fs::create_dir_all(nested_pkg.join("node_modules/vitest")).unwrap();
        std::fs::write(nested_pkg.join("node_modules/vitest/package.json"), "{}").unwrap();
        std::fs::create_dir_all(nested_pkg.join("src")).unwrap();
        let nested_ts = nested_pkg.join("src/a.ts");
        std::fs::write(&nested_ts, "export const x = 1;").unwrap();
        std::fs::write(nested_pkg.join("package.json"), r#"{"scripts":{"test":"vitest"}}"#).unwrap();
        let empty_importers = HashSet::new();
        assert!(matches!(
            plan(
                &TestPlanRequest {
                    root: &nested_root,
                    source: &nested_ts,
                    language: "typescript",
                    override_cmd: Some("vitest run"),
                    importers: &empty_importers,
                    persistent_mode: PersistentRunnerMode::Auto,
                    allows_persistent: true,
                },
                &JsTestDiscover,
            ),
            Some(TestPlan::VitestPersistent { .. })
        ));

        // Empty override_cmd falls through to plan_default; non-JS/TS returns None; no-pkg override stays Subprocess.
        let bare_root = outer.join("bare_repo");
        std::fs::create_dir_all(bare_root.join("src")).unwrap();
        let bare_ts = bare_root.join("src/a.ts");
        std::fs::write(&bare_ts, "export const x = 1;").unwrap();
        std::fs::write(bare_root.join("package.json"), r#"{"scripts":{"test":"vitest"}}"#).unwrap();
        assert!(matches!(
            plan(
                &TestPlanRequest {
                    root: &bare_root,
                    source: &bare_ts,
                    language: "typescript",
                    override_cmd: Some("vitest run"),
                    importers: &empty_importers,
                    persistent_mode: PersistentRunnerMode::Auto,
                    allows_persistent: true,
                },
                &JsTestDiscover,
            ),
            Some(TestPlan::Subprocess { .. })
        ));
        assert!(matches!(
            plan(
                &TestPlanRequest {
                    root: &bare_root,
                    source: &bare_ts,
                    language: "typescript",
                    override_cmd: Some(""),
                    importers: &empty_importers,
                    persistent_mode: PersistentRunnerMode::Auto,
                    allows_persistent: true,
                },
                &JsTestDiscover,
            ),
            Some(TestPlan::Subprocess { .. })
        ));
        assert!(plan(
            &TestPlanRequest {
                root: &bare_root,
                source: &bare_ts,
                language: "python",
                override_cmd: None,
                importers: &empty_importers,
                persistent_mode: PersistentRunnerMode::Auto,
                allows_persistent: true,
            },
            &JsTestDiscover,
        )
        .is_none());

        // plan_default config fields, filtered vs unfiltered fallback, and persistent eligibility gates.
        let mut importers = HashSet::new();
        importers.insert("apps/web/src/a.spec.ts".to_string());
        std::fs::write(nested_pkg.join("src/a.spec.ts"), "").unwrap();
        let env_ready = EnvCapabilities {
            has_node: true,
            has_vitest_pkg: true,
            has_vp: false,
        };
        let req_auto = TestPlanRequest {
            root: &nested_root,
            source: &nested_ts,
            language: "typescript",
            override_cmd: None,
            importers: &importers,
            persistent_mode: PersistentRunnerMode::Auto,
            allows_persistent: true,
        };
        match plan_default(&req_auto, &nested_root, &nested_pkg, &JsTestDiscover, &env_ready).unwrap() {
            TestPlan::VitestPersistent { config, fallback, unfiltered_fallback, .. } => {
                assert!(!config.pass_with_no_tests);
                let Command::Argv(fb) = fallback else { panic!("expected argv fallback") };
                let Command::Argv(uf) = unfiltered_fallback else { panic!("expected argv unfiltered") };
                assert!(fb.iter().any(|a| a.contains("a.spec.ts")));
                assert!(!uf.iter().any(|a| a.contains("a.spec.ts")));
            }
            other => panic!("expected VitestPersistent, got {other:?}"),
        }
        assert!(matches!(
            plan_default(
                &TestPlanRequest { persistent_mode: PersistentRunnerMode::Disabled, ..req_auto },
                &nested_root,
                &nested_pkg,
                &JsTestDiscover,
                &env_ready,
            ),
            Some(TestPlan::Subprocess { .. })
        ));
        assert!(matches!(
            plan_default(
                &TestPlanRequest { allows_persistent: false, ..req_auto },
                &nested_root,
                &nested_pkg,
                &JsTestDiscover,
                &env_ready,
            ),
            Some(TestPlan::Subprocess { .. })
        ));
        assert!(matches!(
            plan_default(
                &req_auto,
                &nested_root,
                &nested_pkg,
                &JsTestDiscover,
                &EnvCapabilities { has_node: false, ..env_ready },
            ),
            Some(TestPlan::Subprocess { .. })
        ));

        // Signal selection and word boundary edge cases.
        assert!(ProjectVitestSignals { has_dep: true, has_vp_dep: false, has_vitest_cfg: false, has_vite_test_cfg: false }.has_any_vitest_marker());
        assert!(ProjectVitestSignals { has_dep: false, has_vp_dep: false, has_vitest_cfg: true, has_vite_test_cfg: false }.has_any_vitest_marker());
        assert!(ProjectVitestSignals { has_dep: false, has_vp_dep: false, has_vitest_cfg: false, has_vite_test_cfg: true }.has_any_vitest_marker());
        assert!(!ProjectVitestSignals { has_dep: false, has_vp_dep: false, has_vitest_cfg: false, has_vite_test_cfg: false }.has_any_vitest_marker());

        assert_eq!(
            select_launcher_from_signals(
                &ProjectVitestSignals { has_dep: false, has_vp_dep: false, has_vitest_cfg: true, has_vite_test_cfg: false },
                "",
                true,
            ),
            Some(VitestLauncher::VitestCli)
        );
        assert_eq!(
            select_launcher_from_signals(
                &ProjectVitestSignals { has_dep: true, has_vp_dep: false, has_vitest_cfg: false, has_vite_test_cfg: false },
                "",
                false,
            ),
            None
        );
        assert_eq!(
            select_launcher_from_signals(
                &ProjectVitestSignals { has_dep: false, has_vp_dep: false, has_vitest_cfg: false, has_vite_test_cfg: true },
                "",
                false,
            ),
            None
        );
        assert!(!is_word_boundary(b"a_b", Some(1)));
        assert!(!is_word_boundary(b"a_b", Some(0)));
        assert!(is_word_boundary(b"a b", Some(1)));
        assert!(is_word_boundary(b"a", None));
        assert!(!contains_word("xvitest", "vitest"));
        assert!(!contains_word("vitest_plugin", "vitest"));

        // Shell tokenization, launcher matching, line-filter detection, bail/toggle/rejected flags.
        assert!(!is_shell_expansion('a', Some('(')));
        assert!(!is_shell_expansion('$', Some('a')));
        assert!(is_shell_expansion('$', Some('(')));
        assert_eq!(
            tokenize_simple_shell("vitest run   ").unwrap(),
            vec!["vitest".to_string(), "run".to_string()]
        );
        assert!(tokenize_simple_shell("C:/dir=1/vitest run").is_some());
        assert_eq!(skip_runner_prefix(&[]), 0);
        assert!(matches!(
            match_launcher(&["node".into(), "vitest.mjs".into(), "run".into()]),
            Some((VitestLauncher::VitestCli, rest)) if rest.is_empty()
        ));
        assert!(match_launcher(&["node".into(), "test".into()]).is_none());

        assert!(!has_line_filter_suffix("C:12"));
        assert!(!has_line_filter_suffix("a.spec.ts:"));
        assert!(!has_line_filter_suffix("a.spec.ts:foo"));
        assert!(has_line_filter_suffix(r"C:\src\a.spec.ts:12"));

        let bail_one = parse_vitest_args(&["--bail=1".into()], VitestLauncher::VitestCli).unwrap();
        assert!(bail_one.test_filters.is_empty());
        let bail_two = parse_vitest_args(&["--bail".into(), "2".into()], VitestLauncher::VitestCli).unwrap();
        assert!(bail_two.test_filters.is_empty());
        assert!(parse_vitest_args(&["--bail".into(), "0".into()], VitestLauncher::VitestCli).is_none());

        let toggled = parse_vitest_args(&["--no-isolate".into(), "--globals".into()], VitestLauncher::VitestCli).unwrap();
        assert_eq!(toggled.isolate, Some(false));
        assert_eq!(toggled.globals, Some(true));
        assert!(parse_vitest_args(&["--watch".into()], VitestLauncher::VitestCli).is_none());
        assert!(parse_vitest_args(&["--coverage.enabled=true".into()], VitestLauncher::VitestCli).is_none());

        // TailBuffer exact boundary & single-byte stderr drain EOF check.
        let tail = TailBuffer::default();
        tail.push_line(&"a".repeat(DIAGNOSTIC_TAIL_LIMIT - 1));
        tail.push_line("b");
        assert_eq!(tail.inner.lock().unwrap().len(), DIAGNOSTIC_TAIL_LIMIT);

        let stderr_tail = TailBuffer::default();
        spawn_stderr_drain(std::io::Cursor::new(b"\nz".to_vec()), stderr_tail.clone(), true)
            .join()
            .unwrap();
        assert_eq!(stderr_tail.snapshot_tail(64), "z");

        // VitestWorker protocol checks: v=1, alloc_id increments, spurious id=0 ignored, close sent once, errors caught.
        let proto_dir = outer.join("proto");
        std::fs::create_dir_all(&proto_dir).unwrap();
        let close_log = proto_dir.join("close_log.txt");
        let mode_file = proto_dir.join("mode.txt");
        let proto_driver = proto_dir.join("proto_driver.mjs");
        std::fs::write(
            &proto_driver,
            format!(
                r#"import fs from 'node:fs';
import readline from 'node:readline';
const S = process.env.MUTATOR_VITEST_SENTINEL;
const send = (o) => process.stdout.write(S + JSON.stringify(o) + '\n');
const mode = fs.readFileSync({mode_path:?}, 'utf8').trim();
readline.createInterface({{ input: process.stdin, crlfDelay: Infinity }}).on('line', (line) => {{
  const m = JSON.parse(line);
  if (m.v !== 1) {{
    send({{ v: 1, id: m.id, ok: false, kind: 'error', error: 'bad version' }});
    return;
  }}
  if (m.op === 'init') {{
    if (mode === 'ok_false_ready') {{
      process.stdout.write('diag stdout line\n\n');
      send({{ v: 1, id: m.id, ok: false, kind: 'ready', error: 'not ready' }});
    }} else if (mode === 'ok_true_bogus') {{
      send({{ v: 1, id: m.id, ok: true, kind: 'bogus', error: 'bogus kind' }});
    }} else if (mode === 'widen_no_specs') {{
      send({{ v: 1, id: m.id, ok: true, kind: 'no_specs' }});
    }} else {{
      send({{ v: 1, id: m.id, ok: true, kind: 'ready' }});
    }}
  }} else if (m.op === 'widen') {{
    send({{ v: 1, id: m.id, ok: true, kind: 'no_specs', error: 'still no specs' }});
  }} else if (m.op === 'run') {{
    if (m.mutatedFileRel === 'err_result.ts') {{
      send({{ v: 1, id: m.id, ok: false, kind: 'result', error: 'runner oops' }});
    }} else {{
      send({{ v: 1, id: 0, ok: true, kind: 'ignored' }});
      send({{ v: 1, id: m.id, ok: true, kind: 'result', passed: true, seconds: 0.01, failedTests: 0, dirty: false }});
    }}
  }} else if (m.op === 'close') {{
    fs.appendFileSync({close_log:?}, `close v=${{m.v}}\n`);
    process.exit(0);
  }}
}});
"#,
                mode_path = mode_file.to_string_lossy().replace('\\', "/"),
                close_log = close_log.to_string_lossy().replace('\\', "/"),
            ),
        )
        .unwrap();

        let proto_cfg = VitestConfig {
            test_filters: Vec::new(),
            filter_source: FilterSource::Unfiltered,
            related_source: None,
            launcher: VitestLauncher::VitePlus,
            config_file: None,
            projects: Vec::new(),
            test_name_pattern: None,
            environment: None,
            pool: None,
            isolate: None,
            globals: None,
            dir: None,
            vitest_root: None,
            pass_with_no_tests: false,
            test_timeout_ms: None,
        };

        std::fs::write(&mode_file, "ok_false_ready").unwrap();
        match VitestWorker::spawn(&proto_driver, &proto_dir, &proto_dir, &proto_cfg, 5.0, false) {
            Err(VitestDriverError::InitFailed { output_tail, .. }) => {
                assert!(output_tail.contains("diag stdout line"));
            }
            Ok(_) => panic!("expected InitFailed for ok=false, kind=ready"),
            Err(e) => panic!("unexpected err: {e:?}"),
        }

        std::fs::write(&mode_file, "ok_true_bogus").unwrap();
        assert!(matches!(
            VitestWorker::spawn(&proto_driver, &proto_dir, &proto_dir, &proto_cfg, 5.0, false),
            Err(VitestDriverError::InitFailed { .. })
        ));

        std::fs::write(&mode_file, "widen_no_specs").unwrap();
        let mut widen_w = match VitestWorker::spawn(&proto_driver, &proto_dir, &proto_dir, &proto_cfg, 5.0, false).unwrap() {
            SpawnOutcome::NoSpecs(w) => w,
            SpawnOutcome::Ready(_) => panic!("expected NoSpecs"),
        };
        assert!(matches!(
            widen_w.widen_to_unfiltered(5.0),
            Err(VitestDriverError::InitFailed { reason, .. }) if reason.contains("still no specs")
        ));
        widen_w.close();

        let _ = std::fs::remove_file(&close_log);
        std::fs::write(&mode_file, "ready").unwrap();
        let mut worker = match VitestWorker::spawn(&proto_driver, &proto_dir, &proto_dir, &proto_cfg, 5.0, false).unwrap() {
            SpawnOutcome::Ready(w) => w,
            SpawnOutcome::NoSpecs(_) => panic!("expected Ready"),
        };
        // init used id 1 -> next alloc_id calls return 2 then 3.
        assert_eq!(worker.alloc_id(), 2);
        assert_eq!(worker.alloc_id(), 3);
        assert!(matches!(
            worker.run_baseline(Some(5.0)).unwrap(),
            VitestRunOutcome::Completed { passed: true, .. }
        ));
        assert!(matches!(
            worker.run_mutant("err_result.ts", &proto_dir.join("err_result.ts"), 5.0),
            Err(VitestDriverError::ProtocolError { .. })
        ));
        worker.shutdown_gracefully();
        assert!(!worker.alive);
        assert!(matches!(
            worker.run_baseline(Some(1.0)),
            Err(VitestDriverError::ProcessExitedEarly { .. })
        ));
        worker.close();
        assert_eq!(std::fs::read_to_string(&close_log).unwrap(), "close v=1\n");

        let mut kill_worker = match VitestWorker::spawn(&proto_driver, &proto_dir, &proto_dir, &proto_cfg, 5.0, false).unwrap() {
            SpawnOutcome::Ready(w) => w,
            SpawnOutcome::NoSpecs(_) => panic!("expected Ready"),
        };
        kill_worker.kill_and_reap();
        assert!(!kill_worker.alive);

        let _ = std::fs::remove_dir_all(&outer);
    }

    #[test]
    fn resolve_node_binary_bypasses_vite_plus_shim_fast_and_on_host() {
        // 1. Synthetic vite-plus shim layout (zero-spawn fast path)
        let tmp = temp_dir("vp_shim_fast");
        let vp_data = tmp.join("vp");
        let bin_dir = vp_data.join("bin");
        let cache_dir = vp_data.join("cache");
        let work = tmp.join("repo").join("target").join("mutation-workers").join("run-active").join("worker-0");
        let real_node = if cfg!(windows) {
            vp_data.join("js_runtime").join("node").join("26.15.0").join("node.exe")
        } else {
            vp_data.join("js_runtime").join("node").join("26.15.0").join("bin").join("node")
        };
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(real_node.parent().unwrap()).unwrap();
        let shim_exe = if cfg!(windows) {
            bin_dir.join("node.exe")
        } else {
            bin_dir.join("node")
        };
        std::fs::write(&shim_exe, b"shim").unwrap();
        std::fs::write(&real_node, b"real").unwrap();
        std::fs::write(
            shim_exe.with_extension("shim"),
            format!("vite-plus-shim-v1\nlayout=single-root\ndata={}\n", vp_data.display()),
        )
        .unwrap();
        let repo_root = resolve_path(&tmp.join("repo"));
        std::fs::write(
            cache_dir.join("resolve_cache.json"),
            serde_json::json!({
                "version": 2,
                "entries": {
                    repo_root.to_string_lossy().to_string(): { "version": "26.15.0" }
                }
            })
            .to_string(),
        )
        .unwrap();

        let resolved = resolve_vite_plus_shim_fast(&shim_exe, &work)
            .expect("should resolve vite-plus shim via ancestor repo entry");
        assert_eq!(resolved, real_node);

        // 2. Host resolution: bypassed binary must exist and differ from vite-plus/bin shim when vp is active.
        if let Some(host_real) = resolve_node_binary(&tmp) {
            assert!(host_real.is_file());
            let low = host_real.to_string_lossy().to_ascii_lowercase();
            assert!(
                !low.contains("vite-plus\\bin\\node.exe") && !low.contains("vite-plus/bin/node"),
                "expected resolved real node binary, still got shim: {}",
                host_real.display()
            );
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
