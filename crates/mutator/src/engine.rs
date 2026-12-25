//! Apply each selected mutant, run tests, and record the snapshot.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::killer_cache::{KillContext, KillerCache, RunnerKey, runner_fingerprint};
use crate::metrics::{load_history, source_key, write_results};
use crate::model::{FormResult, History, RunResult, ScanFileData, Site};
use crate::path_util::{resolve_path, to_posix};
use crate::report::format_scan;
use crate::runner::{
    Command, PersistentRunnerMode, Runner, SchemataMode, TestPlan, TestPlanRequest, TimeoutPolicy,
};
use crate::workers::{
    CheckpointSink, FileExecutionRequest, PlanExecutionOutcome, WorkerContext, execute_file_plan,
};

pub use crate::runner::{BaselineCache, BaselineEntry, BaselineKey};
use crate::sources::DiscoverProvider;

/// `(start_line, end_line, name, private)` span tuple for a form.
pub type FormSpan = (usize, usize, String, bool);
/// Map of `(namespace, form_id)` -> `FormSpan`.
pub type FormSpanMap = HashMap<(String, String), FormSpan>;

/// Span and digest provider backed by `crapper` + `sites` once linked.
pub trait EngineProvider: DiscoverProvider {
    fn sites_in_file(&self, source: &str, path: &Path, root: &Path, file_key: &str) -> Vec<Site>;
    fn form_digests(
        &self,
        source: &str,
        path: &Path,
        root: &Path,
    ) -> HashMap<(String, String), String>;
    fn form_spans(&self, source: &str, path: &Path, root: &Path) -> FormSpanMap;
    fn test_plan(
        &self,
        root: &Path,
        source: &Path,
        language: &str,
        override_cmd: Option<&str>,
        xcode_scheme: Option<&str>,
        xcode_destination: Option<&str>,
    ) -> (Command, PathBuf);
}

fn collect_backup_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_backup_files(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

/// Put back sources left mutated by an interrupted older run.
pub fn restore_backups(root: &Path) -> Vec<PathBuf> {
    let base = root.join("target").join("mutator-backup");
    let mut restored = Vec::new();
    if !base.is_dir() {
        return restored;
    }
    let mut backups = Vec::new();
    collect_backup_files(&base, &mut backups);
    backups.sort();
    for backup in backups {
        let Ok(relative) = backup.strip_prefix(&base) else {
            continue;
        };
        let target = root.join(relative);
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = std::fs::read(&backup)
            && std::fs::write(&target, bytes).is_ok()
        {
            let _ = std::fs::remove_file(&backup);
            restored.push(target);
        }
    }
    restored
}

/// Remove same-second `.pyc` cache files for `path` so Python sees mutated sources.
pub fn drop_bytecode(path: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return;
    };
    let cache = parent.join("__pycache__");
    if !cache.is_dir() {
        return;
    }
    let prefix = format!("{stem}.");
    if let Ok(entries) = std::fs::read_dir(cache) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with(&prefix) && s.ends_with(".pyc") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Save original bytes into `target/mutator-backup` if not already present.
pub fn backup(root: &Path, path: &Path, original: &[u8]) -> std::io::Result<PathBuf> {
    let resolved_path = resolve_path(path);
    let resolved_root = resolve_path(root);
    let relative = resolved_path
        .strip_prefix(&resolved_root)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let backup_path = root.join("target").join("mutator-backup").join(relative);
    if let Some(parent) = backup_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !backup_path.exists() {
        std::fs::write(&backup_path, original)?;
    }
    Ok(backup_path)
}

pub fn is_covered(site: &Site, lines: Option<&HashSet<usize>>, ignore_coverage: bool) -> bool {
    if ignore_coverage {
        return true;
    }
    let Some(lines) = lines else {
        return false;
    };
    lines.contains(&site.line) || lines.contains(&site.anchor_line)
}

pub fn coverage_map(
    found: &[Site],
    covered_lines: Option<&HashSet<usize>>,
    ignore_coverage: bool,
) -> HashMap<String, bool> {
    found
        .iter()
        .map(|site| {
            (
                site.mutation_id.clone(),
                is_covered(site, covered_lines, ignore_coverage),
            )
        })
        .collect()
}

pub fn select_sites(
    sites: &[Site],
    covered: &HashMap<String, bool>,
    history: &History,
    digests: &HashMap<(String, String), String>,
    mutate_all: bool,
    lines: Option<&HashSet<usize>>,
) -> Vec<Site> {
    let mut chosen = Vec::new();
    for site in sites {
        if !covered.get(&site.mutation_id).copied().unwrap_or(false) {
            continue;
        }
        if let Some(line_filter) = lines
            && !line_filter.contains(&site.line)
        {
            continue;
        }
        let key = (site.namespace.clone(), site.form_id.clone());
        let unchanged = history
            .forms
            .get(&key)
            .is_some_and(|prior| digests.get(&key) == Some(&prior.digest));
        if mutate_all || !unchanged {
            chosen.push(site.clone());
            continue;
        }
        if history.outcomes.get(&site.mutation_id).map(String::as_str) == Some("killed") {
            continue;
        }
        chosen.push(site.clone());
    }
    chosen
}

pub fn carry_forward(
    sites: &[Site],
    covered: &HashMap<String, bool>,
    history: &History,
    digests: &HashMap<(String, String), String>,
) -> HashMap<String, String> {
    let by_id: HashMap<&str, &Site> = sites.iter().map(|s| (s.mutation_id.as_str(), s)).collect();
    let mut carried = HashMap::new();
    for (mutation, status) in &history.outcomes {
        let Some(site) = by_id.get(mutation.as_str()) else {
            continue;
        };
        if !covered.get(&site.mutation_id).copied().unwrap_or(false) {
            continue;
        }
        let key = (site.namespace.clone(), site.form_id.clone());
        if history
            .forms
            .get(&key)
            .is_some_and(|prior| digests.get(&key) == Some(&prior.digest))
        {
            carried.insert(mutation.clone(), status.clone());
        }
    }
    carried
}

/// Inputs for summarizing per-form mutation outcomes.
pub struct FormSummaryInput<'a> {
    pub source: &'a str,
    pub path: &'a Path,
    pub root: &'a Path,
    pub file_key: &'a str,
    pub sites: &'a [Site],
    pub covered: &'a HashMap<String, bool>,
    pub outcomes: &'a HashMap<String, String>,
    pub lines: Option<&'a HashSet<usize>>,
}

/// How `build_forms` treats covered sites absent from `outcomes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnrecordedPolicy {
    CountAsSurvived,
    Omit,
}

struct FormParts<'a> {
    file_key: &'a str,
    sites: &'a [Site],
    covered: &'a HashMap<String, bool>,
    outcomes: &'a HashMap<String, String>,
    spans: &'a FormSpanMap,
    digests: &'a HashMap<(String, String), String>,
    policy: UnrecordedPolicy,
}

fn tally_form_sites(owned: &[&Site], parts: &FormParts<'_>) -> (usize, usize, usize, usize) {
    let (mut killed, mut survived, mut timeout, mut uncovered) = (0, 0, 0, 0);
    for site in owned {
        if !parts
            .covered
            .get(&site.mutation_id)
            .copied()
            .unwrap_or(false)
        {
            uncovered += 1;
            continue;
        }
        match parts.outcomes.get(&site.mutation_id).map(String::as_str) {
            Some("killed") => killed += 1,
            Some("survived") => survived += 1,
            Some("timeout") => timeout += 1,
            _ if parts.policy == UnrecordedPolicy::CountAsSurvived => survived += 1,
            _ => {}
        }
    }
    (killed, survived, timeout, uncovered)
}

fn build_forms_from_parts(parts: &FormParts<'_>) -> Vec<FormResult> {
    let mut grouped: HashMap<(String, String), Vec<&Site>> = HashMap::new();
    for site in parts.sites {
        grouped
            .entry((site.namespace.clone(), site.form_id.clone()))
            .or_default()
            .push(site);
    }

    let mut ordered: Vec<(&(String, String), &FormSpan)> = parts.spans.iter().collect();
    ordered.sort_by_key(|((_, _), (start, _, _, _))| *start);

    let mut forms = Vec::with_capacity(ordered.len());
    for (key, (start, end, name, private)) in ordered {
        let (namespace, form) = key;
        let owned = grouped.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let (killed, survived, timeout, uncovered) = tally_form_sites(owned, parts);
        forms.push(FormResult {
            id: form.clone(),
            namespace: namespace.clone(),
            name: name.clone(),
            private: *private,
            file: parts.file_key.to_string(),
            line: *start,
            end_line: *end,
            digest: parts.digests.get(key).cloned().unwrap_or_default(),
            killed,
            survived,
            timeout,
            uncovered,
            sites: owned.len(),
        });
    }
    forms
}

pub fn build_forms<E: EngineProvider>(
    input: &FormSummaryInput<'_>,
    provider: &E,
) -> Vec<FormResult> {
    let spans = provider.form_spans(input.source, input.path, input.root);
    let digests = provider.form_digests(input.source, input.path, input.root);
    let policy = if input.lines.is_none() {
        UnrecordedPolicy::CountAsSurvived
    } else {
        UnrecordedPolicy::Omit
    };
    build_forms_from_parts(&FormParts {
        file_key: input.file_key,
        sites: input.sites,
        covered: input.covered,
        outcomes: input.outcomes,
        spans: &spans,
        digests: &digests,
        policy,
    })
}

fn decode_utf8_file(path: &Path) -> Option<(Vec<u8>, String)> {
    let original = std::fs::read(path).ok()?;
    let source = String::from_utf8(original.clone()).ok()?;
    Some((original, source))
}

fn warn_uncovered(
    file_key: &str,
    found: &[Site],
    covered_lines: Option<&HashSet<usize>>,
    ignore_coverage: bool,
) {
    if covered_lines.is_some() || ignore_coverage || found.is_empty() {
        return;
    }
    eprintln!(
        "[mutator] WARN: no coverage data for {file_key} ({} sites marked uncovered; generate coverage or pass --no-coverage).",
        found.len()
    );
}

fn warn_many(file_key: &str, selected: &[Site], mutation_warning: i64) {
    if (selected.len() as i64) > mutation_warning {
        eprintln!(
            "[mutator] WARN: {} mutations selected in {file_key} (exceeds warning limit {mutation_warning}; use --lines to batch decision lines).",
            selected.len()
        );
    }
}

fn baseline_failure(file_key: &str, command_display: &str, tail: &str) -> RunResult {
    let mut message = format!("Baseline failed for {file_key}: {command_display}");
    if !tail.is_empty() {
        message.push('\n');
        message.push_str(tail);
    }
    RunResult {
        path: file_key.to_string(),
        baseline_failed: true,
        baseline_message: message,
        ..Default::default()
    }
}

fn statuses(
    found: &[Site],
    covered: &HashMap<String, bool>,
    outcomes: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for site in found {
        if !covered.get(&site.mutation_id).copied().unwrap_or(false) {
            out.insert(site.mutation_id.clone(), "uncovered".to_string());
        } else if let Some(status) = outcomes.get(&site.mutation_id) {
            out.insert(site.mutation_id.clone(), status.clone());
        }
    }
    out
}

/// Restore `path` if its on-disk bytes differ from `original`.
pub fn restore_if_dirty(path: &Path, original: &[u8]) {
    if std::fs::read(path).ok().as_deref() != Some(original) {
        let _ = std::fs::write(path, original);
    }
}

/// Options for running mutation testing on a single file.
pub struct MutateOptions<'a> {
    pub covered_lines: Option<&'a HashSet<usize>>,
    pub ignore_coverage: bool,
    pub mutate_all: bool,
    pub lines: Option<&'a HashSet<usize>>,
    pub test_command: Option<&'a str>,
    pub timeout_factor: f64,
    pub timeout_cap: Option<f64>,
    pub persistent_mode: PersistentRunnerMode,
    pub schemata_mode: SchemataMode,
    pub full_graph: bool,
    pub mutation_warning: i64,
    pub max_workers: Option<usize>,
    pub xcode_scheme: Option<&'a str>,
    pub xcode_destination: Option<&'a str>,
    pub no_metrics: bool,
}

struct CheckpointState {
    outcomes: HashMap<String, String>,
    dirty_count: usize,
    last_flush: Instant,
}

struct EdnCheckpointer<'a> {
    root: &'a Path,
    file_key: &'a str,
    sites: &'a [Site],
    covered: &'a HashMap<String, bool>,
    spans: &'a FormSpanMap,
    digests: &'a HashMap<(String, String), String>,
    state: Mutex<CheckpointState>,
    flush_lock: Mutex<()>,
}

impl<'a> EdnCheckpointer<'a> {
    fn new(
        root: &'a Path,
        file_key: &'a str,
        sites: &'a [Site],
        covered: &'a HashMap<String, bool>,
        spans: &'a FormSpanMap,
        digests: &'a HashMap<(String, String), String>,
        initial_outcomes: &HashMap<String, String>,
    ) -> Self {
        Self {
            root,
            file_key,
            sites,
            covered,
            spans,
            digests,
            state: Mutex::new(CheckpointState {
                outcomes: initial_outcomes.clone(),
                dirty_count: 0,
                last_flush: Instant::now(),
            }),
            flush_lock: Mutex::new(()),
        }
    }

    fn flush_monotonic(&self) {
        let Ok(_flush_guard) = self.flush_lock.try_lock() else {
            return;
        };
        let snapshot = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.dirty_count == 0 {
                return;
            }
            guard.dirty_count = 0;
            guard.last_flush = Instant::now();
            guard.outcomes.clone()
        };
        let forms = build_forms_from_parts(&FormParts {
            file_key: self.file_key,
            sites: self.sites,
            covered: self.covered,
            outcomes: &snapshot,
            spans: self.spans,
            digests: self.digests,
            policy: UnrecordedPolicy::Omit,
        });
        let _ = write_results(self.root, self.file_key, &forms, &snapshot);
    }
}

fn should_flush_checkpoint(dirty_count: usize, elapsed: Duration) -> bool {
    (dirty_count >= 10 && elapsed >= Duration::from_secs(2))
        || elapsed >= Duration::from_secs(10)
}

impl CheckpointSink for EdnCheckpointer<'_> {
    fn record_outcome(&self, mutation_id: &str, status: &str) {
        let should_flush = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .outcomes
                .insert(mutation_id.to_string(), status.to_string());
            guard.dirty_count += 1;
            should_flush_checkpoint(guard.dirty_count, guard.last_flush.elapsed())
        };
        if should_flush {
            self.flush_monotonic();
        }
    }
}

fn resolve_test_plan<E: EngineProvider>(
    provider: &E,
    root: &Path,
    source: &Path,
    language: &str,
    opts: &MutateOptions<'_>,
    importers: &HashSet<String>,
    allows_persistent: bool,
) -> TestPlan {
    let req = TestPlanRequest {
        root,
        source,
        language,
        override_cmd: opts.test_command,
        importers,
        persistent_mode: opts.persistent_mode,
        allows_persistent,
    };
    if let Some(plan) = crate::vitest::plan(&req, provider) {
        return plan;
    }
    let (command, cwd) = provider.test_plan(
        root,
        source,
        language,
        opts.test_command,
        opts.xcode_scheme,
        opts.xcode_destination,
    );
    if opts.test_command.is_none()
        && allows_persistent
        && opts.schemata_mode != SchemataMode::Disabled
    {
        if language == "python" && opts.persistent_mode == PersistentRunnerMode::Auto {
            return TestPlan::PythonPersistent { command, cwd };
        }
        if language == "rust" {
            return TestPlan::RustSchemata { command, cwd };
        }
    }
    TestPlan::subprocess(command, cwd)
}

/// Options for scanning mutation sites in a single file.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScanOptions<'a> {
    pub covered_lines: Option<&'a HashSet<usize>>,
    pub ignore_coverage: bool,
    pub lines: Option<&'a HashSet<usize>>,
    pub cached_sites: Option<&'a [Site]>,
}

/// Mutate one file with a preloaded prior snapshot `history` and optional pre-discovered `cached_sites`.
#[allow(clippy::too_many_arguments)]
pub fn mutate_file_cached_with_history<R: Runner + Sync, E: EngineProvider>(
    path: &Path,
    root: &Path,
    runner: &R,
    opts: &MutateOptions<'_>,
    baselines: &mut BaselineCache,
    history: &History,
    cached_sites: Option<&[Site]>,
    provider: &E,
) -> RunResult {
    mutate_file_impl(
        path,
        root,
        runner,
        opts,
        baselines,
        Some(history),
        cached_sites,
        None,
        None,
        provider,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn mutate_file_cached_with_context<R: Runner + Sync, E: EngineProvider>(
    path: &Path,
    root: &Path,
    runner: &R,
    opts: &MutateOptions<'_>,
    baselines: &mut BaselineCache,
    history: &History,
    cached_sites: Option<&[Site]>,
    ctx: &mut WorkerContext,
    killer_cache: Option<&mut KillerCache>,
    provider: &E,
) -> RunResult {
    mutate_file_impl(
        path,
        root,
        runner,
        opts,
        baselines,
        Some(history),
        cached_sites,
        Some(ctx),
        killer_cache,
        provider,
    )
}

/// Mutate one file with a preloaded prior snapshot `history`.
#[allow(clippy::too_many_arguments)]
pub fn mutate_file_with_history<R: Runner + Sync, E: EngineProvider>(
    path: &Path,
    root: &Path,
    runner: &R,
    opts: &MutateOptions<'_>,
    baselines: &mut BaselineCache,
    history: &History,
    provider: &E,
) -> RunResult {
    mutate_file_cached_with_history(path, root, runner, opts, baselines, history, None, provider)
}

/// Mutate one file and write its namespaces into `.metrics/mutate`.
pub fn mutate_file_with<R: Runner + Sync, E: EngineProvider>(
    path: &Path,
    root: &Path,
    runner: &R,
    opts: &MutateOptions<'_>,
    baselines: &mut BaselineCache,
    provider: &E,
) -> RunResult {
    mutate_file_impl(
        path, root, runner, opts, baselines, None, None, None, None, provider,
    )
}

struct MutableSource {
    root: PathBuf,
    path: PathBuf,
    file_key: String,
    language: &'static str,
    original: Vec<u8>,
    source: String,
}

fn load_mutable_source<E: EngineProvider>(
    path: &Path,
    root: &Path,
    provider: &E,
) -> Result<MutableSource, Box<RunResult>> {
    let root = resolve_path(root);
    let path = resolve_path(path);
    let Ok(file_key) = source_key(&path, &root) else {
        return Err(Box::new(RunResult {
            path: to_posix(&path),
            skipped: "outside project root".to_string(),
            ..Default::default()
        }));
    };
    let Some(language) = provider.language_of(&path) else {
        return Err(Box::new(RunResult {
            path: file_key,
            skipped: "unsupported file".to_string(),
            ..Default::default()
        }));
    };
    let Some((original, source)) = decode_utf8_file(&path) else {
        return Err(Box::new(RunResult {
            path: file_key,
            skipped: "file is not UTF-8".to_string(),
            ..Default::default()
        }));
    };
    Ok(MutableSource {
        root,
        path,
        file_key,
        language,
        original,
        source,
    })
}

struct SelectedExecutionContext<'a> {
    loaded: &'a MutableSource,
    found: &'a [Site],
    covered: &'a HashMap<String, bool>,
    spans: &'a FormSpanMap,
    digests: &'a HashMap<(String, String), String>,
    selected: &'a [Site],
}

fn can_skip_import_graph_for_schemata(
    opts: &MutateOptions<'_>,
    language: &str,
    allows_persistent: bool,
) -> bool {
    opts.schemata_mode != SchemataMode::Disabled
        && opts.persistent_mode != PersistentRunnerMode::Disabled
        && allows_persistent
        && crate::schemata::supports_language(language)
        && opts
            .test_command
            .is_some_and(crate::vitest::override_has_explicit_vitest_filters)
}

fn map_plan_execution_outcome(
    outcome: PlanExecutionOutcome,
    file_key: &str,
    outcomes: &mut HashMap<String, String>,
) -> Result<HashMap<String, String>, Box<RunResult>> {
    match outcome {
        PlanExecutionOutcome::Completed {
            outcomes: executed_outcomes,
            killers,
        } => {
            outcomes.extend(executed_outcomes);
            Ok(killers)
        }
        PlanExecutionOutcome::BaselineFailed {
            command_display,
            output_tail,
        } => Err(Box::new(baseline_failure(
            file_key,
            &command_display,
            &output_tail,
        ))),
        PlanExecutionOutcome::TimeoutCapTooLow { message } => {
            eprintln!("[mutator] FAIL: {message}");
            Err(Box::new(RunResult {
                path: file_key.to_string(),
                baseline_failed: true,
                baseline_message: message,
                ..Default::default()
            }))
        }
        PlanExecutionOutcome::OverlayError(err) => Err(Box::new(RunResult {
            path: file_key.to_string(),
            baseline_failed: true,
            baseline_message: format!("Worker overlay error: {err}"),
            ..Default::default()
        })),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_selected_sites<R: Runner + Sync, E: EngineProvider>(
    exec: &SelectedExecutionContext<'_>,
    runner: &R,
    opts: &MutateOptions<'_>,
    baselines: &mut BaselineCache,
    worker_ctx: Option<&mut WorkerContext>,
    provider: &E,
    outcomes: &mut HashMap<String, String>,
) -> Result<HashMap<String, String>, Box<RunResult>> {
    if exec.selected.is_empty() {
        return Ok(HashMap::new());
    }
    let mut owned_ctx;
    let ctx_ref = match worker_ctx {
        Some(ctx) => ctx,
        None => {
            owned_ctx = WorkerContext::new();
            &mut owned_ctx
        }
    };
    let skip_graph = can_skip_import_graph_for_schemata(
        opts,
        exec.loaded.language,
        runner.allows_persistent_sessions(),
    );
    let importers_depth = if skip_graph {
        HashMap::new()
    } else {
        ctx_ref.importers_with_depth(&exec.loaded.root, &exec.loaded.file_key)
    };
    let importers: HashSet<String> = importers_depth.keys().cloned().collect();
    let plan = resolve_test_plan(
        provider,
        &exec.loaded.root,
        &exec.loaded.path,
        exec.loaded.language,
        opts,
        &importers,
        runner.allows_persistent_sessions(),
    );
    let pkg_dir = crate::runner::nearest(&exec.loaded.path, "package.json", &exec.loaded.root)
        .unwrap_or_else(|| exec.loaded.root.clone());
    let tiered_specs = (!importers_depth.is_empty()).then(|| {
        crate::routing::partition_tiered_specs(
            &exec.loaded.file_key,
            &importers_depth,
            &exec.loaded.root,
            &pkg_dir,
            provider,
        )
    });
    let checkpointer = (!opts.no_metrics).then(|| {
        EdnCheckpointer::new(
            &exec.loaded.root,
            &exec.loaded.file_key,
            exec.found,
            exec.covered,
            exec.spans,
            exec.digests,
            outcomes,
        )
    });
    let exec_req = FileExecutionRequest {
        root: &exec.loaded.root,
        source: &exec.loaded.path,
        file_key: &exec.loaded.file_key,
        language: exec.loaded.language,
        original: &exec.loaded.original,
        selected: exec.selected,
        plan: &plan,
        importers: &importers,
        tiered_specs,
        full_graph: opts.full_graph,
        timeout_policy: TimeoutPolicy {
            factor: opts.timeout_factor,
            max_seconds: opts.timeout_cap,
        },
        max_workers: opts.max_workers,
        schemata_mode: opts.schemata_mode,
        checkpoint: checkpointer.as_ref().map(|c| c as &dyn CheckpointSink),
    };
    let outcome = execute_file_plan(&exec_req, runner, baselines, ctx_ref);
    map_plan_execution_outcome(outcome, &exec.loaded.file_key, outcomes)
}

fn count_executed_outcomes(
    selected: &[Site],
    outcomes: &HashMap<String, String>,
) -> (usize, usize, usize) {
    let mut killed = 0usize;
    let mut survived = 0usize;
    let mut timeout = 0usize;
    for site in selected {
        match outcomes.get(&site.mutation_id).map(String::as_str) {
            Some("killed") => killed += 1,
            Some("survived") => survived += 1,
            Some("timeout") => timeout += 1,
            _ => {}
        }
    }
    (killed, survived, timeout)
}

fn persist_file_metrics(
    no_metrics: bool,
    root: &Path,
    file_key: &str,
    forms: &[FormResult],
    outcomes: &HashMap<String, String>,
) -> Result<Vec<String>, Box<RunResult>> {
    if no_metrics {
        return Ok(Vec::new());
    }
    match write_results(root, file_key, forms, outcomes) {
        Ok(paths) => Ok(paths.into_iter().map(|p| to_posix(&p)).collect()),
        Err(err) => Err(Box::new(RunResult {
            path: file_key.to_string(),
            baseline_failed: true,
            baseline_message: format!("Failed to write metrics: {err}"),
            ..Default::default()
        })),
    }
}

fn resolve_found_sites<E: EngineProvider>(
    loaded: &MutableSource,
    cached_sites: Option<&[Site]>,
    provider: &E,
) -> Vec<Site> {
    match cached_sites {
        Some(sites) => sites.to_vec(),
        None => provider.sites_in_file(&loaded.source, &loaded.path, &loaded.root, &loaded.file_key),
    }
}

fn resolve_file_history<'a>(
    loaded: &MutableSource,
    preloaded_history: Option<&'a History>,
    owned_slot: &'a mut Option<History>,
) -> &'a History {
    match preloaded_history {
        Some(h) => h,
        None => owned_slot.insert(load_history(&loaded.root, &loaded.file_key)),
    }
}

struct PreparedKillerState {
    runner_fp: String,
    tree_fp: Option<String>,
}

struct KillerRecordCtx<'a> {
    loaded: &'a MutableSource,
    digests: &'a HashMap<(String, String), String>,
    remaining: &'a [Site],
    outcomes: &'a HashMap<String, String>,
    killers: &'a HashMap<String, String>,
}

fn record_killer_cache_results<E: EngineProvider>(
    killer_cache: Option<&mut KillerCache>,
    killer_state: Option<PreparedKillerState>,
    rctx: &KillerRecordCtx<'_>,
    provider: &E,
) {
    let (Some(cache), Some(mut state)) = (killer_cache, killer_state) else {
        return;
    };
    if state.tree_fp.is_none()
        && KillerCache::needs_tree_fp_for_record(
            &rctx.loaded.root,
            rctx.remaining,
            rctx.outcomes,
            rctx.killers,
        )
    {
        state.tree_fp = cache.current_tree_fingerprint(
            &rctx.loaded.root,
            &rctx.loaded.path,
            &rctx.loaded.source,
            provider,
        );
    }
    let kctx = KillContext {
        file_key: &rctx.loaded.file_key,
        runner_fp: &state.runner_fp,
        digests: rctx.digests,
        test_tree_fp: state.tree_fp.as_deref(),
        killers: Some(rctx.killers),
    };
    cache.record_kills(&rctx.loaded.root, &kctx, rctx.remaining, rctx.outcomes);
}

fn apply_killer_cache<E: EngineProvider>(
    loaded: &MutableSource,
    opts: &MutateOptions<'_>,
    digests: &HashMap<(String, String), String>,
    selected: Vec<Site>,
    outcomes: &mut HashMap<String, String>,
    killer_cache: Option<&mut KillerCache>,
    provider: &E,
) -> (Vec<Site>, Option<PreparedKillerState>) {
    if opts.mutate_all {
        return (selected, None);
    }
    let Some(cache) = killer_cache else {
        return (selected, None);
    };
    let runner_fp = runner_fingerprint(&RunnerKey {
        language: loaded.language,
        test_command: opts.test_command,
        xcode_scheme: opts.xcode_scheme,
        xcode_destination: opts.xcode_destination,
    });
    let tree_fp = cache
        .file_needs_tree_fingerprint(&loaded.file_key)
        .then(|| cache.current_tree_fingerprint(&loaded.root, &loaded.path, &loaded.source, provider))
        .flatten();
    let kctx = KillContext {
        file_key: &loaded.file_key,
        runner_fp: &runner_fp,
        digests,
        test_tree_fp: tree_fp.as_deref(),
        killers: None,
    };
    let (remaining, skipped) = cache.partition_cached_kills(&loaded.root, &selected, &kctx);
    for mutation_id in skipped {
        outcomes.insert(mutation_id, "killed".to_string());
    }
    (remaining, Some(PreparedKillerState { runner_fp, tree_fp }))
}

#[allow(clippy::too_many_arguments)]
fn mutate_file_impl<R: Runner + Sync, E: EngineProvider>(
    path: &Path,
    root: &Path,
    runner: &R,
    opts: &MutateOptions<'_>,
    baselines: &mut BaselineCache,
    preloaded_history: Option<&History>,
    cached_sites: Option<&[Site]>,
    worker_ctx: Option<&mut WorkerContext>,
    mut killer_cache: Option<&mut KillerCache>,
    provider: &E,
) -> RunResult {
    let loaded = match load_mutable_source(path, root, provider) {
        Ok(src) => src,
        Err(early) => return *early,
    };

    let found = resolve_found_sites(&loaded, cached_sites, provider);
    let covered = coverage_map(&found, opts.covered_lines, opts.ignore_coverage);
    warn_uncovered(&loaded.file_key, &found, opts.covered_lines, opts.ignore_coverage);

    let mut owned_history = None;
    let history = resolve_file_history(&loaded, preloaded_history, &mut owned_history);
    let digests = provider.form_digests(&loaded.source, &loaded.path, &loaded.root);
    let spans = provider.form_spans(&loaded.source, &loaded.path, &loaded.root);
    let selected = select_sites(&found, &covered, history, &digests, opts.mutate_all, opts.lines);
    let mut outcomes = carry_forward(&found, &covered, history, &digests);
    let (remaining, killer_state) = apply_killer_cache(
        &loaded,
        opts,
        &digests,
        selected,
        &mut outcomes,
        killer_cache.as_deref_mut(),
        provider,
    );
    warn_many(&loaded.file_key, &remaining, opts.mutation_warning);

    let exec_ctx = SelectedExecutionContext {
        loaded: &loaded,
        found: &found,
        covered: &covered,
        spans: &spans,
        digests: &digests,
        selected: &remaining,
    };
    let killers = match execute_selected_sites(
        &exec_ctx,
        runner,
        opts,
        baselines,
        worker_ctx,
        provider,
        &mut outcomes,
    ) {
        Ok(k) => k,
        Err(early) => return *early,
    };

    let (executed_killed, executed_survived, executed_timeout) =
        count_executed_outcomes(&remaining, &outcomes);
    let policy = if opts.lines.is_none() {
        UnrecordedPolicy::CountAsSurvived
    } else {
        UnrecordedPolicy::Omit
    };
    let forms = build_forms_from_parts(&FormParts {
        file_key: &loaded.file_key,
        sites: &found,
        covered: &covered,
        outcomes: &outcomes,
        spans: &spans,
        digests: &digests,
        policy,
    });
    let written = match persist_file_metrics(opts.no_metrics, &loaded.root, &loaded.file_key, &forms, &outcomes) {
        Ok(paths) => paths,
        Err(early) => return *early,
    };
    record_killer_cache_results(
        killer_cache,
        killer_state,
        &KillerRecordCtx {
            loaded: &loaded,
            digests: &digests,
            remaining: &remaining,
            outcomes: &outcomes,
            killers: &killers,
        },
        provider,
    );
    restore_if_dirty(&loaded.path, &loaded.original);

    RunResult {
        path: loaded.file_key,
        forms,
        written,
        statuses: statuses(&found, &covered, &outcomes),
        executed_killed,
        executed_survived,
        executed_timeout,
        sites: found,
        ..Default::default()
    }
}

fn read_utf8_source(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

/// Inventory mutation sites returning structured `ScanFileData` and using `opts.cached_sites` when valid.
///
/// On a cache hit with empty prior form history, avoids reading source bytes from disk.
pub fn scan_file_cached_with_history<E: EngineProvider>(
    path: &Path,
    root: &Path,
    opts: &ScanOptions<'_>,
    history: &History,
    provider: &E,
) -> Result<ScanFileData, String> {
    scan_file_core(
        path,
        root,
        opts,
        Some(history),
        true,
        provider,
        read_utf8_source,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn scan_file_resolved_with_history<E: EngineProvider>(
    resolved_path: &Path,
    resolved_root: &Path,
    file_key: &str,
    opts: &ScanOptions<'_>,
    history: &History,
    provider: &E,
) -> Result<ScanFileData, String> {
    scan_file_resolved_core(
        resolved_path,
        resolved_root,
        file_key.to_string(),
        opts,
        Some(history),
        true,
        provider,
        read_utf8_source,
    )
}

/// Inventory mutation sites with a preloaded prior snapshot `history`.
pub fn scan_file_with_history<E: EngineProvider>(
    path: &Path,
    root: &Path,
    covered_lines: Option<&HashSet<usize>>,
    ignore_coverage: bool,
    lines: Option<&HashSet<usize>>,
    history: &History,
    provider: &E,
) -> Result<String, String> {
    let opts = ScanOptions {
        covered_lines,
        ignore_coverage,
        lines,
        cached_sites: None,
    };
    let data = scan_file_core(
        path,
        root,
        &opts,
        Some(history),
        false,
        provider,
        read_utf8_source,
    )?;
    Ok(format_scan(
        &data.file,
        &data.sites,
        &data.changed,
        data.covered.as_ref(),
    ))
}

/// Inventory mutation sites without running tests or writing metrics.
pub fn scan_file_with<E: EngineProvider>(
    path: &Path,
    root: &Path,
    covered_lines: Option<&HashSet<usize>>,
    ignore_coverage: bool,
    lines: Option<&HashSet<usize>>,
    provider: &E,
) -> Result<String, String> {
    let opts = ScanOptions {
        covered_lines,
        ignore_coverage,
        lines,
        cached_sites: None,
    };
    let data = scan_file_core(path, root, &opts, None, false, provider, read_utf8_source)?;
    Ok(format_scan(
        &data.file,
        &data.sites,
        &data.changed,
        data.covered.as_ref(),
    ))
}

fn scan_file_core<E: EngineProvider, F>(
    path: &Path,
    root: &Path,
    opts: &ScanOptions<'_>,
    preloaded_history: Option<&History>,
    track_discovered: bool,
    provider: &E,
    read_source: F,
) -> Result<ScanFileData, String>
where
    F: Fn(&Path) -> Result<String, String>,
{
    let root = resolve_path(root);
    let path = resolve_path(path);
    let file_key = source_key(&path, &root)?;
    scan_file_resolved_core(
        &path,
        &root,
        file_key,
        opts,
        preloaded_history,
        track_discovered,
        provider,
        read_source,
    )
}

#[allow(clippy::too_many_arguments)]
fn scan_file_resolved_core<E: EngineProvider, F>(
    path: &Path,
    root: &Path,
    file_key: String,
    opts: &ScanOptions<'_>,
    preloaded_history: Option<&History>,
    track_discovered: bool,
    provider: &E,
    read_source: F,
) -> Result<ScanFileData, String>
where
    F: Fn(&Path) -> Result<String, String>,
{
    let owned_history;
    let history = match preloaded_history {
        Some(h) => h,
        None => {
            owned_history = load_history(root, &file_key);
            &owned_history
        }
    };

    let mut source_opt: Option<String> = None;
    let (mut found, discovered_sites) = match opts.cached_sites {
        Some(cached) => (cached.to_vec(), None),
        None => {
            let source = read_source(path)?;
            let unfiltered = provider.sites_in_file(&source, path, root, &file_key);
            let discovered = if track_discovered {
                Some(unfiltered.clone())
            } else {
                None
            };
            source_opt = Some(source);
            (unfiltered, discovered)
        }
    };

    if let Some(line_filter) = opts.lines {
        found.retain(|s| line_filter.contains(&s.line));
    }

    let covered = if !opts.ignore_coverage {
        Some(coverage_map(&found, opts.covered_lines, false))
    } else {
        None
    };

    let mut changed = HashSet::new();
    let skip_changed_for_lines = opts.lines.is_some() && found.is_empty();
    if !history.forms.is_empty() && !skip_changed_for_lines {
        let source = match source_opt {
            Some(s) => s,
            None => read_source(path)?,
        };
        let digests = provider.form_digests(&source, path, root);
        let active_forms: Option<HashSet<(&str, &str)>> = opts.lines.map(|_| {
            found
                .iter()
                .map(|s| (s.namespace.as_str(), s.form_id.as_str()))
                .collect()
        });
        for (key, digest) in &digests {
            if let Some(ref active) = active_forms
                && !active.contains(&(key.0.as_str(), key.1.as_str()))
            {
                continue;
            }
            let same = history
                .forms
                .get(key)
                .is_some_and(|prior| &prior.digest == digest);
            if !same {
                changed.insert(key.clone());
            }
        }
    }

    Ok(ScanFileData {
        file: file_key,
        sites: found,
        changed,
        covered,
        discovered_sites,
    })
}

/// Ordered keys helper used by tests and diagnostics.
pub fn sorted_outcome_keys(outcomes: &HashMap<String, String>) -> BTreeMap<&str, &str> {
    outcomes
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_backups_and_bytecode_cleanup() {
        let root = std::env::temp_dir().join(format!("mutator_eng_{}", uuid::Uuid::new_v4()));
        let backup_file = root
            .join("target")
            .join("mutator-backup")
            .join("a")
            .join("b")
            .join("demo.py");
        std::fs::create_dir_all(backup_file.parent().unwrap()).unwrap();
        std::fs::write(&backup_file, b"original\n").unwrap();
        let restored = restore_backups(&root);
        assert_eq!(restored, vec![root.join("a").join("b").join("demo.py")]);
        assert_eq!(
            std::fs::read(root.join("a").join("b").join("demo.py")).unwrap(),
            b"original\n"
        );

        let src = root.join("src").join("demo.py");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, b"one").unwrap();
        let saved = backup(&root, &src, b"one").unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), b"one");
        assert_eq!(
            std::fs::read(backup(&root, &src, b"two").unwrap()).unwrap(),
            b"one"
        );

        let cache = src.parent().unwrap().join("__pycache__");
        std::fs::create_dir_all(&cache).unwrap();
        let pyc = cache.join("demo.cpython-314.pyc");
        std::fs::write(&pyc, b"pyc").unwrap();
        drop_bytecode(&src);
        assert!(!pyc.exists());

        std::fs::write(&src, b"dirty").unwrap();
        restore_if_dirty(&src, b"clean");
        assert_eq!(std::fs::read(&src).unwrap(), b"clean");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_skips_form_digests_without_prior_history() {
        use std::cell::Cell;
        struct CountingProvider(Cell<usize>);
        impl DiscoverProvider for CountingProvider {
            fn language_of(&self, _path: &Path) -> Option<&'static str> {
                Some("python")
            }
            fn is_test_filename(&self, _name: &str) -> bool {
                false
            }
            fn skip_dirs(&self) -> &[&str] {
                &[]
            }
            fn test_dirs(&self) -> &[&str] {
                &[]
            }
        }
        impl EngineProvider for CountingProvider {
            fn sites_in_file(
                &self,
                _source: &str,
                _path: &Path,
                _root: &Path,
                _file_key: &str,
            ) -> Vec<Site> {
                Vec::new()
            }
            fn form_digests(
                &self,
                _source: &str,
                _path: &Path,
                _root: &Path,
            ) -> HashMap<(String, String), String> {
                self.0.set(self.0.get() + 1);
                HashMap::new()
            }
            fn form_spans(&self, _source: &str, _path: &Path, _root: &Path) -> FormSpanMap {
                HashMap::new()
            }
            fn test_plan(
                &self,
                _root: &Path,
                _source: &Path,
                _language: &str,
                _override_cmd: Option<&str>,
                _xcode_scheme: Option<&str>,
                _xcode_destination: Option<&str>,
            ) -> (Command, PathBuf) {
                (Command::Argv(vec!["true".into()]), PathBuf::from("."))
            }
        }

        let root = std::env::temp_dir().join(format!("mutator_scan_skip_{}", uuid::Uuid::new_v4()));
        let file = root.join("src").join("demo.py");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "x = 1\n").unwrap();
        let prov = CountingProvider(Cell::new(0));
        let out =
            scan_file_with_history(&file, &root, None, true, None, &History::default(), &prov)
                .unwrap();
        assert!(out.contains("0 mutation sites"));
        assert_eq!(prov.0.get(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_cached_skips_read_and_sites_when_history_empty_and_filters_lines() {
        use crate::model::PriorForm;
        use crate::runner::Runner;
        use std::cell::Cell;

        struct SpyProvider {
            sites_calls: Cell<usize>,
            digest_calls: Cell<usize>,
            span_calls: Cell<usize>,
        }
        impl DiscoverProvider for SpyProvider {
            fn language_of(&self, _path: &Path) -> Option<&'static str> {
                Some("python")
            }
            fn is_test_filename(&self, _name: &str) -> bool {
                false
            }
            fn skip_dirs(&self) -> &[&str] {
                &[]
            }
            fn test_dirs(&self) -> &[&str] {
                &[]
            }
        }
        impl EngineProvider for SpyProvider {
            fn sites_in_file(
                &self,
                _source: &str,
                _path: &Path,
                _root: &Path,
                file_key: &str,
            ) -> Vec<Site> {
                self.sites_calls.set(self.sites_calls.get() + 1);
                vec![
                    Site {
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
                        mutation_id: "m1".to_string(),
                        anchor_line: 2,
                    },
                    Site {
                        file: file_key.to_string(),
                        namespace: "demo".to_string(),
                        form_id: "defn/f".to_string(),
                        name: "f".to_string(),
                        line: 3,
                        start: 20,
                        end: 21,
                        original: "+".to_string(),
                        mutant: "-".to_string(),
                        category: "arithmetic".to_string(),
                        mutation_id: "m2".to_string(),
                        anchor_line: 3,
                    },
                ]
            }
            fn form_digests(
                &self,
                _source: &str,
                _path: &Path,
                _root: &Path,
            ) -> HashMap<(String, String), String> {
                self.digest_calls.set(self.digest_calls.get() + 1);
                HashMap::from([(("demo".into(), "defn/f".into()), "new_hash".into())])
            }
            fn form_spans(&self, _source: &str, _path: &Path, _root: &Path) -> FormSpanMap {
                self.span_calls.set(self.span_calls.get() + 1);
                HashMap::from([(("demo".into(), "defn/f".into()), (1, 3, "f".into(), false))])
            }
            fn test_plan(
                &self,
                root: &Path,
                _source: &Path,
                _language: &str,
                _override_cmd: Option<&str>,
                _xcode_scheme: Option<&str>,
                _xcode_destination: Option<&str>,
            ) -> (Command, PathBuf) {
                (Command::Argv(vec!["true".into()]), root.to_path_buf())
            }
        }
        struct NoopRunner;
        impl Runner for NoopRunner {
            fn is_verbose(&self) -> bool {
                false
            }
            fn run(
                &self,
                _command: &Command,
                _cwd: &Path,
                _timeout: Option<f64>,
            ) -> crate::runner::CommandResult {
                crate::runner::CommandResult {
                    code: 0,
                    output: String::new(),
                    timed_out: false,
                    seconds: 0.01,
                }
            }
        }

        let root =
            std::env::temp_dir().join(format!("mutator_cached_eng_{}", uuid::Uuid::new_v4()));
        let file = root.join("src").join("demo.py");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "def f(x):\n    if x > 0:\n        return x + 1\n").unwrap();

        let prov = SpyProvider {
            sites_calls: Cell::new(0),
            digest_calls: Cell::new(0),
            span_calls: Cell::new(0),
        };
        let empty_hist = History::default();

        // 1. Cache miss: reads source once, runs sites_in_file once, returns unfiltered discovered_sites.
        let read_calls = Cell::new(0usize);
        let line_filter = HashSet::from([2usize]);
        let miss = scan_file_core(
            &file,
            &root,
            &ScanOptions {
                covered_lines: None,
                ignore_coverage: true,
                lines: Some(&line_filter),
                cached_sites: None,
            },
            Some(&empty_hist),
            true,
            &prov,
            |p| {
                read_calls.set(read_calls.get() + 1);
                read_utf8_source(p)
            },
        )
        .unwrap();
        assert_eq!(read_calls.get(), 1);
        assert_eq!(prov.sites_calls.get(), 1);
        assert_eq!(prov.digest_calls.get(), 0);
        assert_eq!(miss.sites.len(), 1);
        assert_eq!(miss.sites[0].line, 2);
        let cached = miss.discovered_sites.unwrap();
        assert_eq!(cached.len(), 2);

        // 2. Cache hit + empty history: skips BOTH fs::read and sites_in_file, still applies line filter!
        let hit_no_hist = scan_file_core(
            &file,
            &root,
            &ScanOptions {
                covered_lines: None,
                ignore_coverage: true,
                lines: Some(&line_filter),
                cached_sites: Some(&cached),
            },
            Some(&empty_hist),
            true,
            &prov,
            |_| panic!("fs::read must be skipped on cache hit with empty history"),
        )
        .unwrap();
        assert_eq!(prov.sites_calls.get(), 1);
        assert_eq!(prov.digest_calls.get(), 0);
        assert!(hit_no_hist.discovered_sites.is_none());
        assert_eq!(hit_no_hist.sites, miss.sites);

        // 3. Cache hit + non-empty history: skips sites_in_file, reads source ONLY for form_digests.
        let mut prior = History::default();
        prior.forms.insert(
            ("demo".into(), "defn/f".into()),
            PriorForm {
                namespace: "demo".into(),
                id: "defn/f".into(),
                digest: "old_hash".into(),
                file: "src/demo.py".into(),
            },
        );
        let read_for_hist = Cell::new(0usize);
        let hit_with_hist = scan_file_core(
            &file,
            &root,
            &ScanOptions {
                covered_lines: None,
                ignore_coverage: true,
                lines: None,
                cached_sites: Some(&cached),
            },
            Some(&prior),
            true,
            &prov,
            |p| {
                read_for_hist.set(read_for_hist.get() + 1);
                read_utf8_source(p)
            },
        )
        .unwrap();
        assert_eq!(read_for_hist.get(), 1);
        assert_eq!(prov.sites_calls.get(), 1);
        assert_eq!(prov.digest_calls.get(), 1);
        assert_eq!(
            hit_with_hist.changed,
            HashSet::from([("demo".to_string(), "defn/f".to_string())])
        );
        assert_eq!(hit_with_hist.sites.len(), 2);

        // 4. Mutate cached variant skips sites_in_file when cached_sites is provided.
        let mut baselines = BaselineCache::new();
        let mutate_opts = MutateOptions {
            covered_lines: None,
            ignore_coverage: false,
            mutate_all: false,
            lines: None,
            test_command: None,
            timeout_factor: 10.0,
            timeout_cap: None,
            persistent_mode: PersistentRunnerMode::Auto,
            schemata_mode: SchemataMode::Auto,
            full_graph: false,
            mutation_warning: 50,
            max_workers: Some(1),
            xcode_scheme: None,
            xcode_destination: None,
            no_metrics: false,
        };
        let res = mutate_file_cached_with_history(
            &file,
            &root,
            &NoopRunner,
            &mutate_opts,
            &mut baselines,
            &empty_hist,
            Some(&cached),
            &prov,
        );
        assert_eq!(prov.sites_calls.get(), 1);
        assert_eq!(res.sites.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_marks_missing_coverage_uncovered_and_scopes_changed_forms_to_filtered_lines() {
        use crate::model::PriorForm;
        use std::cell::Cell;

        struct TwoFormProvider {
            digest_calls: Cell<usize>,
        }
        impl DiscoverProvider for TwoFormProvider {
            fn language_of(&self, _path: &Path) -> Option<&'static str> {
                Some("python")
            }
            fn is_test_filename(&self, _name: &str) -> bool {
                false
            }
            fn skip_dirs(&self) -> &[&str] {
                &[]
            }
            fn test_dirs(&self) -> &[&str] {
                &[]
            }
        }
        impl EngineProvider for TwoFormProvider {
            fn sites_in_file(
                &self,
                _source: &str,
                _path: &Path,
                _root: &Path,
                file_key: &str,
            ) -> Vec<Site> {
                vec![
                    Site {
                        file: file_key.to_string(),
                        namespace: "demo".to_string(),
                        form_id: "defn/f".to_string(),
                        name: "f".to_string(),
                        line: 2,
                        start: 10,
                        end: 11,
                        original: "+".to_string(),
                        mutant: "-".to_string(),
                        category: "arithmetic".to_string(),
                        mutation_id: "m1".to_string(),
                        anchor_line: 2,
                    },
                    Site {
                        file: file_key.to_string(),
                        namespace: "demo".to_string(),
                        form_id: "defn/g".to_string(),
                        name: "g".to_string(),
                        line: 10,
                        start: 40,
                        end: 41,
                        original: ">".to_string(),
                        mutant: ">=".to_string(),
                        category: "comparison".to_string(),
                        mutation_id: "m2".to_string(),
                        anchor_line: 10,
                    },
                ]
            }
            fn form_digests(
                &self,
                _source: &str,
                _path: &Path,
                _root: &Path,
            ) -> HashMap<(String, String), String> {
                self.digest_calls.set(self.digest_calls.get() + 1);
                HashMap::from([
                    (("demo".into(), "defn/f".into()), "new_f".into()),
                    (("demo".into(), "defn/g".into()), "new_g".into()),
                ])
            }
            fn form_spans(&self, _source: &str, _path: &Path, _root: &Path) -> FormSpanMap {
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
            ) -> (Command, PathBuf) {
                (Command::Argv(vec!["true".into()]), root.to_path_buf())
            }
        }

        let root = std::env::temp_dir().join(format!("mutator_scan_cov_{}", uuid::Uuid::new_v4()));
        let file = root.join("src").join("demo.py");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "def f(x):\n    return x + 1\n").unwrap();

        let prov = TwoFormProvider {
            digest_calls: Cell::new(0),
        };
        let mut prior = History::default();
        prior.forms.insert(
            ("demo".into(), "defn/f".into()),
            PriorForm {
                namespace: "demo".into(),
                id: "defn/f".into(),
                digest: "old_f".into(),
                file: "src/demo.py".into(),
            },
        );
        prior.forms.insert(
            ("demo".into(), "defn/g".into()),
            PriorForm {
                namespace: "demo".into(),
                id: "defn/g".into(),
                digest: "old_g".into(),
                file: "src/demo.py".into(),
            },
        );

        // 1. Coverage enabled with absent file (`covered_lines: None`) marks every site uncovered.
        let missing_cov = scan_file_core(
            &file,
            &root,
            &ScanOptions {
                covered_lines: None,
                ignore_coverage: false,
                lines: None,
                cached_sites: None,
            },
            Some(&prior),
            false,
            &prov,
            read_utf8_source,
        )
        .unwrap();
        assert_eq!(
            missing_cov.covered,
            Some(HashMap::from([
                ("m1".to_string(), false),
                ("m2".to_string(), false),
            ]))
        );
        let text = format_scan(
            &missing_cov.file,
            &missing_cov.sites,
            &missing_cov.changed,
            missing_cov.covered.as_ref(),
        );
        assert_eq!(
            text.lines().filter(|l| l.contains(" uncovered")).count(),
            2,
            "expected uncovered label on all sites:\n{text}"
        );
        assert_eq!(prov.digest_calls.get(), 1);

        // 2. Line filter `{2}` restricts `changed` forms to `defn/f` (excluding untouched `defn/g`).
        let line_two = HashSet::from([2usize]);
        let scoped = scan_file_core(
            &file,
            &root,
            &ScanOptions {
                covered_lines: None,
                ignore_coverage: true,
                lines: Some(&line_two),
                cached_sites: None,
            },
            Some(&prior),
            false,
            &prov,
            read_utf8_source,
        )
        .unwrap();
        assert_eq!(scoped.sites.len(), 1);
        assert_eq!(
            scoped.changed,
            HashSet::from([("demo".to_string(), "defn/f".to_string())])
        );
        assert_eq!(prov.digest_calls.get(), 2);

        // 3. Empty line filter skips `form_digests` and returns empty `changed`.
        let empty_line = HashSet::from([99usize]);
        let no_sites = scan_file_core(
            &file,
            &root,
            &ScanOptions {
                covered_lines: None,
                ignore_coverage: true,
                lines: Some(&empty_line),
                cached_sites: None,
            },
            Some(&prior),
            false,
            &prov,
            read_utf8_source,
        )
        .unwrap();
        assert!(no_sites.sites.is_empty());
        assert!(no_sites.changed.is_empty());
        assert_eq!(prov.digest_calls.get(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn incremental_checkpoint_persists_kills_without_marking_unexecuted_survived() {
        let root =
            std::env::temp_dir().join(format!("mutator_ckpt_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file_key = "src/demo.py";
        let sites = vec![
            Site {
                file: file_key.into(),
                namespace: "demo".into(),
                form_id: "defn/f".into(),
                name: "f".into(),
                line: 2,
                start: 10,
                end: 11,
                original: "+".into(),
                mutant: "-".into(),
                category: "arithmetic".into(),
                mutation_id: "[\"src/demo.py\",\"demo\",\"defn/f\",2,10,\"+\",\"-\"]".into(),
                anchor_line: 2,
            },
            Site {
                file: file_key.into(),
                namespace: "demo".into(),
                form_id: "defn/f".into(),
                name: "f".into(),
                line: 3,
                start: 20,
                end: 21,
                original: ">".into(),
                mutant: ">=".into(),
                category: "comparison".into(),
                mutation_id: "[\"src/demo.py\",\"demo\",\"defn/f\",3,20,\">\",\">=\"]".into(),
                anchor_line: 3,
            },
        ];
        let covered = HashMap::from([
            (sites[0].mutation_id.clone(), true),
            (sites[1].mutation_id.clone(), true),
        ]);
        let spans =
            HashMap::from([(("demo".into(), "defn/f".into()), (1, 4, "f".into(), false))]);
        let digests = HashMap::from([(("demo".into(), "defn/f".into()), "digest_v1".into())]);
        let ckpt = EdnCheckpointer::new(
            &root,
            file_key,
            &sites,
            &covered,
            &spans,
            &digests,
            &HashMap::new(),
        );
        ckpt.record_outcome(&sites[0].mutation_id, "killed");
        ckpt.flush_monotonic();

        let history = load_history(&root, file_key);
        assert_eq!(
            history.outcomes.get(&sites[0].mutation_id).map(String::as_str),
            Some("killed")
        );
        assert!(!history.outcomes.contains_key(&sites[1].mutation_id));
        let snap = std::fs::read_to_string(root.join(".metrics/mutate/demo.edn")).unwrap();
        assert!(snap.contains(":killed 1"), "expected :killed 1 in {snap}");
        assert!(snap.contains(":survived 0"), "must not fabricate :survived for unexecuted site: {snap}");

        // Next --since-last-run skips the checkpointed killed site and selects only site[1].
        let remaining = select_sites(&sites, &covered, &history, &digests, false, None);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].mutation_id, sites[1].mutation_id);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn checkpointer_thresholds_forms_and_mutate_file_outcomes_are_exact() {
        assert!(!should_flush_checkpoint(9, Duration::from_secs(2)));
        assert!(!should_flush_checkpoint(10, Duration::from_millis(1999)));
        assert!(should_flush_checkpoint(10, Duration::from_secs(2)));
        assert!(!should_flush_checkpoint(1, Duration::from_millis(9999)));
        assert!(should_flush_checkpoint(1, Duration::from_secs(10)));

        let root = std::env::temp_dir().join(format!("mutator_eng_full_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file_path = root.join("src").join("demo.py");
        let code = "def calc(a, b, c, d, e, f, g, h, i, j):\n    return a + b + c + d + e + f + g + h + i + j\n";
        std::fs::write(&file_path, code).unwrap();
        let bytes = code.as_bytes();

        let sites: Vec<Site> = bytes
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'+')
            .enumerate()
            .map(|(n, (idx, _))| Site {
                file: "src/demo.py".into(),
                namespace: "demo".into(),
                form_id: "defn/calc".into(),
                name: "calc".into(),
                line: 2,
                start: idx,
                end: idx + 1,
                original: "+".into(),
                mutant: "-".into(),
                category: "arithmetic".into(),
                mutation_id: format!("m{n}"),
                anchor_line: 2,
            })
            .collect();
        assert_eq!(sites.len(), 9);
        let mut covered: HashMap<String, bool> = sites.iter().map(|s| (s.mutation_id.clone(), true)).collect();
        let extra_site = Site {
            file: "src/demo.py".into(),
            namespace: "demo".into(),
            form_id: "defn/calc".into(),
            name: "calc".into(),
            line: 2,
            start: 0,
            end: 3,
            original: "def".into(),
            mutant: "def".into(),
            category: "other".into(),
            mutation_id: "m_last".into(),
            anchor_line: 2,
        };
        let mut ten_sites = sites.clone();
        ten_sites.push(extra_site);
        covered.insert("m_last".into(), true);
        let spans = HashMap::from([(("demo".into(), "defn/calc".into()), (1, 2, "calc".into(), false))]);
        let digests = HashMap::from([(("demo".into(), "defn/calc".into()), "dig".into())]);

        // Unrecorded policy: CountAsSurvived counts unrecorded site as survived, Omit does not.
        let counted = build_forms_from_parts(&FormParts {
            file_key: "src/demo.py",
            sites: &ten_sites[..2],
            covered: &covered,
            outcomes: &HashMap::from([("m0".into(), "killed".into())]),
            spans: &spans,
            digests: &digests,
            policy: UnrecordedPolicy::CountAsSurvived,
        });
        assert_eq!(counted[0].killed, 1);
        assert_eq!(counted[0].survived, 1);

        // EdnCheckpointer: initial dirty_count=0 does not flush, after manual flush resets dirty_count=0.
        let cp = EdnCheckpointer::new(&root, "src/demo.py", &ten_sites, &covered, &spans, &digests, &HashMap::new());
        cp.flush_monotonic();
        assert!(!root.join(".metrics/mutate/demo.edn").exists());
        cp.record_outcome("m0", "killed");
        cp.flush_monotonic();
        let snap = root.join(".metrics/mutate/demo.edn");
        assert!(snap.exists());
        std::fs::remove_file(&snap).unwrap();
        cp.flush_monotonic();
        assert!(!snap.exists(), "dirty_count should have reset to 0");

        // mutate_file_impl: verifies executed counts, mid-run checkpoint at 10 sites, and error paths.
        struct Prov(Vec<Site>, HashMap<(String, String), (usize, usize, String, bool)>, HashMap<(String, String), String>);
        impl DiscoverProvider for Prov {
            fn language_of(&self, _p: &Path) -> Option<&'static str> { Some("python") }
            fn is_test_filename(&self, _n: &str) -> bool { false }
            fn skip_dirs(&self) -> &[&str] { &[] }
            fn test_dirs(&self) -> &[&str] { &[] }
        }
        impl EngineProvider for Prov {
            fn sites_in_file(&self, _: &str, _: &Path, _: &Path, _: &str) -> Vec<Site> { self.0.clone() }
            fn form_digests(&self, _: &str, _: &Path, _: &Path) -> HashMap<(String, String), String> { self.2.clone() }
            fn form_spans(&self, _: &str, _: &Path, _: &Path) -> FormSpanMap { self.1.clone() }
            fn test_plan(&self, root: &Path, _: &Path, _: &str, _: Option<&str>, _: Option<&str>, _: Option<&str>) -> (Command, PathBuf) {
                (Command::Argv(vec!["pytest".into()]), root.to_path_buf())
            }
        }
        struct SeqRunner {
            calls: std::sync::atomic::AtomicUsize,
            sleep_first: bool,
            saw_midrun_edn: std::sync::atomic::AtomicBool,
            edn_path: PathBuf,
        }
        impl Runner for SeqRunner {
            fn is_verbose(&self) -> bool { false }
            fn run(&self, _: &Command, _: &Path, _: Option<f64>) -> crate::runner::CommandResult {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if self.sleep_first && n == 1 {
                    std::thread::sleep(Duration::from_millis(2100));
                }
                if self.edn_path.exists() {
                    self.saw_midrun_edn.store(true, std::sync::atomic::Ordering::Release);
                }
                crate::runner::CommandResult {
                    code: i32::from(n == 0 || n > 1),
                    timed_out: false,
                    seconds: 0.01,
                    output: String::new(),
                }
            }
        }

        // Wait until first site kills m0, second survives m1 (Wait: n=0 is baseline, n=1 kills, n=2 survives):
        // Adjust codes: n=0 baseline (code 0), n=1 kills (1), n=2..=10 survive or kill.
        struct ExactRunner {
            calls: std::sync::atomic::AtomicUsize,
            edn_path: PathBuf,
            saw_midrun_edn: std::sync::atomic::AtomicBool,
        }
        impl Runner for ExactRunner {
            fn is_verbose(&self) -> bool { false }
            fn run(&self, _: &Command, _: &Path, _: Option<f64>) -> crate::runner::CommandResult {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if n == 1 {
                    std::thread::sleep(Duration::from_millis(2100));
                }
                if n > 1 && self.edn_path.exists() {
                    self.saw_midrun_edn.store(true, std::sync::atomic::Ordering::Release);
                }
                // Wait: sequential with max_workers=1 means n=0 baseline(0), n=1 site0(killed=1), n=2 site1(survived=0), ...
                let code = if n == 0 || n == 2 { 0 } else { 1 };
                crate::runner::CommandResult { code, timed_out: false, seconds: 0.01, output: String::new() }
            }
        }

        fn make_opts(cov: &HashSet<usize>, no_metrics: bool) -> MutateOptions<'_> {
            MutateOptions {
                covered_lines: Some(cov),
                ignore_coverage: true,
                mutate_all: true,
                lines: None,
                test_command: None,
                timeout_factor: 10.0,
                timeout_cap: None,
                persistent_mode: PersistentRunnerMode::Disabled,
                schemata_mode: SchemataMode::Auto,
                full_graph: false,
                mutation_warning: 50,
                max_workers: Some(1),
                xcode_scheme: None,
                xcode_destination: None,
                no_metrics,
            }
        }

        let prov = Prov(ten_sites.clone(), spans.clone(), digests.clone());
        let mut baselines = BaselineCache::new();
        let cov_lines: HashSet<usize> = HashSet::from([1, 2]);

        // no_metrics: true never creates .metrics/ even across 10 sites + 2.1s.
        let r_nometrics = ExactRunner {
            calls: std::sync::atomic::AtomicUsize::new(0),
            edn_path: snap.clone(),
            saw_midrun_edn: std::sync::atomic::AtomicBool::new(false),
        };
        let res_nm = mutate_file_impl(
            &file_path,
            &root,
            &r_nometrics,
            &make_opts(&cov_lines, true),
            &mut baselines,
            None,
            Some(&ten_sites[..2]),
            None,
            None,
            &prov,
        );
        assert_eq!(res_nm.executed_killed, 1);
        assert_eq!(res_nm.executed_survived, 1);
        assert!(!snap.exists());

        // no_metrics: false writes mid-run checkpoint by 10th site (checked on workers=1 across 11 sites? Check 11 sites!).
        let mut eleven_sites = ten_sites.clone();
        eleven_sites.push(Site {
            file: "src/demo.py".into(),
            namespace: "demo".into(),
            form_id: "defn/calc".into(),
            name: "calc".into(),
            line: 2,
            start: 0,
            end: 3,
            original: "def".into(),
            mutant: "def".into(),
            category: "other".into(),
            mutation_id: "m11".into(),
            anchor_line: 2,
        });
        let prov11 = Prov(eleven_sites.clone(), spans, digests);
        let r_metrics = ExactRunner {
            calls: std::sync::atomic::AtomicUsize::new(0),
            edn_path: snap.clone(),
            saw_midrun_edn: std::sync::atomic::AtomicBool::new(false),
        };
        let _ = std::fs::remove_dir_all(root.join(".metrics"));
        let res_m = mutate_file_impl(
            &file_path,
            &root,
            &r_metrics,
            &make_opts(&cov_lines, false),
            &mut BaselineCache::new(),
            None,
            Some(&eleven_sites),
            None,
            None,
            &prov11,
        );
        assert_eq!(res_m.executed_killed, 10);
        assert_eq!(res_m.executed_survived, 1);
        assert!(r_metrics.saw_midrun_edn.load(std::sync::atomic::Ordering::Acquire));

        // Metrics write failure (`.metrics` is a regular file) returns baseline_failed = true.
        let _ = std::fs::remove_dir_all(root.join(".metrics"));
        std::fs::write(root.join(".metrics"), "not a dir").unwrap();
        let res_write_err = mutate_file_impl(
            &file_path,
            &root,
            &SeqRunner {
                calls: std::sync::atomic::AtomicUsize::new(0),
                sleep_first: false,
                saw_midrun_edn: std::sync::atomic::AtomicBool::new(false),
                edn_path: snap,
            },
            &make_opts(&cov_lines, false),
            &mut baselines,
            None,
            Some(&ten_sites[..2]),
            None,
            None,
            &prov,
        );
        assert!(res_write_err.baseline_failed);
        assert!(res_write_err.baseline_message.contains("Failed to write metrics"));

        // Overlay error (`target` is a regular file) returns baseline_failed = true.
        std::fs::write(root.join("target"), "not a dir").unwrap();
        let res_overlay_err = mutate_file_impl(
            &file_path,
            &root,
            &SeqRunner {
                calls: std::sync::atomic::AtomicUsize::new(0),
                sleep_first: false,
                saw_midrun_edn: std::sync::atomic::AtomicBool::new(false),
                edn_path: PathBuf::new(),
            },
            &make_opts(&cov_lines, true),
            &mut baselines,
            None,
            Some(&ten_sites[..1]),
            None,
            None,
            &prov,
        );
        assert!(res_overlay_err.baseline_failed);
        assert!(res_overlay_err.baseline_message.contains("Worker overlay error"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn killer_cache_skips_killed_sites_without_double_counting_and_ignores_failures() {
        struct CountingRunner(std::sync::atomic::AtomicUsize, i32);
        impl Runner for CountingRunner {
            fn is_verbose(&self) -> bool {
                false
            }
            fn run(&self, _: &Command, _: &Path, _: Option<f64>) -> crate::runner::CommandResult {
                let n = self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                let code = if self.1 >= 0 {
                    self.1
                } else if n == 0 {
                    0
                } else {
                    1
                };
                crate::runner::CommandResult {
                    code,
                    timed_out: false,
                    seconds: 0.01,
                    output: String::new(),
                }
            }
        }
        struct SimpleProv(Vec<Site>, FormSpanMap, HashMap<(String, String), String>);
        impl DiscoverProvider for SimpleProv {
            fn language_of(&self, p: &Path) -> Option<&'static str> {
                (p.extension().and_then(|e| e.to_str()) == Some("py")).then_some("python")
            }
            fn is_test_filename(&self, n: &str) -> bool {
                n.starts_with("test_")
            }
            fn skip_dirs(&self) -> &[&str] {
                &["target", ".git", ".metrics"]
            }
            fn test_dirs(&self) -> &[&str] {
                &["tests"]
            }
        }
        impl EngineProvider for SimpleProv {
            fn sites_in_file(&self, _: &str, _: &Path, _: &Path, _: &str) -> Vec<Site> {
                self.0.clone()
            }
            fn form_digests(&self, _: &str, _: &Path, _: &Path) -> HashMap<(String, String), String> {
                self.2.clone()
            }
            fn form_spans(&self, _: &str, _: &Path, _: &Path) -> FormSpanMap {
                self.1.clone()
            }
            fn test_plan(&self, root: &Path, _: &Path, _: &str, _: Option<&str>, _: Option<&str>, _: Option<&str>) -> (Command, PathBuf) {
                (Command::Argv(vec!["pytest".into()]), root.to_path_buf())
            }
        }

        let root = std::env::temp_dir().join(format!("mutator_kc_engine_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("tests")).unwrap();
        let src = root.join("calc.py");
        std::fs::write(&src, "def add(a, b):\n    return a + b\n").unwrap();
        std::fs::write(root.join("tests").join("test_calc.py"), "def test_add(): pass\n").unwrap();

        let site = Site {
            file: "calc.py".into(),
            namespace: "calc".into(),
            form_id: "defn/add".into(),
            name: "add".into(),
            line: 2,
            start: 28,
            end: 29,
            original: "+".into(),
            mutant: "-".into(),
            category: "arithmetic".into(),
            mutation_id: "m_add".into(),
            anchor_line: 2,
        };
        let key = ("calc".into(), "defn/add".into());
        let spans = HashMap::from([(key.clone(), (1, 2, "add".into(), false))]);
        let digests = HashMap::from([(key, "digest_v1".into())]);
        let prov = SimpleProv(vec![site], spans, digests);
        let hist = History::default();
        let cov = HashSet::from([2]);
        let mut baselines = BaselineCache::new();
        let mut worker_ctx = WorkerContext::new();
        let mut kcache = KillerCache::new();

        let base_opts = MutateOptions {
            covered_lines: Some(&cov),
            ignore_coverage: false,
            mutate_all: false,
            lines: None,
            test_command: None,
            timeout_factor: 10.0,
            timeout_cap: None,
            persistent_mode: PersistentRunnerMode::Disabled,
            schemata_mode: SchemataMode::Disabled,
            full_graph: false,
            mutation_warning: 50,
            max_workers: Some(1),
            xcode_scheme: None,
            xcode_destination: None,
            no_metrics: true,
        };

        // Baseline failure must not populate KillerCache.
        let fail_runner = CountingRunner(std::sync::atomic::AtomicUsize::new(0), 1);
        let fail_res = mutate_file_cached_with_context(
            &src, &root, &fail_runner, &base_opts, &mut baselines, &hist, None, &mut worker_ctx, Some(&mut kcache), &prov,
        );
        assert!(fail_res.baseline_failed);
        assert!(kcache.is_empty());

        // Cold run executes baseline + mutant, kills site, records KillerCache.
        let mut baselines = BaselineCache::new();
        let kill_runner = CountingRunner(std::sync::atomic::AtomicUsize::new(0), -1);
        let first = mutate_file_cached_with_context(
            &src, &root, &kill_runner, &base_opts, &mut baselines, &hist, None, &mut worker_ctx, Some(&mut kcache), &prov,
        );
        assert_eq!(first.executed_killed, 1);
        assert_eq!(first.forms[0].killed, 1);
        assert!(kcache.is_dirty());
        let cache_file = root.join("killers.cache");
        assert!(kcache.flush_to(&cache_file, &HashSet::from(["calc.py".into()])));

        // Retry skips in 0ms: runner is not called, total killed=1, executed_killed=0, zero write.
        let mut reloaded = KillerCache::load_from(&cache_file);
        let skip_runner = CountingRunner(std::sync::atomic::AtomicUsize::new(0), -1);
        let second = mutate_file_cached_with_context(
            &src, &root, &skip_runner, &base_opts, &mut baselines, &hist, None, &mut worker_ctx, Some(&mut reloaded), &prov,
        );
        assert_eq!(skip_runner.0.load(std::sync::atomic::Ordering::Acquire), 0);
        assert_eq!(second.executed_killed, 0);
        assert_eq!(second.forms[0].killed, 1);
        assert_eq!(second.statuses.get("m_add").map(String::as_str), Some("killed"));
        assert!(!reloaded.is_dirty());
        assert!(!root.join(".metrics").exists());

        // mutate_all bypasses KillerCache (baseline is already cached, so mutant returns 1 = KILLED).
        let mutate_all_opts = MutateOptions { mutate_all: true, ..base_opts };
        let force_runner = CountingRunner(std::sync::atomic::AtomicUsize::new(0), 1);
        let third = mutate_file_cached_with_context(
            &src, &root, &force_runner, &mutate_all_opts, &mut baselines, &hist, None, &mut worker_ctx, Some(&mut reloaded), &prov,
        );
        assert!(force_runner.0.load(std::sync::atomic::Ordering::Acquire) > 0);
        assert_eq!(third.executed_killed, 1);

        let _ = std::fs::remove_dir_all(&root);
    }
}
