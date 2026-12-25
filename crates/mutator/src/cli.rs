//! Command line for the multi-language mutation tool.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{BufWriter, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rayon::prelude::*;
use regex::Regex;
use ub_runtime::{ChangedLines, FileStamp, ManifestStampCache};

use crate::cache::{CachedSites, SiteCache, file_stamp, repo_cache_path};
use crate::engine::{
    BaselineCache, EngineProvider, MutateOptions, ScanOptions, coverage_map,
    mutate_file_cached_with_context, restore_backups, scan_file_cached_with_history,
    scan_file_resolved_with_history, select_sites,
};
use crate::killer_cache::{KillContext, KillerCache, RunnerKey, runner_fingerprint};
use crate::metrics::{HistoryIndex, source_key_resolved};
use crate::model::{FormResult, History, MutateSite, RunResult, ScanFileData, Site, SkippedFile};
use crate::path_util::{resolve_path, to_posix};
use crate::probe::BatchProbeTarget;
use crate::report::{
    MutateReport, format_mutate_json, format_results, format_scan, format_scan_json,
    format_site_log,
};
use crate::runner::{CommandRunner, PersistentRunnerMode, SchemataMode};
use crate::sources::{DiscoverProvider, is_mutable_source, is_skipped_test, iter_source_files};
use crate::workers::WorkerContext;

pub fn comma_and(names: &[&str]) -> String {
    let mut ordered: Vec<&str> = names.to_vec();
    ordered.sort_unstable();
    ordered.dedup();
    if ordered.len() == 1 {
        return ordered[0].to_string();
    }
    let last = ordered[ordered.len() - 1];
    format!("{}, and {last}", ordered[..ordered.len() - 1].join(", "))
}

/// Build the exact `--help` text matching `mutator.cli.HELP`.
pub fn help_text(skip_dirs: &[&str], test_dirs: &[&str]) -> String {
    let skip = comma_and(skip_dirs);
    let test = comma_and(test_dirs);
    format!(
        "\
Usage: mutator [options] [path-or-filter ...]

Discover mutation sites in Clojure, Java, Go, TypeScript, Vue, Rust, Python, and Swift,
run the project's tests against each one, and write `.metrics/mutate` for
uml-viewer. Namespaces and function names are the ones crapper writes into
`.metrics/crap.edn`.

A form id is `defn/<name>` or, for a private operation, `defn-/<name>`.
uml-viewer joins that name to the operation and joins `:namespace` to the
class.

Options:
  -h, --help                    Print this help and exit.
  --root <path>                 Project root. Metrics are written here.
                                Default: the current directory.
  -s, --source-root <path>      Walk this tree instead of the project root.
                                May be repeated.
  --changed                     Mutate added and modified source files from
                                git status.
  --changed-lines               Mutate or scan only lines touched by git diff
                                (plus all lines in untracked new files).
  --base <ref>                  Git base ref for --changed or --changed-lines
                                (compares <ref> against working tree).
  --scan                        List mutation sites. Do not run tests or
                                write metrics.
  --mutate-all                  Run every covered site, including ones the
                                last snapshot already killed.
  --since-last-run              Run survivors and sites in new or rewritten
                                functions. This is the default when a snapshot
                                exists.
  --lines <n,n,...>             Run only mutations on these source lines.
  --no-coverage                 Treat every site as covered.
  --use-existing-coverage       Read coverage already on disk. Same as
                                --reuse-coverage.
  --reuse-coverage              Read coverage already on disk.
  --coverage-command <cmd>      Run this command instead of the per-language
                                coverage tools, then read the reports it wrote.
  --test-command <cmd>          Run this command for the baseline and every
                                mutant. The working directory is the project
                                root.
  --xcode-scheme <name>         Scheme for an Xcode or iOS test run. Default:
                                the first shared scheme, or the project name.
  --xcode-destination <dest>    xcodebuild -destination value. iOS needs this,
                                and a Mac with Xcode. Example:
                                platform=iOS Simulator,name=iPhone 16.
  --timeout-factor <number>     Mutant timeout, as a multiple of the baseline
                                duration. Default: 10. The timeout is at least
                                2 seconds.
  --timeout <seconds>           Hard upper bound on per-mutant timeout in
                                seconds.
  --no-persistent-runner        Disable persistent Vitest worker reuse and run
                                one subprocess per mutant.
  --no-schemata                 Disable zero-overlay in-memory Vitest mutant
                                schemata and use disk-overlay workers.
  --isolate                     Force Vitest module isolation (isolate: true)
                                instead of default isolate: false reuse.
  --full-graph                  Escalate surviving JS/TS/Vue mutants across the
                                full unbounded transitive import graph (default
                                caps auto-discovery at depth <= 2).
  --mutation-warning <number>   Warn when a file selects more covered sites
                                than this. Default: 50.
  --max-workers <number>        Run at most this many mutants of one file at
                                once. Default: one per core. The run uses the
                                smaller of this limit, the cores, and the
                                number of selected sites.
  --verbose                     Print each test command and each mutant.
  --json                        Emit machine-readable JSON output.
  --no-metrics                  Skip writing .metrics/mutate snapshots.
  --no-cache                    Bypass and do not update the site cache.

Arguments:
  path              File or directory to mutate. Test paths are skipped.
  filter            When the argument is not a path, only source files whose
                    path contains this text are mutated.

With no paths, source files under the project root are mutated. Directories
named {skip} are skipped at any depth. A test directory
({test}) is skipped when it is the first component of the
path, and so is src/test and src/tests. A deeper directory with one of those
names, such as src/pkg/test, is mutated. Files whose names mark them as tests
are also skipped. Swift also skips a directory whose name ends with Tests
(Tests, AppTests) at any depth, and a file named *Tests.swift.

The default, once a snapshot exists, reruns survivors and sites in functions
whose text changed. Killed mutants in unchanged functions are kept.

Selected mutants of one file run at the same time, one worker per core unless
--max-workers says otherwise. A worker is a symlink overlay under
target/mutation-workers with its own copy of the mutated file. The project
tree is left unchanged. A copy left under target/mutator-backup/ by an
interrupted older run is restored before a non-scan run.

Exit codes:
  0  every executed mutant was killed, or there was nothing to run
  1  usage error
  2  baseline tests failed (or --timeout is unsafe vs measured baseline)
  3  at least one mutant survived or timed out

Coverage, when it is produced, uses the same commands as crapper:
  Clojure      clj -M:cov --lcov
  Java         Maven JaCoCo
  Go           go test ./... -coverprofile=...
  TypeScript   npm run coverage, Vitest, or c8
  Vue          npm run coverage, Vitest, or c8
  Rust         cargo llvm-cov or cargo tarpaulin
  Python       coverage.py LCOV
  Swift        swift test --enable-code-coverage, then llvm-cov JSON;
               or xcodebuild test and xcrun xccov view --report --json

SwiftPM tests are `swift test`. Xcode and iOS tests are `xcodebuild test`.
iOS runs only on a Mac with Xcode.

A site on a line the report does not mark as hit is uncovered and is not run.
"
    )
}

/// Default fallback SKIP_DIRS matching `mutator.cli._skip_directory_text`.
pub const FALLBACK_SKIP_DIRS: &[&str] = &[
    ".clj-kondo",
    ".git",
    ".hg",
    ".idea",
    ".metrics",
    ".svn",
    ".venv",
    "__pycache__",
    "build",
    "coverage",
    "dist",
    "node_modules",
    "out",
    "target",
    "testdata",
    "venv",
    "vendor",
];

/// Default fallback TEST_DIRS matching `mutator.cli._test_directory_text`.
pub const FALLBACK_TEST_DIRS: &[&str] = &["test", "tests", "spec", "specs", "__tests__"];

#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub action: String,
    pub message: String,
    pub exit_code: i32,
    pub project_root: PathBuf,
    pub source_roots: Vec<String>,
    pub positionals: Vec<String>,
    pub scan: bool,
    pub mutate_all: bool,
    pub since_last_run: bool,
    pub lines: Option<HashSet<usize>>,
    pub no_coverage: bool,
    pub use_existing_coverage: bool,
    pub coverage_command: Option<String>,
    pub test_command: Option<String>,
    pub xcode_scheme: Option<String>,
    pub xcode_destination: Option<String>,
    pub timeout_factor: f64,
    pub timeout: Option<f64>,
    pub no_persistent_runner: bool,
    pub no_schemata: bool,
    pub isolate: bool,
    pub full_graph: bool,
    pub mutation_warning: i64,
    pub max_workers: Option<usize>,
    pub changed: bool,
    pub changed_lines: bool,
    pub base: Option<String>,
    pub verbose: bool,
    pub json: bool,
    pub no_metrics: bool,
    pub no_cache: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            action: "mutate".to_string(),
            message: String::new(),
            exit_code: 0,
            project_root: PathBuf::from("."),
            source_roots: Vec::new(),
            positionals: Vec::new(),
            scan: false,
            mutate_all: false,
            since_last_run: false,
            lines: None,
            no_coverage: false,
            use_existing_coverage: false,
            coverage_command: None,
            test_command: None,
            xcode_scheme: None,
            xcode_destination: None,
            timeout_factor: 10.0,
            timeout: None,
            no_persistent_runner: false,
            no_schemata: false,
            isolate: false,
            full_graph: false,
            mutation_warning: 50,
            max_workers: None,
            changed: false,
            changed_lines: false,
            base: None,
            verbose: false,
            json: false,
            no_metrics: false,
            no_cache: false,
        }
    }
}

fn take<'a>(args: &'a [String], index: usize, option: &str) -> Result<&'a str, String> {
    if index + 1 >= args.len() || args[index + 1].is_empty() || args[index + 1].starts_with('-') {
        return Err(format!("{option} requires a value"));
    }
    Ok(args[index + 1].as_str())
}

fn is_python_printable(ch: char) -> bool {
    if ch == ' ' {
        return true;
    }
    if ch.is_ascii() {
        return matches!(ch, ' '..='~');
    }
    static NON_CONTROL_SEP: OnceLock<Regex> = OnceLock::new();
    let re = NON_CONTROL_SEP.get_or_init(|| Regex::new(r"^[^\p{C}\p{Z}]$").expect("valid regex"));
    let mut buf = [0u8; 4];
    re.is_match(ch.encode_utf8(&mut buf))
}

const PYTHON_SIMPLE_ESCAPES: &[(char, &str)] =
    &[('\\', "\\\\"), ('\t', "\\t"), ('\n', "\\n"), ('\r', "\\r")];

fn push_unicode_escape(out: &mut String, ch: char) {
    let cp = u32::from(ch);
    if cp < 0x100 {
        let _ = write!(out, "\\x{cp:02x}");
    } else if cp < 0x10000 {
        let _ = write!(out, "\\u{cp:04x}");
    } else {
        let _ = write!(out, "\\U{cp:08x}");
    }
}

fn push_python_char(out: &mut String, ch: char, quote: char) {
    if let Some((_, esc)) = PYTHON_SIMPLE_ESCAPES.iter().find(|&&(c, _)| c == ch) {
        out.push_str(esc);
        return;
    }
    if ch == quote {
        out.push('\\');
        out.push(ch);
        return;
    }
    if is_python_printable(ch) {
        out.push(ch);
    } else {
        push_unicode_escape(out, ch);
    }
}

fn python_repr_str(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for ch in value.chars() {
        push_python_char(&mut out, ch, quote);
    }
    out.push(quote);
    out
}

enum PythonInt {
    Valid(i128),
    PositiveOverflow,
    NegativeOverflow,
}

fn valid_python_digits(digits: &str) -> bool {
    !digits.is_empty()
        && !digits.starts_with('_')
        && !digits.ends_with('_')
        && !digits.contains("__")
        && digits.chars().all(|c| c.is_ascii_digit() || c == '_')
}

fn parse_python_int(raw: &str) -> Result<PythonInt, ()> {
    let trimmed = raw.trim();
    let (negative, rest) = if let Some(s) = trimmed.strip_prefix('-') {
        (true, s)
    } else if let Some(s) = trimmed.strip_prefix('+') {
        (false, s)
    } else {
        (false, trimmed)
    };
    if !valid_python_digits(rest) {
        return Err(());
    }
    let clean: String = rest.chars().filter(|&c| c != '_').collect();
    if clean.chars().all(|c| c == '0') {
        return Ok(PythonInt::Valid(0));
    }
    let signed = if negative { format!("-{clean}") } else { clean };
    match signed.parse::<i128>() {
        Ok(n) => Ok(PythonInt::Valid(n)),
        Err(_) if negative => Ok(PythonInt::NegativeOverflow),
        Err(_) => Ok(PythonInt::PositiveOverflow),
    }
}

fn parse_workers(value: &str) -> Result<usize, String> {
    match parse_python_int(value) {
        Ok(PythonInt::Valid(count)) if count >= 1 => {
            Ok(usize::try_from(count).unwrap_or(usize::MAX))
        }
        Ok(PythonInt::PositiveOverflow) => Ok(usize::MAX),
        _ => Err("--max-workers requires a positive integer".to_string()),
    }
}

fn parse_lines(value: &str) -> Result<HashSet<usize>, String> {
    let mut found = HashSet::new();
    for piece in value.split(',') {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let line = match parse_python_int(piece) {
            Ok(PythonInt::Valid(n)) if n >= 1 => usize::try_from(n).unwrap_or(usize::MAX),
            Ok(PythonInt::PositiveOverflow) => usize::MAX,
            Ok(PythonInt::Valid(_)) | Ok(PythonInt::NegativeOverflow) => {
                return Err("--lines requires positive line numbers".to_string());
            }
            Err(()) => {
                return Err(format!(
                    "invalid literal for int() with base 10: {}",
                    python_repr_str(piece)
                ));
            }
        };
        found.insert(line);
    }
    if found.is_empty() {
        return Err("--lines requires a line number".to_string());
    }
    Ok(found)
}

fn parse_positive_float(raw: &str, option: &str) -> Result<f64, String> {
    let val = raw.parse::<f64>().map_err(|_| {
        format!(
            "could not convert string to float: {}",
            python_repr_str(raw)
        )
    })?;
    if !val.is_finite() || val <= 0.0 {
        return Err(format!("{option} requires a positive number"));
    }
    Ok(val)
}

fn env_flag_truthy(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed == "1" || trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("yes")
}

fn env_no_persistent_runner() -> bool {
    std::env::var("UB_TOOLS_NO_PERSISTENT_RUNNER").is_ok_and(|raw| env_flag_truthy(&raw))
}

fn help_error(msg: impl AsRef<str>, help: &str) -> Options {
    Options {
        action: "help".to_string(),
        message: format!("{}\n\n{help}", msg.as_ref()),
        exit_code: 1,
        ..Default::default()
    }
}

fn parse_mutation_warning(raw: &str) -> Result<i64, String> {
    match parse_python_int(raw) {
        Ok(PythonInt::Valid(n)) => Ok(n.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64),
        Ok(PythonInt::PositiveOverflow) => Ok(i64::MAX),
        Ok(PythonInt::NegativeOverflow) => Ok(i64::MIN),
        Err(()) => Err(format!(
            "invalid literal for int() with base 10: {}",
            python_repr_str(raw)
        )),
    }
}

fn apply_cli_runner_flag(options: &mut Options, arg: &str) -> bool {
    match arg {
        "--no-persistent-runner" => options.no_persistent_runner = true,
        "--no-schemata" => options.no_schemata = true,
        "--isolate" => options.isolate = true,
        "--full-graph" => options.full_graph = true,
        _ => return false,
    }
    true
}

fn apply_cli_mode_flag(options: &mut Options, arg: &str) -> bool {
    match arg {
        "--no-coverage" => options.no_coverage = true,
        "--use-existing-coverage" | "--reuse-coverage" => options.use_existing_coverage = true,
        "--scan" => options.scan = true,
        "--mutate-all" => options.mutate_all = true,
        "--since-last-run" => options.since_last_run = true,
        _ => return false,
    }
    true
}

fn apply_cli_output_flag(options: &mut Options, arg: &str) -> bool {
    match arg {
        "--changed" => options.changed = true,
        "--changed-lines" => options.changed_lines = true,
        "--verbose" => options.verbose = true,
        "--json" => options.json = true,
        "--no-metrics" => options.no_metrics = true,
        "--no-cache" => options.no_cache = true,
        _ => return false,
    }
    true
}

fn string_option_slot<'a>(options: &'a mut Options, arg: &str) -> Option<&'a mut Option<String>> {
    match arg {
        "--coverage-command" => Some(&mut options.coverage_command),
        "--test-command" => Some(&mut options.test_command),
        "--xcode-scheme" => Some(&mut options.xcode_scheme),
        "--xcode-destination" => Some(&mut options.xcode_destination),
        "--base" => Some(&mut options.base),
        _ => None,
    }
}

fn apply_cli_string_flag(
    options: &mut Options,
    args: &[String],
    index: usize,
    arg: &str,
) -> Result<bool, String> {
    if matches!(arg, "-s" | "--source-root") {
        options.source_roots.push(take(args, index, arg)?.to_string());
        return Ok(true);
    }
    if arg == "--root" {
        options.project_root = PathBuf::from(take(args, index, arg)?);
        return Ok(true);
    }
    let Some(slot) = string_option_slot(options, arg) else {
        return Ok(false);
    };
    *slot = Some(take(args, index, arg)?.to_string());
    Ok(true)
}

fn apply_timeout_numeric_value(options: &mut Options, arg: &str, raw: &str) -> Result<bool, String> {
    match arg {
        "--timeout-factor" => {
            options.timeout_factor = parse_positive_float(raw, "--timeout-factor")?;
        }
        "--timeout" => options.timeout = Some(parse_positive_float(raw, "--timeout")?),
        _ => return Ok(false),
    }
    Ok(true)
}

fn apply_count_numeric_value(options: &mut Options, arg: &str, raw: &str) -> Result<(), String> {
    match arg {
        "--mutation-warning" => options.mutation_warning = parse_mutation_warning(raw)?,
        "--max-workers" => options.max_workers = Some(parse_workers(raw)?),
        "--lines" => options.lines = Some(parse_lines(raw)?),
        _ => {}
    }
    Ok(())
}

fn apply_cli_numeric_flag(
    options: &mut Options,
    args: &[String],
    index: usize,
    arg: &str,
) -> Result<bool, String> {
    const NUMERIC_FLAGS: &[&str] = &[
        "--timeout-factor",
        "--timeout",
        "--mutation-warning",
        "--max-workers",
        "--lines",
    ];
    if !NUMERIC_FLAGS.contains(&arg) {
        return Ok(false);
    }
    let raw = take(args, index, arg)?;
    if !apply_timeout_numeric_value(options, arg, raw)? {
        apply_count_numeric_value(options, arg, raw)?;
    }
    Ok(true)
}

fn apply_cli_arg(options: &mut Options, args: &[String], index: &mut usize) -> Result<(), String> {
    let arg = args[*index].as_str();
    if apply_cli_runner_flag(options, arg)
        || apply_cli_mode_flag(options, arg)
        || apply_cli_output_flag(options, arg)
    {
        *index += 1;
        return Ok(());
    }
    if apply_cli_string_flag(options, args, *index, arg)?
        || apply_cli_numeric_flag(options, args, *index, arg)?
    {
        *index += 2;
        return Ok(());
    }
    if arg.starts_with('-') {
        return Err(format!("Unknown option: {arg}"));
    }
    options.positionals.push(arg.to_string());
    *index += 1;
    Ok(())
}

fn check_mode_conflicts(options: &Options) -> Result<(), &'static str> {
    if options.mutate_all && options.since_last_run {
        return Err("--mutate-all cannot be combined with --since-last-run");
    }
    if options.no_coverage && options.coverage_command.is_some() {
        return Err("--no-coverage cannot be combined with --coverage-command");
    }
    if options.scan && options.mutate_all {
        return Err("--scan cannot be combined with --mutate-all");
    }
    Ok(())
}

fn check_scope_conflicts(options: &Options) -> Result<(), &'static str> {
    if options.scan && options.max_workers.is_some() {
        return Err("--scan cannot be combined with --max-workers");
    }
    if options.base.is_some() && !options.changed && !options.changed_lines {
        return Err("--base requires --changed or --changed-lines");
    }
    if options.changed_lines && options.lines.is_some() {
        return Err("--changed-lines cannot be combined with --lines");
    }
    Ok(())
}

/// Parse CLI arguments using exact Python `mutator.cli.parse_args` rules.
pub fn parse_args_with_help(args: &[String], help: &str) -> Options {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Options {
            action: "help".to_string(),
            message: help.to_string(),
            exit_code: 0,
            ..Default::default()
        };
    }

    let mut options = Options::default();
    let mut index = 0usize;
    while index < args.len() {
        if let Err(err) = apply_cli_arg(&mut options, args, &mut index) {
            return help_error(err, help);
        }
    }
    if let Err(err) = check_mode_conflicts(&options).and_then(|()| check_scope_conflicts(&options)) {
        return help_error(err, help);
    }
    options.no_metrics = options.no_metrics || ub_runtime::env_no_metrics();
    options.no_cache = options.no_cache || ub_runtime::env_no_cache();
    options.no_persistent_runner = options.no_persistent_runner || env_no_persistent_runner();
    options
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatusError {
    pub code: i32,
    pub message: String,
}

impl From<ub_runtime::GitCommandError> for GitStatusError {
    fn from(err: ub_runtime::GitCommandError) -> Self {
        Self {
            code: err.code,
            message: err.message,
        }
    }
}

/// Added and modified files under `root`, resolved from `git status -z`.
pub fn changed_files(root: &Path) -> Result<Vec<PathBuf>, GitStatusError> {
    ub_runtime::git_changed_files(root).map_err(GitStatusError::from)
}

fn split_positionals(root: &Path, args: &[String]) -> (Vec<PathBuf>, Vec<String>) {
    let mut existing = Vec::new();
    let mut filters = Vec::new();
    for arg in args {
        let p = Path::new(arg);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };
        if candidate.exists() {
            existing.push(resolve_path(&candidate));
        } else {
            filters.push(arg.clone());
        }
    }
    (existing, filters)
}

fn explicit_sources<D: DiscoverProvider>(
    existing: &[PathBuf],
    root: &Path,
    discover: &D,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for path in existing {
        if path.is_dir() {
            files.extend(iter_source_files(
                std::slice::from_ref(path),
                root,
                discover,
            ));
            continue;
        }
        if is_mutable_source(path, root, discover) {
            files.push(path.clone());
            continue;
        }
        if is_skipped_test(path, root, discover) {
            eprintln!("Skipping test file {}", path.display());
        }
    }
    files
}

fn choose_files<D: DiscoverProvider>(
    options: &Options,
    root: &Path,
    existing: &[PathBuf],
    discover: &D,
) -> Result<Vec<PathBuf>, GitStatusError> {
    if options.changed {
        let changed = changed_files(root)?;
        return Ok(changed
            .into_iter()
            .filter(|p| is_mutable_source(p, root, discover))
            .collect());
    }
    if !options.source_roots.is_empty() {
        let starts: Vec<PathBuf> = options
            .source_roots
            .iter()
            .map(|p| resolve_path(&root.join(p)))
            .collect();
        return Ok(iter_source_files(&starts, root, discover));
    }
    if !existing.is_empty() {
        return Ok(explicit_sources(existing, root, discover));
    }
    Ok(iter_source_files(
        std::slice::from_ref(&root.to_path_buf()),
        root,
        discover,
    ))
}

fn matching_filters(files: Vec<PathBuf>, filters: &[String]) -> Vec<PathBuf> {
    if filters.is_empty() {
        return files;
    }
    files
        .into_iter()
        .filter(|path| {
            let text = to_posix(path);
            filters.iter().any(|item| text.contains(item.as_str()))
        })
        .collect()
}

fn inside_root(files: Vec<PathBuf>, root: &Path) -> Vec<PathBuf> {
    let mut inside = Vec::with_capacity(files.len());
    for path in files {
        if path.strip_prefix(root).is_ok() {
            inside.push(path);
            continue;
        }
        let resolved = resolve_path(&path);
        if resolved.strip_prefix(root).is_err() {
            eprintln!(
                "Skipping {}; it is outside {}",
                path.display(),
                root.display()
            );
            continue;
        }
        inside.push(resolved);
    }
    inside
}

struct FileSelection {
    files: Vec<PathBuf>,
    changed_lines: Option<HashMap<String, ChangedLines>>,
}

fn finalize_selected_files(
    candidates: Vec<PathBuf>,
    filters: &[String],
    root: &Path,
) -> Vec<PathBuf> {
    let matched = matching_filters(candidates, filters);
    let inside = inside_root(matched, root);
    let mut deduped: Vec<(String, PathBuf)> =
        inside.into_iter().map(|p| (to_posix(&p), p)).collect();
    deduped.sort_by(|a, b| a.0.cmp(&b.0));
    deduped.dedup_by(|a, b| a.0 == b.0);
    deduped.into_iter().map(|(_, p)| p).collect()
}

fn matches_explicit_scope(path: &Path, existing: &[PathBuf]) -> bool {
    existing.is_empty() || existing.iter().any(|e| path == *e || path.starts_with(e))
}

fn index_changed_lines(
    files: &[PathBuf],
    raw_map: &mut HashMap<String, ChangedLines>,
    root: &Path,
) -> HashMap<String, ChangedLines> {
    let mut by_key = HashMap::with_capacity(files.len());
    for resolved in files {
        if let Some(lines) = raw_map.remove(&to_posix(resolved))
            && let Ok(key) = source_key_resolved(resolved, root)
        {
            by_key.insert(key, lines);
        }
    }
    by_key
}

fn resolve_diff_selection<D: DiscoverProvider>(
    options: &Options,
    root: &Path,
    existing: &[PathBuf],
    filters: &[String],
    discover: &D,
) -> Result<FileSelection, GitStatusError> {
    let scope = ub_runtime::git_changed_lines(root, options.base.as_deref())?;
    let mut raw_map: HashMap<String, ChangedLines> = HashMap::with_capacity(scope.len());
    let mut candidates = Vec::with_capacity(scope.len());
    for (path, lines) in scope {
        if !is_mutable_source(&path, root, discover) || !matches_explicit_scope(&path, existing) {
            continue;
        }
        if options.changed_lines {
            raw_map.insert(to_posix(&path), lines);
        }
        candidates.push(path);
    }
    let files = finalize_selected_files(candidates, filters, root);
    let changed_lines = options
        .changed_lines
        .then(|| index_changed_lines(&files, &mut raw_map, root));
    Ok(FileSelection {
        files,
        changed_lines,
    })
}

fn resolve_selection_with<D: DiscoverProvider>(
    options: &Options,
    discover: &D,
) -> Result<FileSelection, GitStatusError> {
    let root = resolve_path(&options.project_root);
    let (existing, filters) = split_positionals(&root, &options.positionals);
    if options.changed_lines || (options.changed && options.base.is_some()) {
        return resolve_diff_selection(options, &root, &existing, &filters, discover);
    }
    let files = choose_files(options, &root, &existing, discover)?;
    Ok(FileSelection {
        files: finalize_selected_files(files, &filters, &root),
        changed_lines: None,
    })
}

/// Select sorted mutable source files under `options.project_root`.
pub fn select_files_with<D: DiscoverProvider>(
    options: &Options,
    discover: &D,
) -> Result<Vec<PathBuf>, GitStatusError> {
    resolve_selection_with(options, discover).map(|sel| sel.files)
}

fn effective_lines<'a>(
    explicit_lines: Option<&'a HashSet<usize>>,
    file_key: Option<&str>,
    changed_lines: Option<&HashMap<String, ChangedLines>>,
) -> Option<Cow<'a, HashSet<usize>>> {
    if let Some(lines) = explicit_lines {
        return Some(Cow::Borrowed(lines));
    }
    let map = changed_lines?;
    let key = file_key?;
    map.get(key)
        .and_then(|changed| changed.to_line_set().map(Cow::Owned))
}

/// Abstraction for CLI execution dependencies (`crapper` coverage + engine).
pub trait CliProvider: DiscoverProvider + EngineProvider {
    fn run_coverage(&self, root: &Path, files: &[PathBuf]) -> i32;
    fn run_coverage_scoped(&self, root: &Path, files: &[PathBuf], scoped: bool) -> i32 {
        let _ = scoped;
        self.run_coverage(root, files)
    }
    fn covered_lines(&self, root: &Path, path: &Path, language: &str) -> Option<HashSet<usize>>;
}

fn should_skip_coverage(options: &Options) -> bool {
    options.no_coverage || options.use_existing_coverage || options.scan
}

fn is_scoped_coverage(options: &Options) -> bool {
    options.changed
        || options.changed_lines
        || options.lines.is_some()
        || !options.positionals.is_empty()
}

fn run_override_coverage_cmd(cmd_str: &str, root: &Path, verbose: bool) -> i32 {
    use crate::runner::{Command, Runner};
    let result = CommandRunner::new(verbose).run(&Command::Shell(cmd_str.to_string()), root, None);
    if result.code == 0 {
        return 0;
    }
    eprintln!(
        "Coverage command exited {}. Reports already on disk will not be read.",
        result.code
    );
    let lines: Vec<&str> = result.output.lines().collect();
    let tail = lines[lines.len().saturating_sub(20)..].join("\n");
    if !tail.is_empty() {
        eprintln!("{tail}");
    }
    result.code
}

fn prepare_coverage<P: CliProvider>(
    options: &Options,
    root: &Path,
    files: &[PathBuf],
    provider: &P,
) -> i32 {
    if should_skip_coverage(options) {
        return 0;
    }
    let _cov_lock = ub_runtime::acquire_repo_lock(
        "coverage",
        root,
        Some(&format!(
            "Waiting for another coverage run on {}...",
            root.display()
        )),
    )
    .ok();
    if let Some(cmd_str) = &options.coverage_command {
        return run_override_coverage_cmd(cmd_str, root, options.verbose);
    }
    provider.run_coverage_scoped(root, files, is_scoped_coverage(options))
}

fn coverage_for<P: CliProvider>(
    options: &Options,
    root: &Path,
    path: &Path,
    provider: &P,
) -> Option<HashSet<usize>> {
    if options.no_coverage {
        return None;
    }
    let language = DiscoverProvider::language_of(provider, path)?;
    provider.covered_lines(root, path, language)
}

fn print_help(options: &Options) -> i32 {
    let ending = if options.message.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    if options.exit_code == 0 {
        print!("{}{ending}", options.message);
    } else {
        eprint!("{}{ending}", options.message);
    }
    options.exit_code
}

fn restore(root: &Path) {
    for path in restore_backups(root) {
        eprintln!("Restored {} from an interrupted mutation.", path.display());
    }
}

fn write_stdout_bytes(bytes: &[u8]) {
    let stdout = std::io::stdout();
    let mut out = BufWriter::with_capacity(256 * 1024, stdout.lock());
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

struct CacheSession {
    path: Option<PathBuf>,
    cache: SiteCache,
}

impl CacheSession {
    fn open(no_cache: bool, root: &Path) -> Self {
        if no_cache {
            return Self {
                path: None,
                cache: SiteCache::default(),
            };
        }
        let path = repo_cache_path(root);
        let cache = SiteCache::load_from(&path);
        Self {
            path: Some(path),
            cache,
        }
    }

    fn enabled(&self) -> bool {
        self.path.is_some()
    }

    fn save_misses(&mut self, misses: Vec<(String, CachedSites)>, active_keys: &HashSet<String>) {
        if misses.is_empty() {
            return;
        }
        if let Some(path) = self.path.as_deref() {
            self.cache.merge_and_save_to(path, misses, active_keys);
        }
    }
}

struct FileCacheLookup<'a> {
    canonical_key: String,
    file_key: Option<String>,
    language: &'static str,
    stamp: Option<FileStamp>,
    cached_sites: Option<&'a [Site]>,
}

fn lookup_file_cache_resolved<'a, P: CliProvider>(
    session: &'a CacheSession,
    manifests: &mut ManifestStampCache,
    resolved: &Path,
    resolved_root: &Path,
    provider: &P,
) -> FileCacheLookup<'a> {
    let canonical_key = to_posix(resolved);
    let language = DiscoverProvider::language_of(provider, resolved).unwrap_or("");
    let file_key = source_key_resolved(resolved, resolved_root).ok();
    if !session.enabled() {
        return FileCacheLookup {
            canonical_key,
            file_key,
            language,
            stamp: None,
            cached_sites: None,
        };
    }
    let stamp = file_stamp(resolved, language, manifests);
    let cached_sites = match (&file_key, stamp) {
        (Some(fk), Some(st)) => session.cache.get(&canonical_key, st, fk, language),
        _ => None,
    };
    FileCacheLookup {
        canonical_key,
        file_key,
        language,
        stamp,
        cached_sites,
    }
}

fn print_scan_text(scanned: &[ScanFileData]) {
    let stdout = std::io::stdout();
    let mut out = BufWriter::with_capacity(256 * 1024, stdout.lock());
    for item in scanned {
        let text = format_scan(
            &item.file,
            &item.sites,
            &item.changed,
            item.covered.as_ref(),
        );
        let _ = out.write_all(text.as_bytes());
    }
    let _ = out.flush();
}

const SCOPED_CACHE_BYPASS_MAX_FILES: usize = 32;

fn should_bypass_site_cache(options: &Options, file_count: usize) -> bool {
    let is_changed_scope = options.changed || options.changed_lines;
    options.no_cache || (is_changed_scope && file_count <= SCOPED_CACHE_BYPASS_MAX_FILES)
}

struct ScanContext<'a, P> {
    session: &'a CacheSession,
    options: &'a Options,
    root: &'a Path,
    changed_lines: Option<&'a HashMap<String, ChangedLines>>,
    history_index: &'a HistoryIndex,
    empty_history: &'a History,
    provider: &'a P,
}

fn scan_single_file<'a, P: CliProvider>(
    ctx: &ScanContext<'a, P>,
    manifests: &mut ManifestStampCache,
    path: &Path,
) -> (FileCacheLookup<'a>, Result<ScanFileData, String>) {
    let lookup = lookup_file_cache_resolved(ctx.session, manifests, path, ctx.root, ctx.provider);
    let cov = coverage_for(ctx.options, ctx.root, path, ctx.provider);
    let history = lookup
        .file_key
        .as_deref()
        .and_then(|key| ctx.history_index.get(key))
        .unwrap_or(ctx.empty_history);
    let eff_lines = effective_lines(
        ctx.options.lines.as_ref(),
        lookup.file_key.as_deref(),
        ctx.changed_lines,
    );
    let scan_opts = ScanOptions {
        covered_lines: cov.as_ref(),
        ignore_coverage: ctx.options.no_coverage,
        lines: eff_lines.as_deref(),
        cached_sites: lookup.cached_sites,
    };
    let outcome = match lookup.file_key.as_deref() {
        Some(file_key) => scan_file_resolved_with_history(
            path,
            ctx.root,
            file_key,
            &scan_opts,
            history,
            ctx.provider,
        ),
        None => scan_file_cached_with_history(path, ctx.root, &scan_opts, history, ctx.provider),
    };
    (lookup, outcome)
}

fn build_cache_miss(
    enabled: bool,
    lookup: FileCacheLookup<'_>,
    discovered: Option<Vec<Site>>,
) -> Option<(String, CachedSites)> {
    if !enabled {
        return None;
    }
    let sites = discovered?;
    let stamp = lookup.stamp?;
    let file_key = lookup.file_key?;
    Some((
        lookup.canonical_key,
        CachedSites {
            stamp,
            file_key,
            language: lookup.language.to_string(),
            sites,
        },
    ))
}

struct ScanCollector {
    line_scoped: bool,
    scanned: Vec<ScanFileData>,
    misses: Vec<(String, CachedSites)>,
    active_keys: HashSet<String>,
}

impl ScanCollector {
    fn new(line_scoped: bool, capacity: usize) -> Self {
        Self {
            line_scoped,
            scanned: Vec::with_capacity(capacity),
            misses: Vec::new(),
            active_keys: HashSet::with_capacity(capacity),
        }
    }

    fn record_ok(
        &mut self,
        session_enabled: bool,
        lookup: FileCacheLookup<'_>,
        mut data: ScanFileData,
    ) {
        self.active_keys.insert(lookup.canonical_key.clone());
        let discovered = data.discovered_sites.take();
        if let Some(entry) = build_cache_miss(session_enabled, lookup, discovered) {
            self.misses.push(entry);
        }
        if !(self.line_scoped && data.sites.is_empty()) {
            self.scanned.push(data);
        }
    }
}

fn emit_scan_output(json: bool, scanned: &[ScanFileData]) {
    if json {
        write_stdout_bytes(format_scan_json(scanned).as_bytes());
    } else {
        print_scan_text(scanned);
    }
}

fn scan<P: CliProvider + Sync>(
    options: &Options,
    root: &Path,
    files: &[PathBuf],
    changed_lines: Option<&HashMap<String, ChangedLines>>,
    provider: &P,
) -> i32 {
    let mut session = CacheSession::open(should_bypass_site_cache(options, files.len()), root);
    let history_index = HistoryIndex::load(root);
    let empty_history = History::default();
    let ctx = ScanContext {
        session: &session,
        options,
        root,
        changed_lines,
        history_index: &history_index,
        empty_history: &empty_history,
        provider,
    };
    let results: Vec<(FileCacheLookup<'_>, Result<ScanFileData, String>)> = files
        .par_iter()
        .map_init(ManifestStampCache::new, |manifests, path| {
            scan_single_file(&ctx, manifests, path)
        })
        .collect();

    let line_scoped = options.changed_lines || options.lines.is_some();
    let mut collector = ScanCollector::new(line_scoped, files.len());
    for (lookup, outcome) in results {
        match outcome {
            Ok(data) => collector.record_ok(session.enabled(), lookup, data),
            Err(err) => {
                if !options.json {
                    print_scan_text(&collector.scanned);
                }
                eprintln!("{err}");
                return 2;
            }
        }
    }
    session.save_misses(collector.misses, &collector.active_keys);
    emit_scan_output(options.json, &collector.scanned);
    0
}

#[derive(Default)]
struct MutateAccumulator {
    forms: Vec<FormResult>,
    sites: Vec<MutateSite>,
    written: Vec<String>,
    skipped: Vec<SkippedFile>,
    executed_killed: usize,
    executed_survived: usize,
    executed_timeout: usize,
    baseline_failed: bool,
    survived: bool,
    timed_out: bool,
}

fn should_keep_site(
    site: &Site,
    status: Option<&str>,
    line_filter: Option<&HashSet<usize>>,
) -> bool {
    let Some(st) = status else {
        return false;
    };
    match line_filter {
        None => true,
        Some(lines) => st != "uncovered" || lines.contains(&site.line),
    }
}

fn record_result_sites(
    sites: Vec<Site>,
    statuses: &HashMap<String, String>,
    json: bool,
    line_filter: Option<&HashSet<usize>>,
    acc_sites: &mut Vec<MutateSite>,
) {
    if json {
        for site in sites {
            let status = statuses.get(&site.mutation_id).cloned();
            if should_keep_site(&site, status.as_deref(), line_filter) {
                acc_sites.push(MutateSite { site, status });
            }
        }
        return;
    }
    let filtered_sites: Vec<Site> = if line_filter.is_some() {
        sites
            .into_iter()
            .filter(|site| {
                let st = statuses.get(&site.mutation_id).map(String::as_str);
                should_keep_site(site, st, line_filter)
            })
            .collect()
    } else {
        sites
    };
    print!("{}", format_site_log(&filtered_sites, statuses));
}

fn extend_scoped_forms(
    forms: Vec<FormResult>,
    scoped_forms: Option<&HashSet<(String, String)>>,
    acc_forms: &mut Vec<FormResult>,
) {
    let Some(scoped) = scoped_forms else {
        acc_forms.extend(forms);
        return;
    };
    acc_forms.extend(forms.into_iter().filter(|f| {
        f.killed > 0
            || f.survived > 0
            || f.timeout > 0
            || scoped.contains(&(f.namespace.clone(), f.id.clone()))
    }));
}

fn record_result(
    result: RunResult,
    json: bool,
    line_filter: Option<&HashSet<usize>>,
    acc: &mut MutateAccumulator,
) {
    if !result.skipped.is_empty() {
        eprintln!("Skipping {}: {}", result.path, result.skipped);
        acc.skipped.push(SkippedFile {
            file: result.path,
            reason: result.skipped,
        });
        return;
    }
    if result.baseline_failed {
        eprintln!("{}", result.baseline_message);
        acc.baseline_failed = true;
        return;
    }
    let scoped_forms: Option<HashSet<(String, String)>> = line_filter.map(|lines| {
        result
            .sites
            .iter()
            .filter(|site| lines.contains(&site.line))
            .map(|site| (site.namespace.clone(), site.form_id.clone()))
            .collect()
    });
    record_result_sites(
        result.sites,
        &result.statuses,
        json,
        line_filter,
        &mut acc.sites,
    );
    if result.forms.iter().any(|f| f.survived > 0) {
        acc.survived = true;
    }
    if result.executed_timeout > 0 || result.forms.iter().any(|f| f.timeout > 0) {
        acc.timed_out = true;
    }
    acc.executed_killed += result.executed_killed;
    acc.executed_survived += result.executed_survived;
    acc.executed_timeout += result.executed_timeout;
    extend_scoped_forms(result.forms, scoped_forms.as_ref(), &mut acc.forms);
    acc.written.extend(result.written);
}

fn finish(baseline_failed: bool, survived: bool, timed_out: bool) -> i32 {
    if baseline_failed {
        return 2;
    }
    if survived || timed_out {
        return 3;
    }
    0
}

fn log_written_paths(written: &[String], out: &mut dyn IoWrite) {
    if written.len() <= 3 {
        for path in written {
            let _ = writeln!(out, "Wrote {path}");
        }
    } else {
        let _ = writeln!(
            out,
            "[mutator] Wrote {} metrics files under .metrics/mutate/ (first: {}).",
            written.len(),
            written[0]
        );
    }
}

fn mutant_word(count: usize) -> &'static str {
    if count == 1 { "mutant" } else { "mutants" }
}

fn push_cache_miss(
    session: &CacheSession,
    lookup: FileCacheLookup<'_>,
    result: &RunResult,
    misses: &mut Vec<(String, CachedSites)>,
) {
    if !session.enabled()
        || lookup.cached_sites.is_some()
        || !result.skipped.is_empty()
        || result.baseline_failed
    {
        return;
    }
    if let (Some(st), Some(fk)) = (lookup.stamp, lookup.file_key) {
        misses.push((
            lookup.canonical_key,
            CachedSites {
                stamp: st,
                file_key: fk,
                language: lookup.language.to_string(),
                sites: result.sites.clone(),
            },
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn mutate_single_file<P: CliProvider + Sync>(
    options: &Options,
    root: &Path,
    path: &Path,
    changed_lines: Option<&HashMap<String, ChangedLines>>,
    session: &CacheSession,
    manifests: &mut ManifestStampCache,
    runner: &CommandRunner,
    baselines: &mut BaselineCache,
    history_index: &HistoryIndex,
    empty_history: &History,
    worker_ctx: &mut WorkerContext,
    killer_cache: Option<&mut KillerCache>,
    provider: &P,
    active_keys: &mut HashSet<String>,
    active_file_keys: &mut HashSet<String>,
    misses: &mut Vec<(String, CachedSites)>,
    acc: &mut MutateAccumulator,
) {
    let cov = coverage_for(options, root, path, provider);
    let lookup = lookup_file_cache_resolved(session, manifests, path, root, provider);
    let history = lookup
        .file_key
        .as_deref()
        .and_then(|key| history_index.get(key))
        .unwrap_or(empty_history);
    let eff_lines = effective_lines(options.lines.as_ref(), lookup.file_key.as_deref(), changed_lines);
    let opts = MutateOptions {
        covered_lines: cov.as_ref(),
        ignore_coverage: options.no_coverage,
        mutate_all: options.mutate_all,
        lines: eff_lines.as_deref(),
        test_command: options.test_command.as_deref(),
        timeout_factor: options.timeout_factor,
        timeout_cap: options.timeout,
        persistent_mode: if options.no_persistent_runner {
            PersistentRunnerMode::Disabled
        } else {
            PersistentRunnerMode::Auto
        },
        schemata_mode: if options.no_schemata {
            SchemataMode::Disabled
        } else if options.isolate {
            SchemataMode::Isolated
        } else {
            SchemataMode::Auto
        },
        full_graph: options.full_graph,
        mutation_warning: options.mutation_warning,
        max_workers: options.max_workers,
        xcode_scheme: options.xcode_scheme.as_deref(),
        xcode_destination: options.xcode_destination.as_deref(),
        no_metrics: options.no_metrics,
    };
    let result = mutate_file_cached_with_context(
        path,
        root,
        runner,
        &opts,
        baselines,
        history,
        lookup.cached_sites,
        worker_ctx,
        killer_cache,
        provider,
    );
    active_keys.insert(lookup.canonical_key.clone());
    if !result.path.is_empty() {
        active_file_keys.insert(result.path.clone());
    }
    push_cache_miss(session, lookup, &result, misses);
    record_result(result, options.json, eff_lines.as_deref(), acc);
}

fn emit_mutate_output(options: &Options, acc: &MutateAccumulator) {
    if options.json {
        let report = MutateReport {
            forms: &acc.forms,
            sites: &acc.sites,
            written: &acc.written,
            skipped: &acc.skipped,
            executed_killed: acc.executed_killed,
            executed_survived: acc.executed_survived,
            executed_timeout: acc.executed_timeout,
            baseline_failed: acc.baseline_failed,
            scoped: options.lines.is_some() || options.changed_lines,
        };
        write_stdout_bytes(format_mutate_json(&report).as_bytes());
    } else if !acc.forms.is_empty() {
        write_stdout_bytes(format_results(&acc.forms).as_bytes());
    }
    log_written_paths(&acc.written, &mut std::io::stderr());
}

fn format_survived_summary(
    run_killed: usize,
    run_survived: usize,
    total_killed: usize,
    total_survived: usize,
    total_uncovered: usize,
) -> String {
    let carried_survived = total_survived.saturating_sub(run_survived);
    let run_word = mutant_word(run_survived);
    let cf_word = mutant_word(carried_survived);
    if run_survived == 0 && carried_survived > 0 {
        let rk_word = mutant_word(run_killed);
        format!(
            "[mutator] FAIL (exit 3): this run killed {run_killed}/{run_killed} executed {rk_word} (0 survived); {carried_survived} carried-forward {cf_word} from prior .metrics/mutate snapshots caused exit 3 (total: killed={total_killed}, survived={total_survived}, uncovered={total_uncovered})."
        )
    } else if carried_survived > 0 {
        format!(
            "[mutator] FAIL (exit 3): this run had {run_survived} {run_word} survive (this run: killed={run_killed}, survived={run_survived}; plus {carried_survived} carried-forward {cf_word}; total: killed={total_killed}, survived={total_survived}, uncovered={total_uncovered}). Review survived sites for missing test assertions or dead code."
        )
    } else {
        format!(
            "[mutator] FAIL (exit 3): {run_survived} {run_word} survived (killed={total_killed}, survived={total_survived}, uncovered={total_uncovered}). Review survived sites for missing test assertions or dead code."
        )
    }
}

fn log_survived_summary(
    run_killed: usize,
    run_survived: usize,
    total_killed: usize,
    total_survived: usize,
    total_uncovered: usize,
) {
    eprintln!(
        "{}",
        format_survived_summary(
            run_killed,
            run_survived,
            total_killed,
            total_survived,
            total_uncovered,
        )
    );
}

fn format_timeout_summary(
    run_timeout: usize,
    total_killed: usize,
    total_survived: usize,
    total_timeout: usize,
    total_uncovered: usize,
) -> String {
    let count = if run_timeout > 0 { run_timeout } else { total_timeout };
    let word = mutant_word(count);
    format!(
        "[mutator] FAIL (exit 3): {count} {word} timed out (killed={total_killed}, survived={total_survived}, timeout={total_timeout}, uncovered={total_uncovered}). Raise --timeout or investigate hanging mutants."
    )
}

fn format_pass_summary(
    run_killed: usize,
    total_killed: usize,
    total_uncovered: usize,
) -> String {
    let carried_killed = total_killed.saturating_sub(run_killed);
    if total_killed == 0 && total_uncovered > 0 {
        format!(
            "[mutator] WARN (exit 0): 0 mutants executed ({total_uncovered} uncovered). Generate coverage or pass --no-coverage before treating as PASS."
        )
    } else if run_killed > 0 && carried_killed > 0 {
        format!(
            "[mutator] PASS (exit 0): all {total_killed} tested mutants killed (this run: killed={run_killed}; carried-forward: killed={carried_killed}; uncovered={total_uncovered})."
        )
    } else if total_killed > 0 {
        let word = mutant_word(total_killed);
        format!(
            "[mutator] PASS (exit 0): all {total_killed} tested {word} killed (uncovered={total_uncovered})."
        )
    } else {
        "[mutator] INFO (exit 0): 0 mutation sites executed.".to_string()
    }
}

fn log_mutate_summary(acc: &MutateAccumulator) {
    let total_killed: usize = acc.forms.iter().map(|f| f.killed).sum();
    let total_survived: usize = acc.forms.iter().map(|f| f.survived).sum();
    let total_timeout: usize = acc.forms.iter().map(|f| f.timeout).sum();
    let total_uncovered: usize = acc.forms.iter().map(|f| f.uncovered).sum();

    if acc.baseline_failed {
        eprintln!("[mutator] FAIL (exit 2): baseline tests failed before mutation. Fix failing tests first.");
        return;
    }
    if acc.survived {
        log_survived_summary(acc.executed_killed, acc.executed_survived, total_killed, total_survived, total_uncovered);
    }
    if acc.timed_out {
        eprintln!(
            "{}",
            format_timeout_summary(acc.executed_timeout, total_killed, total_survived, total_timeout, total_uncovered)
        );
    }
    if !acc.survived && !acc.timed_out {
        eprintln!("{}", format_pass_summary(acc.executed_killed, total_killed, total_uncovered));
    }
}

struct BatchScanCtx<'a, P> {
    options: &'a Options,
    root: &'a Path,
    changed_lines: Option<&'a HashMap<String, ChangedLines>>,
    session: &'a CacheSession,
    history_index: &'a HistoryIndex,
    empty_history: &'a History,
    provider: &'a P,
}

struct BatchSiteFilter<'a> {
    language: &'a str,
    file_key: &'a str,
    path: &'a Path,
    source: &'a str,
    digests: &'a HashMap<(String, String), String>,
}

fn filter_batch_sites_with_killer_cache<P: CliProvider + Sync>(
    ctx: &BatchScanCtx<'_, P>,
    killer_cache: &mut Option<KillerCache>,
    info: &BatchSiteFilter<'_>,
    selected: Vec<Site>,
) -> Vec<Site> {
    let Some(cache) = killer_cache.as_mut() else {
        return selected;
    };
    if selected.is_empty() {
        return selected;
    }
    let runner_fp = runner_fingerprint(&RunnerKey {
        language: info.language,
        test_command: ctx.options.test_command.as_deref(),
        xcode_scheme: ctx.options.xcode_scheme.as_deref(),
        xcode_destination: ctx.options.xcode_destination.as_deref(),
    });
    let tree_fp = cache
        .file_needs_tree_fingerprint(info.file_key)
        .then(|| cache.current_tree_fingerprint(ctx.root, info.path, info.source, ctx.provider))
        .flatten();
    let kctx = KillContext {
        file_key: info.file_key,
        runner_fp: &runner_fp,
        digests: info.digests,
        test_tree_fp: tree_fp.as_deref(),
        killers: None,
    };
    cache.partition_cached_kills(ctx.root, &selected, &kctx).0
}

struct BatchSiteSelection {
    file_key: String,
    digests: HashMap<(String, String), String>,
    selected: Vec<Site>,
}

fn select_batch_sites<P: CliProvider + Sync>(
    ctx: &BatchScanCtx<'_, P>,
    manifests: &mut ManifestStampCache,
    path: &Path,
    source: &str,
) -> Option<BatchSiteSelection> {
    let cov = coverage_for(ctx.options, ctx.root, path, ctx.provider);
    let lookup = lookup_file_cache_resolved(ctx.session, manifests, path, ctx.root, ctx.provider);
    let file_key = lookup.file_key?;
    let found = match lookup.cached_sites {
        Some(cached) => cached.to_vec(),
        None => ctx.provider.sites_in_file(source, path, ctx.root, &file_key),
    };
    let covered = coverage_map(&found, cov.as_ref(), ctx.options.no_coverage);
    let history = ctx.history_index.get(&file_key).unwrap_or(ctx.empty_history);
    let digests = ctx.provider.form_digests(source, path, ctx.root);
    let eff_lines = effective_lines(ctx.options.lines.as_ref(), Some(&file_key), ctx.changed_lines);
    let selected = select_sites(&found, &covered, history, &digests, ctx.options.mutate_all, eff_lines.as_deref());
    Some(BatchSiteSelection {
        file_key,
        digests,
        selected,
    })
}

fn build_single_batch_target<P: CliProvider + Sync>(
    ctx: &BatchScanCtx<'_, P>,
    manifests: &mut ManifestStampCache,
    killer_cache: &mut Option<KillerCache>,
    path: &Path,
) -> Option<BatchProbeTarget> {
    let language = ctx.provider.language_of(path)?;
    if !crate::schemata::supports_language(language) {
        return None;
    }
    let original = std::fs::read(path).ok()?;
    let source = String::from_utf8(original.clone()).ok()?;
    let sel = select_batch_sites(ctx, manifests, path, &source)?;
    let info = BatchSiteFilter {
        language,
        file_key: &sel.file_key,
        path,
        source: &source,
        digests: &sel.digests,
    };
    let remaining = filter_batch_sites_with_killer_cache(ctx, killer_cache, &info, sel.selected);
    (!remaining.is_empty()).then_some(BatchProbeTarget {
        rel: sel.file_key,
        original,
        language,
        selected: remaining,
    })
}

fn collect_batch_probe_targets<P: CliProvider + Sync>(
    ctx: &BatchScanCtx<'_, P>,
    manifests: &mut ManifestStampCache,
    killer_cache: &mut Option<KillerCache>,
    files: &[PathBuf],
) -> Vec<BatchProbeTarget> {
    if files.len() <= 1 || ctx.options.no_persistent_runner || ctx.options.no_schemata {
        return Vec::new();
    }
    files
        .iter()
        .filter_map(|path| build_single_batch_target(ctx, manifests, killer_cache, path))
        .collect()
}

fn mutate_files<P: CliProvider + Sync>(
    options: &Options,
    root: &Path,
    files: &[PathBuf],
    changed_lines: Option<&HashMap<String, ChangedLines>>,
    provider: &P,
) -> i32 {
    let mut session = CacheSession::open(should_bypass_site_cache(options, files.len()), root);
    let mut killer_cache = (!options.no_cache && !options.mutate_all).then(|| KillerCache::load(root));
    let mut manifests = ManifestStampCache::new();
    let runner = CommandRunner::new(options.verbose);
    let mut baselines = BaselineCache::new();
    let history_index = HistoryIndex::load(root);
    let empty_history = History::default();
    let mut worker_ctx = WorkerContext::with_cache(!options.no_cache);
    if files.len() > 1 {
        worker_ctx.set_batch_files(root, files);
        let scan_ctx = BatchScanCtx {
            options,
            root,
            changed_lines,
            session: &session,
            history_index: &history_index,
            empty_history: &empty_history,
            provider,
        };
        let targets = collect_batch_probe_targets(&scan_ctx, &mut manifests, &mut killer_cache, files);
        if targets.len() > 1 {
            worker_ctx.set_batch_probe_targets(targets);
        }
    }
    let mut acc = MutateAccumulator::default();
    let mut misses = Vec::new();
    let mut active_keys = HashSet::with_capacity(files.len());
    let mut active_file_keys = HashSet::with_capacity(files.len());

    for path in files {
        mutate_single_file(
            options,
            root,
            path,
            changed_lines,
            &session,
            &mut manifests,
            &runner,
            &mut baselines,
            &history_index,
            &empty_history,
            &mut worker_ctx,
            killer_cache.as_mut(),
            provider,
            &mut active_keys,
            &mut active_file_keys,
            &mut misses,
            &mut acc,
        );
    }

    session.save_misses(misses, &active_keys);
    if let Some(cache) = killer_cache.as_mut() {
        cache.flush(root, &active_file_keys);
    }
    let mut seen_written = HashSet::with_capacity(acc.written.len());
    acc.written.retain(|path| seen_written.insert(path.clone()));
    emit_mutate_output(options, &acc);
    log_mutate_summary(&acc);
    finish(acc.baseline_failed, acc.survived, acc.timed_out)
}

/// Execute the full CLI pipeline with the supplied provider.
pub fn run_with<P: CliProvider + Sync>(args: &[String], provider: &P) -> i32 {
    let help = help_text(provider.skip_dirs(), provider.test_dirs());
    let options = parse_args_with_help(args, &help);
    if options.action == "help" {
        return print_help(&options);
    }
    let root = resolve_path(&options.project_root);
    let selection = match resolve_selection_with(&options, provider) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("{}", err.message);
            return err.code;
        }
    };
    let files = selection.files;
    let changed_lines = selection.changed_lines;
    if files.is_empty() {
        if options.json {
            if options.scan {
                print!("{}", format_scan_json(&[]));
            } else {
                print!("{}", format_mutate_json(&MutateReport::default()));
            }
        } else {
            println!("No source files to mutate.");
        }
        return 0;
    }
    if options.scan {
        let _slot = ub_runtime::acquire_global_scan_slot().ok().flatten();
        return scan(&options, &root, &files, changed_lines.as_ref(), provider);
    }
    let _repo_lock = ub_runtime::acquire_repo_lock(
        "mutator",
        &root,
        Some(&format!(
            "Waiting for another mutator run on {}...",
            root.display()
        )),
    )
    .ok();
    restore(&root);
    let coverage = prepare_coverage(&options, &root, &files, provider);
    if coverage != 0 {
        return coverage;
    }
    mutate_files(&options, &root, &files, changed_lines.as_ref(), provider)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::process::Command as ProcessCommand;

    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_string()).collect()
    }

    #[test]
    fn parse_args_validates_flags_and_conflicts() {
        let help = help_text(FALLBACK_SKIP_DIRS, FALLBACK_TEST_DIRS);
        assert_eq!(parse_args_with_help(&s(&["--help"]), &help).exit_code, 0);
        assert!(help.contains("uml-viewer"));
        assert!(help.contains("Vue"));
        assert!(help.contains("__pycache__"));
        assert!(help.contains("testdata"));
        assert!(help.contains("--json"));
        assert!(help.contains("--no-cache"));

        let json_no_cache = parse_args_with_help(&s(&["--scan", "--json", "--no-cache"]), &help);
        assert!(json_no_cache.json);
        assert!(json_no_cache.no_cache);
        assert!(json_no_cache.scan);

        let lines = parse_args_with_help(&s(&["--lines", "2, 4", "src/demo.py"]), &help);
        assert_eq!(lines.lines, Some(HashSet::from([2, 4])));
        assert_eq!(lines.positionals, vec!["src/demo.py"]);

        assert_eq!(
            parse_args_with_help(&s(&["--mutate-all", "--since-last-run"]), &help).exit_code,
            1
        );
        assert_eq!(
            parse_args_with_help(&s(&["--lines", "0"]), &help).exit_code,
            1
        );
        assert_eq!(
            parse_args_with_help(&s(&["--timeout-factor", "0"]), &help).exit_code,
            1
        );
        assert_eq!(
            parse_args_with_help(&s(&["--timeout", "0"]), &help).exit_code,
            1
        );
        assert_eq!(
            parse_args_with_help(&s(&["--timeout", "nan"]), &help).exit_code,
            1
        );
        assert_eq!(
            parse_args_with_help(&s(&["--timeout", "inf"]), &help).exit_code,
            1
        );
        let timeout_and_no_persist = parse_args_with_help(
            &s(&["--timeout", "12.5", "--no-persistent-runner"]),
            &help,
        );
        assert_eq!(timeout_and_no_persist.exit_code, 0);
        assert_eq!(timeout_and_no_persist.timeout, Some(12.5));
        assert!(timeout_and_no_persist.no_persistent_runner);
        assert!(help.contains("--timeout <seconds>"));
        assert!(help.contains("--no-persistent-runner"));
        assert_eq!(
            parse_args_with_help(&s(&["--max-workers", "0"]), &help).exit_code,
            1
        );
        assert_eq!(
            parse_args_with_help(&s(&["--scan", "--max-workers", "2"]), &help).exit_code,
            1
        );
        assert_eq!(
            parse_args_with_help(&s(&["--not-a-flag"]), &help).exit_code,
            1
        );
        assert!(help.contains("--no-metrics"));
        assert!(help.contains("--changed-lines"));
        assert!(help.contains("--base <ref>"));
        assert_eq!(
            parse_args_with_help(&s(&["--base", "main"]), &help).exit_code,
            1
        );
        assert_eq!(
            parse_args_with_help(&s(&["--changed-lines", "--lines", "3"]), &help).exit_code,
            1
        );
        let changed_lines_opt = parse_args_with_help(
            &s(&["--changed-lines", "--base", "main", "--no-metrics"]),
            &help,
        );
        assert_eq!(changed_lines_opt.exit_code, 0);
        assert!(changed_lines_opt.changed_lines);
        assert_eq!(changed_lines_opt.base.as_deref(), Some("main"));
        assert!(changed_lines_opt.no_metrics);

        let big_workers =
            parse_args_with_help(&s(&["--max-workers", "18446744073709551616"]), &help);
        assert_eq!(big_workers.exit_code, 0);
        assert_eq!(big_workers.max_workers, Some(usize::MAX));

        let big_lines = parse_args_with_help(&s(&["--lines", "18446744073709551616"]), &help);
        assert_eq!(big_lines.exit_code, 0);
        assert_eq!(big_lines.lines, Some(HashSet::from([usize::MAX])));

        let zwj_err = parse_args_with_help(&s(&["--lines", "👨\u{200d}👩 family"]), &help);
        assert!(
            zwj_err
                .message
                .starts_with("invalid literal for int() with base 10: '👨\\u200d👩 family'")
        );
        let nbsp_err = parse_args_with_help(&s(&["--lines", "a\u{a0}b"]), &help);
        assert!(
            nbsp_err
                .message
                .starts_with("invalid literal for int() with base 10: 'a\\xa0b'")
        );
        let accent_err = parse_args_with_help(&s(&["--lines", "e\u{301}"]), &help);
        assert!(
            accent_err
                .message
                .starts_with("invalid literal for int() with base 10: 'e\u{301}'")
        );

        let extra_opts = parse_args_with_help(
            &s(&[
                "-s", "src",
                "--root", ".",
                "--coverage-command", "pytest --cov",
                "--test-command", "pytest",
                "--xcode-scheme", "App",
                "--xcode-destination", "macOS",
                "--mutation-warning", "25",
                "--reuse-coverage",
                "--changed",
                "--verbose",
            ]),
            &help,
        );
        assert_eq!(extra_opts.exit_code, 0);
        assert_eq!(extra_opts.source_roots, vec!["src"]);
        assert_eq!(extra_opts.coverage_command.as_deref(), Some("pytest --cov"));
        assert_eq!(extra_opts.test_command.as_deref(), Some("pytest"));
        assert_eq!(extra_opts.xcode_scheme.as_deref(), Some("App"));
        assert_eq!(extra_opts.xcode_destination.as_deref(), Some("macOS"));
        assert_eq!(extra_opts.mutation_warning, 25);
        assert!(extra_opts.use_existing_coverage);
        assert!(extra_opts.changed);
        assert!(extra_opts.verbose);

        assert_eq!(
            parse_args_with_help(&s(&["--mutation-warning", "999999999999999999999"]), &help)
                .mutation_warning,
            i64::MAX
        );
        assert_eq!(
            parse_mutation_warning("-999999999999999999999").unwrap(),
            i64::MIN
        );
        assert_eq!(parse_args_with_help(&s(&["--mutation-warning", "bad"]), &help).exit_code, 1);
        assert_eq!(parse_args_with_help(&s(&["--since-last-run"]), &help).exit_code, 0);
        assert_eq!(
            parse_args_with_help(&s(&["--no-coverage", "--coverage-command", "cov"]), &help).exit_code,
            1
        );
        assert_eq!(parse_args_with_help(&s(&["--scan", "--mutate-all"]), &help).exit_code, 1);
    }

    #[test]
    fn comma_and_and_git_changed_files() {
        assert_eq!(comma_and(&["only"]), "only");
        assert_eq!(comma_and(&["b", "a"]), "a, and b");
        assert_eq!(comma_and(&["c", "a", "b"]), "a, b, and c");

        let outside =
            std::env::temp_dir().join(format!("mutator_outside_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&outside).unwrap();
        assert!(changed_files(&outside).is_err());

        let repo = std::env::temp_dir().join(format!("mutator_git_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let file = repo.join("src").join("demo.py");
        std::fs::write(&file, "def place(x):\n    return x > 0\n").unwrap();
        ProcessCommand::new("git")
            .args(["init"])
            .current_dir(&repo)
            .output()
            .unwrap();
        ProcessCommand::new("git")
            .args(["add", "src/demo.py"])
            .current_dir(&repo)
            .output()
            .unwrap();
        let found = changed_files(&repo).unwrap();
        assert_eq!(found, vec![resolve_path(&file)]);

        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&repo);
    }

    struct CoverageLockTestProvider(std::sync::atomic::AtomicUsize);

    impl DiscoverProvider for CoverageLockTestProvider {
        fn language_of(&self, _path: &Path) -> Option<&'static str> {
            Some("python")
        }
        fn is_test_filename(&self, _file_name: &str) -> bool {
            false
        }
        fn skip_dirs(&self) -> &[&str] {
            FALLBACK_SKIP_DIRS
        }
        fn test_dirs(&self) -> &[&str] {
            FALLBACK_TEST_DIRS
        }
    }

    impl EngineProvider for CoverageLockTestProvider {
        fn sites_in_file(
            &self,
            _source: &str,
            _path: &Path,
            _root: &Path,
            _file_key: &str,
        ) -> Vec<crate::model::Site> {
            Vec::new()
        }
        fn form_digests(
            &self,
            _source: &str,
            _path: &Path,
            _root: &Path,
        ) -> std::collections::HashMap<(String, String), String> {
            std::collections::HashMap::new()
        }
        fn form_spans(
            &self,
            _source: &str,
            _path: &Path,
            _root: &Path,
        ) -> crate::engine::FormSpanMap {
            std::collections::HashMap::new()
        }
        fn test_plan(
            &self,
            root: &Path,
            _source: &Path,
            _language: &str,
            _override_cmd: Option<&str>,
            _xcode_scheme: Option<&str>,
            _xcode_destination: Option<&str>,
        ) -> (crate::runner::Command, PathBuf) {
            (
                crate::runner::Command::Argv(vec!["true".into()]),
                root.to_path_buf(),
            )
        }
    }

    impl CliProvider for CoverageLockTestProvider {
        fn run_coverage(&self, _root: &Path, _files: &[PathBuf]) -> i32 {
            self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            0
        }
        fn covered_lines(
            &self,
            _root: &Path,
            _path: &Path,
            _language: &str,
        ) -> Option<HashSet<usize>> {
            None
        }
    }

    #[test]
    fn prepare_coverage_locks_only_when_generating_coverage() {
        let root = std::env::temp_dir().join(format!("mutator_cov_lock_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        let cov_guard = ub_runtime::acquire_repo_lock("coverage", &root, None).unwrap();
        let provider = CoverageLockTestProvider(std::sync::atomic::AtomicUsize::new(0));

        // Fast-path flags must not wait on the coverage lock or invoke run_coverage.
        for opts in [
            Options {
                no_coverage: true,
                ..Default::default()
            },
            Options {
                use_existing_coverage: true,
                ..Default::default()
            },
            Options {
                scan: true,
                ..Default::default()
            },
        ] {
            assert_eq!(prepare_coverage(&opts, &root, &[], &provider), 0);
        }
        assert_eq!(provider.0.load(std::sync::atomic::Ordering::Acquire), 0);

        // Generating coverage must block on the repo coverage lock until released.
        let (tx, rx) = std::sync::mpsc::channel();
        let root_bg = root.clone();
        let handle = std::thread::spawn(move || {
            let bg_provider = CoverageLockTestProvider(std::sync::atomic::AtomicUsize::new(0));
            let code = prepare_coverage(&Options::default(), &root_bg, &[], &bg_provider);
            tx.send((
                code,
                bg_provider.0.load(std::sync::atomic::Ordering::Acquire),
            ))
            .unwrap();
        });

        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(80))
                .is_err(),
            "prepare_coverage should block while coverage lock is held"
        );
        drop(cov_guard);
        let (code, calls) = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("prepare_coverage should complete after coverage lock drop");
        assert_eq!(code, 0);
        assert_eq!(calls, 1);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn env_no_cache_respected_except_on_help_in_isolated_subprocess() {
        const MARKER: &str = "MUTATOR_CLI_NO_CACHE_SUBPROC";
        if std::env::var_os(MARKER).is_some() {
            let help = help_text(FALLBACK_SKIP_DIRS, FALLBACK_TEST_DIRS);
            let parsed_run = parse_args_with_help(&s(&["--scan"]), &help);
            assert_eq!(parsed_run.action, "mutate");
            assert!(parsed_run.no_cache);

            let parsed_help = parse_args_with_help(&s(&["--help"]), &help);
            assert_eq!(parsed_help.action, "help");
            assert!(!parsed_help.no_cache);

            let parsed_err = parse_args_with_help(&s(&["--not-a-flag"]), &help);
            assert_eq!(parsed_err.action, "help");
            assert!(!parsed_err.no_cache);
            return;
        }

        let exe = std::env::current_exe().expect("current test exe");
        let output = ProcessCommand::new(exe)
            .args([
                "--exact",
                "cli::tests::env_no_cache_respected_except_on_help_in_isolated_subprocess",
                "--nocapture",
            ])
            .env(MARKER, "1")
            .env("UB_TOOLS_NO_CACHE", "1")
            .output()
            .expect("spawn subprocess");
        assert!(
            output.status.success(),
            "subprocess failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn scan_uses_cache_avoids_rewrite_on_hit_and_respects_no_cache() {
        struct CountingSpy {
            sites_calls: std::sync::atomic::AtomicUsize,
        }
        impl DiscoverProvider for CountingSpy {
            fn language_of(&self, _path: &Path) -> Option<&'static str> {
                Some("python")
            }
            fn is_test_filename(&self, _file_name: &str) -> bool {
                false
            }
            fn skip_dirs(&self) -> &[&str] {
                FALLBACK_SKIP_DIRS
            }
            fn test_dirs(&self) -> &[&str] {
                FALLBACK_TEST_DIRS
            }
        }
        impl EngineProvider for CountingSpy {
            fn sites_in_file(
                &self,
                _source: &str,
                _path: &Path,
                _root: &Path,
                file_key: &str,
            ) -> Vec<Site> {
                self.sites_calls
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                vec![Site {
                    file: file_key.to_string(),
                    namespace: "demo".to_string(),
                    form_id: "defn/f".to_string(),
                    name: "f".to_string(),
                    line: 2,
                    start: 10,
                    end: 11,
                    original: ">".to_string(),
                    mutant: ">=".to_string(),
                    category: "comparison".to_string(),
                    mutation_id: "m".to_string(),
                    anchor_line: 2,
                }]
            }
            fn form_digests(
                &self,
                _source: &str,
                _path: &Path,
                _root: &Path,
            ) -> HashMap<(String, String), String> {
                HashMap::new()
            }
            fn form_spans(
                &self,
                _source: &str,
                _path: &Path,
                _root: &Path,
            ) -> crate::engine::FormSpanMap {
                HashMap::new()
            }
            fn test_plan(
                &self,
                root: &Path,
                _source: &Path,
                _language: &str,
                _override_cmd: Option<&str>,
                _xcode_scheme: Option<&str>,
                _xcode_destination: Option<&str>,
            ) -> (crate::runner::Command, PathBuf) {
                (
                    crate::runner::Command::Argv(vec!["true".into()]),
                    root.to_path_buf(),
                )
            }
        }
        impl CliProvider for CountingSpy {
            fn run_coverage(&self, _root: &Path, _files: &[PathBuf]) -> i32 {
                0
            }
            fn covered_lines(
                &self,
                _root: &Path,
                _path: &Path,
                _language: &str,
            ) -> Option<HashSet<usize>> {
                None
            }
        }

        let root = std::env::temp_dir().join(format!("mutator_cli_cache_{}", uuid::Uuid::new_v4()));
        struct Cleanup(PathBuf, PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
                let _ = std::fs::remove_file(&self.1);
            }
        }
        let cache_path = repo_cache_path(&root);
        let _cleanup = Cleanup(root.clone(), cache_path.clone());

        let file = root.join("src").join("demo.py");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "def f(x):\n    return x > 0\n").unwrap();
        let root_str = root.to_string_lossy().into_owned();
        let spy = CountingSpy {
            sites_calls: std::sync::atomic::AtomicUsize::new(0),
        };

        // 1. Cold scan misses cache, calls sites_in_file once, writes cache once.
        let code = run_with(
            &s(&[
                "--scan",
                "--no-coverage",
                "--root",
                &root_str,
                "src/demo.py",
            ]),
            &spy,
        );
        assert_eq!(code, 0);
        assert_eq!(
            spy.sites_calls.load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert!(cache_path.is_file());
        let first_bytes = std::fs::read(&cache_path).unwrap();

        // 2. Warm scan hits cache: sites_in_file count unchanged, cache file untouched.
        let sentinel_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&cache_path)
            .unwrap()
            .set_modified(sentinel_time)
            .unwrap();
        let stamp_before = ub_runtime::file_mtime_size(&cache_path).unwrap();
        assert_eq!(
            run_with(
                &s(&[
                    "--scan",
                    "--no-coverage",
                    "--root",
                    &root_str,
                    "src/demo.py"
                ]),
                &spy,
            ),
            0
        );
        assert_eq!(
            spy.sites_calls.load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert_eq!(
            ub_runtime::file_mtime_size(&cache_path).unwrap(),
            stamp_before
        );
        assert_eq!(std::fs::read(&cache_path).unwrap().len(), first_bytes.len());

        // 3. --no-cache bypasses existing cache and forces re-discovery without rewriting cache.
        assert_eq!(
            run_with(
                &s(&[
                    "--scan",
                    "--no-coverage",
                    "--no-cache",
                    "--root",
                    &root_str,
                    "src/demo.py"
                ]),
                &spy,
            ),
            0
        );
        assert_eq!(
            spy.sites_calls.load(std::sync::atomic::Ordering::Acquire),
            2
        );
        assert_eq!(
            ub_runtime::file_mtime_size(&cache_path).unwrap(),
            stamp_before
        );
    }

    #[test]
    fn log_written_paths_prints_up_to_three_individually_and_compacts_many() {
        let mut small = Vec::new();
        log_written_paths(
            &["a.edn".into(), "b.edn".into(), "c.edn".into()],
            &mut small,
        );
        let small_str = String::from_utf8(small).unwrap();
        assert_eq!(small_str, "Wrote a.edn\nWrote b.edn\nWrote c.edn\n");

        let mut many = Vec::new();
        log_written_paths(
            &[
                "a.edn".into(),
                "b.edn".into(),
                "c.edn".into(),
                "d.edn".into(),
            ],
            &mut many,
        );
        let many_str = String::from_utf8(many).unwrap();
        assert_eq!(
            many_str,
            "[mutator] Wrote 4 metrics files under .metrics/mutate/ (first: a.edn).\n"
        );
    }

    #[test]
    fn cli_helper_guards_cache_miss_and_survived_summary_work() {
        let defaults = Options::default();
        assert!(!defaults.no_persistent_runner);
        if std::env::var_os("UB_TOOLS_NO_PERSISTENT_RUNNER").is_none() {
            assert!(!parse_args_with_help(&[], "").no_persistent_runner);
        }

        for raw in [" 1 ", "TRUE", "yes"] {
            assert!(env_flag_truthy(raw), "expected truthy for {raw:?}");
        }
        for raw in ["0", "", "false", "no"] {
            assert!(!env_flag_truthy(raw), "expected falsy for {raw:?}");
        }

        let mut opts = Options::default();
        assert_eq!(apply_timeout_numeric_value(&mut opts, "--timeout", "5"), Ok(true));
        assert_eq!(opts.timeout, Some(5.0));
        assert_eq!(
            apply_timeout_numeric_value(&mut opts, "--timeout-factor", "2"),
            Ok(true)
        );
        assert_eq!(opts.timeout_factor, 2.0);
        assert_eq!(apply_timeout_numeric_value(&mut opts, "--lines", "1"), Ok(false));

        let stamp = FileStamp {
            mtime_ns: 1,
            size: 1,
            extra_mtime_ns: 0,
            extra_size: 0,
        };
        fn make_lookup(cached: Option<&[Site]>, stamp: FileStamp) -> FileCacheLookup<'_> {
            FileCacheLookup {
                canonical_key: "src/demo.py".into(),
                file_key: Some("src/demo.py".into()),
                language: "python",
                stamp: Some(stamp),
                cached_sites: cached,
            }
        }
        let disabled = CacheSession {
            path: None,
            cache: SiteCache::default(),
        };
        let enabled = CacheSession {
            path: Some(PathBuf::from("c")),
            cache: SiteCache::default(),
        };

        let mut misses = Vec::new();
        push_cache_miss(
            &disabled,
            make_lookup(None, stamp),
            &RunResult::default(),
            &mut misses,
        );
        assert!(misses.is_empty());

        push_cache_miss(
            &enabled,
            make_lookup(Some(&[]), stamp),
            &RunResult::default(),
            &mut misses,
        );
        assert!(misses.is_empty());

        let skipped = RunResult {
            skipped: "skip".into(),
            ..Default::default()
        };
        push_cache_miss(&enabled, make_lookup(None, stamp), &skipped, &mut misses);
        assert!(misses.is_empty());

        let failed = RunResult {
            baseline_failed: true,
            ..Default::default()
        };
        push_cache_miss(&enabled, make_lookup(None, stamp), &failed, &mut misses);
        assert!(misses.is_empty());

        push_cache_miss(
            &enabled,
            make_lookup(None, stamp),
            &RunResult::default(),
            &mut misses,
        );
        assert_eq!(misses.len(), 1);

        assert_eq!(mutant_word(1), "mutant");
        assert_eq!(mutant_word(0), "mutants");
        assert_eq!(mutant_word(2), "mutants");

        let s_cf_one = format_survived_summary(1, 0, 1, 1, 0);
        assert!(s_cf_one.contains("1/1 executed mutant (0 survived)"));
        assert!(s_cf_one.contains("1 carried-forward mutant from prior"));

        let s_cf_many = format_survived_summary(2, 0, 4, 2, 0);
        assert!(s_cf_many.contains("2/2 executed mutants (0 survived)"));
        assert!(s_cf_many.contains("2 carried-forward mutants from prior"));

        let s_both = format_survived_summary(1, 1, 3, 2, 1);
        assert!(s_both.contains("had 1 mutant survive"));
        assert!(s_both.contains("plus 1 carried-forward mutant;"));

        let s_run_one = format_survived_summary(1, 1, 2, 1, 0);
        assert!(s_run_one.contains("1 mutant survived"));
        assert!(!s_run_one.contains("carried-forward"));

        let s_run_many = format_survived_summary(1, 2, 3, 2, 0);
        assert!(s_run_many.contains("2 mutants survived"));

        let s_zero = format_survived_summary(1, 0, 1, 0, 0);
        assert!(s_zero.contains("0 mutants survived"));

        let s_to = format_timeout_summary(2, 3, 0, 2, 0);
        assert!(s_to.contains("FAIL (exit 3): 2 mutants timed out"));
        assert_eq!(finish(false, false, false), 0);
        assert_eq!(finish(true, false, false), 2);
        assert_eq!(finish(false, true, false), 3);
        assert_eq!(finish(false, false, true), 3);
        assert!(parse_args_with_help(&["--full-graph".into()], "").full_graph);
        assert!(!parse_args_with_help(&[], "").full_graph);

        let changed_opts = Options {
            changed: true,
            ..Options::default()
        };
        assert!(should_bypass_site_cache(
            &changed_opts,
            SCOPED_CACHE_BYPASS_MAX_FILES
        ));
        assert!(!should_bypass_site_cache(
            &changed_opts,
            SCOPED_CACHE_BYPASS_MAX_FILES + 1
        ));
    }

    #[test]
    fn python_repr_str_escapes_and_print_help_paths_work() {
        assert_eq!(python_repr_str("a'b"), "\"a'b\"");
        assert_eq!(python_repr_str("a'\"b"), "'a\\'\"b'");
        assert_eq!(python_repr_str("\\\t\n\r"), "'\\\\\\t\\n\\r'");
        assert_eq!(python_repr_str("\u{a0}"), "'\\xa0'");
        assert_eq!(python_repr_str("\u{200d}"), "'\\u200d'");
        assert_eq!(python_repr_str("\u{e0001}"), "'\\U000e0001'");

        let ok_help = Options {
            action: "help".to_string(),
            message: "Usage: mutator\n".to_string(),
            exit_code: 0,
            ..Default::default()
        };
        assert_eq!(print_help(&ok_help), 0);

        let err_help = Options {
            action: "help".to_string(),
            message: "bad option".to_string(),
            exit_code: 1,
            ..Default::default()
        };
        assert_eq!(print_help(&err_help), 1);
    }

    #[test]
    fn parses_isolate_no_schemata_and_full_graph_flags() {
        let defaults = parse_args_with_help(&[], "HELP");
        assert!(!defaults.isolate);
        assert!(!defaults.no_schemata);
        assert!(!defaults.full_graph);

        let isolated = parse_args_with_help(&["--isolate".to_string()], "HELP");
        assert!(isolated.isolate);
        assert!(!isolated.no_schemata);

        let disabled = parse_args_with_help(
            &["--no-schemata".to_string(), "--full-graph".to_string()],
            "HELP",
        );
        assert!(disabled.no_schemata);
        assert!(disabled.full_graph);
        assert!(!disabled.isolate);

        let help = help_text(&["node_modules"], &["tests"]);
        assert!(help.contains("--isolate"));
        assert!(help.contains("--no-schemata"));
        assert!(help.contains("--full-graph"));
    }

    #[test]
    fn prepare_coverage_passes_scoped_flag_for_targeted_runs() {
        struct ScopedRecorder(std::sync::Mutex<Vec<bool>>);
        impl DiscoverProvider for ScopedRecorder {
            fn language_of(&self, _: &Path) -> Option<&'static str> {
                None
            }
            fn is_test_filename(&self, _: &str) -> bool {
                false
            }
            fn skip_dirs(&self) -> &[&str] {
                &[]
            }
            fn test_dirs(&self) -> &[&str] {
                &[]
            }
        }
        impl EngineProvider for ScopedRecorder {
            fn sites_in_file(&self, _: &str, _: &Path, _: &Path, _: &str) -> Vec<Site> {
                Vec::new()
            }
            fn form_digests(&self, _: &str, _: &Path, _: &Path) -> HashMap<(String, String), String> {
                HashMap::new()
            }
            fn form_spans(&self, _: &str, _: &Path, _: &Path) -> crate::engine::FormSpanMap {
                HashMap::new()
            }
            fn test_plan(&self, root: &Path, _: &Path, _: &str, _: Option<&str>, _: Option<&str>, _: Option<&str>) -> (crate::runner::Command, PathBuf) {
                (crate::runner::Command::Argv(vec!["true".into()]), root.to_path_buf())
            }
        }
        impl CliProvider for ScopedRecorder {
            fn run_coverage(&self, _: &Path, _: &[PathBuf]) -> i32 {
                self.0.lock().unwrap().push(false);
                0
            }
            fn run_coverage_scoped(&self, _: &Path, _: &[PathBuf], scoped: bool) -> i32 {
                self.0.lock().unwrap().push(scoped);
                0
            }
            fn covered_lines(&self, _: &Path, _: &Path, _: &str) -> Option<HashSet<usize>> {
                None
            }
        }

        let root = std::env::temp_dir().join(format!("mutator_scoped_flag_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let rec = ScopedRecorder(std::sync::Mutex::new(Vec::new()));

        prepare_coverage(&Options::default(), &root, &[], &rec);
        prepare_coverage(&Options { changed: true, ..Default::default() }, &root, &[], &rec);
        prepare_coverage(&Options { changed_lines: true, ..Default::default() }, &root, &[], &rec);
        prepare_coverage(&Options { lines: Some(HashSet::from([1])), ..Default::default() }, &root, &[], &rec);
        prepare_coverage(&Options { positionals: vec!["src/a.rs".into()], ..Default::default() }, &root, &[], &rec);

        assert_eq!(*rec.0.lock().unwrap(), vec![false, true, true, true, true]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collect_batch_probe_targets_allows_default_js_runs_and_respects_no_schemata() {
        struct TsProv;
        impl DiscoverProvider for TsProv {
            fn language_of(&self, p: &Path) -> Option<&'static str> {
                (p.extension().and_then(|e| e.to_str()) == Some("ts")).then_some("typescript")
            }
            fn is_test_filename(&self, _: &str) -> bool {
                false
            }
            fn skip_dirs(&self) -> &[&str] {
                &["node_modules", "target"]
            }
            fn test_dirs(&self) -> &[&str] {
                &["tests"]
            }
        }
        impl EngineProvider for TsProv {
            fn sites_in_file(&self, _: &str, _: &Path, _: &Path, fk: &str) -> Vec<Site> {
                vec![Site {
                    file: fk.into(),
                    namespace: fk.into(),
                    form_id: "defn/f".into(),
                    name: "f".into(),
                    line: 1,
                    start: 0,
                    end: 1,
                    original: "+".into(),
                    mutant: "-".into(),
                    category: "arithmetic".into(),
                    mutation_id: format!("id_{fk}"),
                    anchor_line: 1,
                }]
            }
            fn form_digests(&self, _: &str, _: &Path, _: &Path) -> HashMap<(String, String), String> {
                HashMap::new()
            }
            fn form_spans(&self, _: &str, _: &Path, _: &Path) -> crate::engine::FormSpanMap {
                HashMap::new()
            }
            fn test_plan(&self, root: &Path, _: &Path, _: &str, _: Option<&str>, _: Option<&str>, _: Option<&str>) -> (crate::runner::Command, PathBuf) {
                (crate::runner::Command::Argv(vec!["true".into()]), root.to_path_buf())
            }
        }
        impl CliProvider for TsProv {
            fn run_coverage(&self, _: &Path, _: &[PathBuf]) -> i32 {
                0
            }
            fn covered_lines(&self, _: &Path, _: &Path, _: &str) -> Option<HashSet<usize>> {
                None
            }
        }

        let root = std::env::temp_dir().join(format!("mutator_batch_default_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let a = root.join("src").join("a.ts");
        let b = root.join("src").join("b.ts");
        std::fs::write(&a, "export const f = (x: number) => x + 1;\n").unwrap();
        std::fs::write(&b, "export const f = (x: number) => x + 2;\n").unwrap();
        let files = vec![a, b];

        let session = CacheSession::open(true, &root);
        let history_index = HistoryIndex::default();
        let empty_history = History::default();
        let mut manifests = ManifestStampCache::new();
        let mut kc = None;

        let default_opts = Options {
            no_coverage: true,
            ..Options::default()
        };
        let ctx_default = BatchScanCtx {
            options: &default_opts,
            root: &root,
            changed_lines: None,
            session: &session,
            history_index: &history_index,
            empty_history: &empty_history,
            provider: &TsProv,
        };
        let targets = collect_batch_probe_targets(&ctx_default, &mut manifests, &mut kc, &files);
        assert_eq!(targets.len(), 2);

        let no_schemata_opts = Options {
            no_coverage: true,
            no_schemata: true,
            ..Options::default()
        };
        let ctx_disabled = BatchScanCtx {
            options: &no_schemata_opts,
            ..ctx_default
        };
        assert!(collect_batch_probe_targets(&ctx_disabled, &mut manifests, &mut kc, &files).is_empty());

        let no_persist_opts = Options {
            no_coverage: true,
            no_persistent_runner: true,
            ..Options::default()
        };
        let ctx_no_persist = BatchScanCtx {
            options: &no_persist_opts,
            ..ctx_default
        };
        assert!(collect_batch_probe_targets(&ctx_no_persist, &mut manifests, &mut kc, &files).is_empty());

        // Non-schemata extension is skipped by build_single_batch_target.
        let txt = root.join("notes.txt");
        std::fs::write(&txt, "hi\n").unwrap();
        assert!(build_single_batch_target(&ctx_default, &mut manifests, &mut kc, &txt).is_none());

        // Override coverage command paths (success and nonzero failure).
        let ok_cmd = if cfg!(windows) { "exit /b 0" } else { "true" };
        let fail_cmd = if cfg!(windows) { "echo boom && exit /b 5" } else { "echo boom && exit 5" };
        assert_eq!(
            prepare_coverage(
                &Options { coverage_command: Some(ok_cmd.into()), ..Options::default() },
                &root,
                &[],
                &TsProv,
            ),
            0
        );
        assert_eq!(
            prepare_coverage(
                &Options { coverage_command: Some(fail_cmd.into()), ..Options::default() },
                &root,
                &[],
                &TsProv,
            ),
            5
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
