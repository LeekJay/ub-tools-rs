use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use ub_runtime::{
    ChangedLines, acquire_global_scan_slot, atomic_write, env_no_cache, git_changed_snapshot,
    git_show_files_batch,
};

use crate::contract;
use crate::deps::{self, DEFAULT_MAX_FANOUT};
use crate::discover::{RepoFile, classify_file, resolve_path, to_posix, walk_repo_files};
use crate::guard;
use crate::index::RepoIndex;
use crate::layers::{DEFAULT_LAYERS_FILENAME, generate_starter_layers, load_layers_config};
use crate::model::{CheckDirection, CheckReport, RunMode, Severity};
use crate::report::{format_json, format_stderr_verdict, format_text};

const HELP_TEXT: &str = "\
Usage:
  ub-check [options] [paths...]
  ub-check init-layers [--root <path>] [--output <path>] [--stdout] [--force]

Fast multi-language quality gate across three directions:
  guard     anti-slop, empty error handlers, suppressions, skipped/assertionless tests
  deps      prod-imports-test, layer boundaries (.ub-layers.json), cycles, fanout spikes
  contract  broken local imports, removed/arity-changed exports, deleted exported files

Modes:
  --changed, --incremental      Check only git-changed files/lines (default mode)
  --full                        Audit the entire repository (uses UBC1 cache)
  --base <ref>                  Git base ref for incremental mode (implies --changed)

Options:
  --only <list>                 Comma-separated directions: guard,deps,contract
  --root <path>                 Project root (default: current directory)
  --layers <path>               Explicit path to layers JSON config
  --strict                      Fail (exit 2) on warnings as well as errors
  --fail-fast                   Stop immediately after guard if guard finds errors
  --json                        Emit versioned v1 JSON report to stdout
  --no-cache                    Bypass and do not write UBC1 caches
  --max-fanout <n>              New module bucket limit before warning (default: 5)
  -h, --help                    Print this help and exit

Exit codes:
  0  check passed (or warnings only when --strict is unset)
  1  usage, git, or configuration error
  2  blocking quality-gate failure
";

const INIT_LAYERS_HELP: &str = "\
Usage: ub-check init-layers [options]

Scan repository imports and generate a starter .ub-layers.json rules file.

Options:
  --root <path>     Project root (default: current directory)
  --output <path>   Destination file (default: <root>/.ub-layers.json)
  --stdout          Print generated JSON to stdout instead of writing a file
  --force           Overwrite existing layers file
  -h, --help        Print this help and exit
";

#[derive(Debug, Clone)]
struct CliOptions {
    show_help: bool,
    mode_flag_incremental: bool,
    mode_flag_full: bool,
    base: Option<String>,
    directions: BTreeSet<CheckDirection>,
    root: PathBuf,
    layers_path: Option<PathBuf>,
    strict: bool,
    fail_fast: bool,
    json: bool,
    no_cache: bool,
    max_fanout: usize,
    positionals: Vec<PathBuf>,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            show_help: false,
            mode_flag_incremental: false,
            mode_flag_full: false,
            base: None,
            directions: CheckDirection::ALL.into_iter().collect(),
            root: PathBuf::from("."),
            layers_path: None,
            strict: false,
            fail_fast: false,
            json: false,
            no_cache: env_no_cache(),
            max_fanout: DEFAULT_MAX_FANOUT,
            positionals: Vec::new(),
        }
    }
}

fn next_arg<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_only_list(raw: &str, target: &mut BTreeSet<CheckDirection>) -> Result<(), String> {
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let dir = CheckDirection::parse(trimmed).ok_or_else(|| {
            format!("unknown direction `{trimmed}` (expected guard, deps, or contract)")
        })?;
        target.insert(dir);
    }
    Ok(())
}

fn apply_main_flag(
    arg: &str,
    args: &[String],
    i: &mut usize,
    opts: &mut CliOptions,
    only_override: &mut BTreeSet<CheckDirection>,
    saw_only: &mut bool,
) -> Result<bool, String> {
    match arg {
        "-h" | "--help" => {
            opts.show_help = true;
            return Ok(true);
        }
        "--changed" | "--incremental" => opts.mode_flag_incremental = true,
        "--full" => opts.mode_flag_full = true,
        "--strict" => opts.strict = true,
        "--fail-fast" => opts.fail_fast = true,
        "--json" => opts.json = true,
        "--no-cache" => opts.no_cache = true,
        "--base" => {
            opts.base = Some(next_arg(args, i, "--base")?.to_string());
            opts.mode_flag_incremental = true;
        }
        "--root" => opts.root = PathBuf::from(next_arg(args, i, "--root")?),
        "--layers" => opts.layers_path = Some(PathBuf::from(next_arg(args, i, "--layers")?)),
        "--only" => {
            *saw_only = true;
            parse_only_list(next_arg(args, i, "--only")?, only_override)?;
        }
        "--max-fanout" => {
            let val = next_arg(args, i, "--max-fanout")?;
            opts.max_fanout = val
                .parse::<usize>()
                .map_err(|_| format!("invalid --max-fanout value `{val}`"))?;
        }
        other if other.starts_with("--only=") => {
            *saw_only = true;
            parse_only_list(&other["--only=".len()..], only_override)?;
        }
        other if other.starts_with('-') => {
            return Err(format!("unknown option `{other}` (pass --help for usage)"));
        }
        path_arg => opts.positionals.push(PathBuf::from(path_arg)),
    }
    Ok(false)
}

fn parse_main_args(args: &[String]) -> Result<CliOptions, String> {
    let mut opts = CliOptions::default();
    let mut only_override = BTreeSet::new();
    let mut saw_only = false;
    let mut i = 0;

    while i < args.len() {
        if apply_main_flag(
            args[i].as_str(),
            args,
            &mut i,
            &mut opts,
            &mut only_override,
            &mut saw_only,
        )? {
            return Ok(opts);
        }
        i += 1;
    }

    if opts.mode_flag_full && opts.mode_flag_incremental {
        return Err("--full cannot be combined with --changed, --incremental, or --base".to_string());
    }
    if saw_only {
        if only_override.is_empty() {
            return Err("--only requires at least one direction (guard, deps, contract)".to_string());
        }
        opts.directions = only_override;
    }
    Ok(opts)
}

fn run_init_layers(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut root = PathBuf::from(".");
    let mut output: Option<PathBuf> = None;
    let mut to_stdout = false;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = write!(out, "{INIT_LAYERS_HELP}");
                return 0;
            }
            "--stdout" => to_stdout = true,
            "--force" => force = true,
            "--root" => match next_arg(args, &mut i, "--root") {
                Ok(v) => root = PathBuf::from(v),
                Err(msg) => {
                    let _ = writeln!(err, "[ub-check] ERROR (exit 1): {msg}");
                    return 1;
                }
            },
            "--output" => match next_arg(args, &mut i, "--output") {
                Ok(v) => output = Some(PathBuf::from(v)),
                Err(msg) => {
                    let _ = writeln!(err, "[ub-check] ERROR (exit 1): {msg}");
                    return 1;
                }
            },
            other => {
                let _ = writeln!(err, "[ub-check] ERROR (exit 1): unknown init-layers option `{other}`");
                return 1;
            }
        }
        i += 1;
    }

    let root_resolved = resolve_path(&root);
    let _slot = acquire_global_scan_slot().ok().flatten();
    let files = walk_repo_files(&root_resolved, &[]);
    let index = RepoIndex::build(&root_resolved, files, !env_no_cache());
    let cfg = generate_starter_layers(&index);
    let mut json = serde_json::to_string_pretty(&cfg).expect("serialize layers config");
    json.push('\n');

    if to_stdout {
        let _ = write!(out, "{json}");
        let _ = out.flush();
        return 0;
    }

    let dest = match output {
        Some(p) if p.is_absolute() => p,
        Some(p) => root_resolved.join(p),
        None => root_resolved.join(DEFAULT_LAYERS_FILENAME),
    };
    if dest.exists() && !force {
        let _ = writeln!(
            err,
            "[ub-check] ERROR (exit 1): {} already exists (pass --force or --stdout)",
            dest.display()
        );
        return 1;
    }
    if let Err(exc) = atomic_write(&dest, json.as_bytes()) {
        let _ = writeln!(
            err,
            "[ub-check] ERROR (exit 1): failed to write {}: {exc}",
            dest.display()
        );
        return 1;
    }
    let _ = writeln!(
        err,
        "[ub-check] PASS (exit 0): wrote starter layers config to {} ({} layers).",
        dest.display(),
        cfg.layers.len()
    );
    0
}

fn mark_direction(
    report: &mut CheckReport,
    dir: CheckDirection,
    files_scanned: usize,
    skipped_reason: Option<String>,
) {
    let entry = report
        .summary
        .by_direction
        .entry(dir.as_str().to_string())
        .or_default();
    entry.ran = skipped_reason.is_none();
    entry.skipped_reason = skipped_reason;
    entry.files_scanned = files_scanned;
}

fn matches_positionals(abs_path: &Path, pos_resolved: &[PathBuf]) -> bool {
    if pos_resolved.is_empty() {
        return true;
    }
    let resolved = resolve_path(abs_path);
    pos_resolved
        .iter()
        .any(|p| resolved == *p || resolved.starts_with(p))
}

fn fetch_base_contents_for_incremental(
    snap_repo_root: &Path,
    root_resolved: &Path,
    base: Option<&str>,
    unborn_head: bool,
    changed_pairs: &[(RepoFile, ChangedLines)],
    deleted_files: &[RepoFile],
    directions: &BTreeSet<CheckDirection>,
) -> HashMap<String, String> {
    if unborn_head {
        return HashMap::new();
    }
    let want_guard = directions.contains(&CheckDirection::Guard);
    let want_graph =
        directions.contains(&CheckDirection::Deps) || directions.contains(&CheckDirection::Contract);
    let want_contract = directions.contains(&CheckDirection::Contract);

    let mut local_to_repo: Vec<(String, String)> = Vec::new();
    let mut batch_keys: Vec<String> = Vec::new();

    for (rf, lines) in changed_pairs {
        if base.is_none() && matches!(lines, ChangedLines::All) {
            continue;
        }
        let need = (want_guard && (rf.is_test || rf.language == "rust"))
            || (want_graph && !rf.is_test);
        if !need {
            continue;
        }
        let abs = root_resolved.join(&rf.rel_posix);
        let repo_rel = abs
            .strip_prefix(snap_repo_root)
            .ok()
            .map(to_posix)
            .unwrap_or_else(|| rf.rel_posix.clone());
        local_to_repo.push((rf.rel_posix.clone(), repo_rel.clone()));
        batch_keys.push(repo_rel);
    }

    if want_contract {
        for rf in deleted_files {
            if rf.is_test {
                continue;
            }
            let abs = root_resolved.join(&rf.rel_posix);
            let repo_rel = abs
                .strip_prefix(snap_repo_root)
                .ok()
                .map(to_posix)
                .unwrap_or_else(|| rf.rel_posix.clone());
            local_to_repo.push((rf.rel_posix.clone(), repo_rel.clone()));
            batch_keys.push(repo_rel);
        }
    }

    if batch_keys.is_empty() {
        return HashMap::new();
    }

    let rev = base.unwrap_or("HEAD");
    let raw = git_show_files_batch(snap_repo_root, rev, &batch_keys);
    let mut mapped = HashMap::with_capacity(raw.len());
    for (local_rel, repo_rel) in local_to_repo {
        if let Some(content) = raw.get(&repo_rel) {
            mapped.insert(local_rel, content.clone());
        }
    }
    mapped
}

fn finish_and_emit(
    mut report: CheckReport,
    opts: &CliOptions,
    started: Instant,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let elapsed_ms = started.elapsed().as_millis();
    report.finalize(opts.strict, elapsed_ms);
    let exit_code = if report.summary.passed { 0 } else { 2 };

    let payload = if opts.json {
        format_json(&report)
    } else {
        format_text(&report)
    };
    let _ = write!(out, "{payload}");
    let _ = out.flush();

    let verdict = format_stderr_verdict(&report, exit_code);
    let _ = writeln!(err, "{verdict}");
    exit_code
}

fn run_incremental_mode(
    opts: &CliOptions,
    root_resolved: &Path,
    layers_cfg: Option<&crate::layers::LayersConfig>,
    started: Instant,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let snap = match git_changed_snapshot(root_resolved, opts.base.as_deref()) {
        Ok(s) => s,
        Err(exc) => {
            let _ = writeln!(err, "[ub-check] ERROR (exit 1): {}", exc.message);
            return 1;
        }
    };

    let pos_resolved: Vec<PathBuf> = opts
        .positionals
        .iter()
        .map(|p| {
            if p.is_absolute() {
                resolve_path(p)
            } else {
                resolve_path(&root_resolved.join(p))
            }
        })
        .collect();

    let changed_pairs: Vec<(RepoFile, ChangedLines)> = snap
        .changed
        .into_iter()
        .filter(|(p, _)| matches_positionals(p, &pos_resolved))
        .filter_map(|(p, lines)| classify_file(root_resolved, &p).map(|rf| (rf, lines)))
        .collect();

    let deleted_files: Vec<RepoFile> = snap
        .deleted
        .into_iter()
        .filter(|p| matches_positionals(p, &pos_resolved))
        .filter_map(|p| classify_file(root_resolved, &p))
        .collect();

    let base_contents = fetch_base_contents_for_incremental(
        &snap.repo_root,
        root_resolved,
        opts.base.as_deref(),
        snap.unborn_head,
        &changed_pairs,
        &deleted_files,
        &opts.directions,
    );

    let mut report = CheckReport::new(RunMode::Incremental {
        base: opts.base.clone(),
    });

    if opts.directions.contains(&CheckDirection::Guard) {
        let (findings, scanned) = guard::run_incremental(&changed_pairs, &base_contents);
        let guard_failed = findings.iter().any(|f| f.severity == Severity::Error);
        report.findings.extend(findings);
        mark_direction(&mut report, CheckDirection::Guard, scanned, None);

        if opts.fail_fast && guard_failed {
            for dir in [CheckDirection::Deps, CheckDirection::Contract] {
                if opts.directions.contains(&dir) {
                    mark_direction(
                        &mut report,
                        dir,
                        0,
                        Some("skipped by --fail-fast after guard error".to_string()),
                    );
                }
            }
            return finish_and_emit(report, opts, started, out, err);
        }
    }

    let need_deps = opts.directions.contains(&CheckDirection::Deps);
    let need_contract = opts.directions.contains(&CheckDirection::Contract);
    if need_deps || need_contract {
        if changed_pairs.is_empty() && deleted_files.is_empty() {
            if need_deps {
                mark_direction(&mut report, CheckDirection::Deps, 0, None);
            }
            if need_contract {
                mark_direction(&mut report, CheckDirection::Contract, 0, None);
            }
            return finish_and_emit(report, opts, started, out, err);
        }

        let _slot = acquire_global_scan_slot().ok().flatten();
        let all_files = walk_repo_files(root_resolved, &[]);
        let index = RepoIndex::build(root_resolved, all_files, !opts.no_cache);
        report.summary.cache_hits += index.cache_hits;
        report.summary.cache_misses += index.cache_misses;

        let changed_files: Vec<RepoFile> =
            changed_pairs.iter().map(|(rf, _)| rf.clone()).collect();
        if need_deps {
            let (findings, scanned) = deps::run_incremental(
                &index,
                &changed_files,
                &base_contents,
                layers_cfg,
                opts.max_fanout,
            );
            report.findings.extend(findings);
            mark_direction(&mut report, CheckDirection::Deps, scanned, None);
        }
        if need_contract {
            let (findings, scanned) = contract::run_incremental(
                root_resolved,
                &index,
                &changed_files,
                &deleted_files,
                &base_contents,
            );
            report.findings.extend(findings);
            mark_direction(&mut report, CheckDirection::Contract, scanned, None);
        }
    }

    finish_and_emit(report, opts, started, out, err)
}

fn run_full_mode(
    opts: &CliOptions,
    root_resolved: &Path,
    layers_cfg: Option<&crate::layers::LayersConfig>,
    started: Instant,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let _slot = acquire_global_scan_slot().ok().flatten();
    let files = walk_repo_files(root_resolved, &opts.positionals);
    let mut report = CheckReport::new(RunMode::Full);

    if opts.directions.contains(&CheckDirection::Guard) {
        let (findings, hits, misses) = guard::run_full(root_resolved, &files, !opts.no_cache);
        report.summary.cache_hits += hits;
        report.summary.cache_misses += misses;
        let guard_failed = findings.iter().any(|f| f.severity == Severity::Error);
        report.findings.extend(findings);
        mark_direction(&mut report, CheckDirection::Guard, files.len(), None);

        if opts.fail_fast && guard_failed {
            for dir in [CheckDirection::Deps, CheckDirection::Contract] {
                if opts.directions.contains(&dir) {
                    mark_direction(
                        &mut report,
                        dir,
                        0,
                        Some("skipped by --fail-fast after guard error".to_string()),
                    );
                }
            }
            return finish_and_emit(report, opts, started, out, err);
        }
    }

    let need_deps = opts.directions.contains(&CheckDirection::Deps);
    let need_contract = opts.directions.contains(&CheckDirection::Contract);
    if need_deps || need_contract {
        let index = RepoIndex::build(root_resolved, files, !opts.no_cache);
        report.summary.cache_hits += index.cache_hits;
        report.summary.cache_misses += index.cache_misses;
        if need_deps {
            let (findings, scanned) = deps::run_full(&index, layers_cfg);
            report.findings.extend(findings);
            mark_direction(&mut report, CheckDirection::Deps, scanned, None);
        }
        if need_contract {
            let (findings, scanned) = contract::run_full(&index);
            report.findings.extend(findings);
            mark_direction(&mut report, CheckDirection::Contract, scanned, None);
        }
    }

    finish_and_emit(report, opts, started, out, err)
}

pub fn run_with_io(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if args.first().is_some_and(|a| a == "init-layers") {
        return run_init_layers(&args[1..], out, err);
    }

    let opts = match parse_main_args(args) {
        Ok(o) => o,
        Err(msg) => {
            let _ = writeln!(err, "[ub-check] ERROR (exit 1): {msg}");
            return 1;
        }
    };
    if opts.show_help {
        let _ = write!(out, "{HELP_TEXT}");
        let _ = out.flush();
        return 0;
    }

    let started = Instant::now();
    let root_resolved = resolve_path(&opts.root);
    let layers_cfg = if opts.directions.contains(&CheckDirection::Deps) {
        match load_layers_config(&root_resolved, opts.layers_path.as_deref()) {
            Ok(cfg) => cfg,
            Err(msg) => {
                let _ = writeln!(err, "[ub-check] ERROR (exit 1): {msg}");
                return 1;
            }
        }
    } else {
        None
    };

    if opts.mode_flag_full {
        run_full_mode(&opts, &root_resolved, layers_cfg.as_ref(), started, out, err)
    } else {
        run_incremental_mode(&opts, &root_resolved, layers_cfg.as_ref(), started, out, err)
    }
}

pub fn run(args: &[String]) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    run_with_io(args, &mut stdout, &mut stderr)
}
