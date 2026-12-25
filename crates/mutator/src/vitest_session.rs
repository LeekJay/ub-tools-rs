//! Production persistent Vitest session orchestrator:
//! tiered import-graph escalation, `R ∩ F` minimal overlays, baseline hit-probe per-test routing,
//! shared batch baseline probing, timeout false-PASS guard, adaptive single-worker skip, and
//! cross-file persistent worker reuse (`retarget`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use rayon::prelude::*;

use crate::model::Site;
use crate::overlay::{
    FileExecutionRequest, MutantRunConfig, PlanExecutionOutcome, ProgressTracker, SiteRunOutcome,
    WorkerOverlaySpec, acquire_run_dir, delete_tree, execute_site_impl, execute_subprocess_plan,
    load_root_configs, mapped_cwd, prepare_site_mutation, prune_empty_run_parents,
    read_nested_configs, tail_lines, worker_count, write_overlay_file, write_single_worker,
};
use crate::path_util::{relative_posix, resolve_path};
use crate::probe::{BatchProbePlan, BatchProbeTarget, ProbePlan, instrument_source_for_probes};
use crate::routing::{CoverageRouter, SiteRoute, TieredSpecs};
use crate::runner::{BaselineCache, BaselineKey, Command, Runner, display_command};
use crate::vitest::{
    FilterSource, RetargetOutcome, RouteSpec, RunScript, SpawnOutcome, SpecDiag, VitestConfig,
    VitestDriverError, VitestRunOutcome, VitestWorker, WorkerSpawnSpec, ensure_probe_setup_in,
    write_run_script,
};

const MAX_WORKER_RESTARTS: usize = 2;
const ADAPTIVE_BOOT_RATIO: f64 = 1.5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PoolKey {
    root_resolved: PathBuf,
    cwd_resolved: PathBuf,
    config_file: Option<String>,
    projects: Vec<String>,
    environment: Option<String>,
    pool: Option<String>,
    isolate: Option<bool>,
    globals: Option<bool>,
    dir: Option<String>,
    vitest_root: Option<String>,
    test_timeout_ms: Option<u64>,
}

impl PoolKey {
    pub(crate) fn from_config(root_resolved: &Path, cwd: &Path, config: &VitestConfig) -> Self {
        Self {
            root_resolved: root_resolved.to_path_buf(),
            cwd_resolved: resolve_path(cwd),
            config_file: config.config_file.clone(),
            projects: config.projects.clone(),
            environment: config.environment.clone(),
            pool: config.pool.clone(),
            isolate: config.isolate,
            globals: config.globals,
            dir: config.dir.clone(),
            vitest_root: config.vitest_root.clone(),
            test_timeout_ms: config.test_timeout_ms,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedBatchBaseline {
    seconds: f64,
    diagnostics: Vec<SpecDiag>,
    batch_plan: BatchProbePlan,
}

#[derive(Clone, Copy)]
struct OverlayTarget<'a> {
    root_resolved: &'a Path,
    relative: &'a str,
    original: &'a [u8],
    cwd: &'a Path,
    extra_config: Option<&'a str>,
}

/// Reusable persistent Vitest worker & overlay pool (lives across files in the same package).
pub(crate) struct ReusableVitestPool {
    key: PoolKey,
    base: PathBuf,
    driver_path: PathBuf,
    probe_setup_path: Option<PathBuf>,
    overlays: Vec<PathBuf>,
    workers: Vec<Option<VitestWorker>>,
    pending_restores: Vec<Vec<String>>,
    materialized_files: HashSet<String>,
    cached_batch_baselines: HashMap<BaselineKey, CachedBatchBaseline>,
    boot_seconds: f64,
}

impl std::fmt::Debug for ReusableVitestPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReusableVitestPool")
            .field("base", &self.base)
            .field("overlays", &self.overlays.len())
            .field("live_workers", &self.live_worker_count())
            .finish()
    }
}

impl Drop for ReusableVitestPool {
    fn drop(&mut self) {
        for slot in &mut self.workers {
            if let Some(worker) = slot.take() {
                worker.close();
            }
        }
        let _ = delete_tree(&self.base);
        prune_empty_run_parents(&self.base);
    }
}

impl ReusableVitestPool {
    fn create(root_resolved: &Path, key: PoolKey) -> std::io::Result<Self> {
        let base = acquire_run_dir(root_resolved)?;
        let driver_path = match write_run_script(&base, RunScript::Driver) {
            Ok(p) => p,
            Err(err) => {
                let _ = delete_tree(&base);
                prune_empty_run_parents(&base);
                return Err(err);
            }
        };
        Ok(Self {
            key,
            base,
            driver_path,
            probe_setup_path: None,
            overlays: Vec::new(),
            workers: Vec::new(),
            pending_restores: Vec::new(),
            materialized_files: HashSet::new(),
            cached_batch_baselines: HashMap::new(),
            boot_seconds: 0.0,
        })
    }

    fn live_worker_count(&self) -> usize {
        self.workers.iter().filter(|w| w.is_some()).count()
    }

    fn ensure_probe_setup(&mut self) -> std::io::Result<PathBuf> {
        ensure_probe_setup_in(&self.base, &mut self.probe_setup_path)
    }

    fn update_existing_overlays(
        &self,
        target: OverlayTarget<'_>,
        importers: &HashSet<String>,
    ) -> std::io::Result<()> {
        if self.overlays.is_empty() {
            return Ok(());
        }
        let mut missing: Vec<&str> = importers
            .iter()
            .filter(|rel| !self.materialized_files.contains(rel.as_str()))
            .map(String::as_str)
            .collect();
        missing.sort_unstable();
        let importer_bytes = read_importers_parallel(target.root_resolved, &missing)?;
        self.overlays
            .par_iter()
            .try_for_each(|worker| -> std::io::Result<()> {
                write_overlay_file(
                    worker,
                    target.relative,
                    target.original,
                    target.root_resolved,
                    true,
                )?;
                for (imp, bytes) in &importer_bytes {
                    write_overlay_file(worker, imp, bytes, target.root_resolved, false)?;
                }
                Ok(())
            })
    }

    fn grow_overlays(
        &mut self,
        target_count: usize,
        target: OverlayTarget<'_>,
        importers: &HashSet<String>,
    ) -> std::io::Result<()> {
        let existing_count = self.overlays.len();
        if target_count <= existing_count {
            return Ok(());
        }
        let first = target.relative.split('/').next().unwrap_or(target.relative);
        let configs = load_root_configs(
            target.root_resolved,
            target.relative,
            target.cwd,
            target.extra_config,
        )?;
        let nested_configs = read_nested_configs(
            target.root_resolved,
            target.relative,
            target.cwd,
            target.extra_config,
        )?;
        let mut sorted: Vec<&str> = importers.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        let importer_bytes = read_importers_parallel(target.root_resolved, &sorted)?;
        let spec = WorkerOverlaySpec {
            base: &self.base,
            root_resolved: target.root_resolved,
            relative: target.relative,
            original: target.original,
            count: target_count,
            importers,
            cwd: target.cwd,
            extra_config: target.extra_config,
        };
        let new_dirs: Vec<PathBuf> = (existing_count..target_count)
            .into_par_iter()
            .map(|index| {
                let worker = self.base.join(format!("worker-{index}"));
                write_single_worker(worker, &spec, first, &configs, &importer_bytes, &nested_configs)
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        for dir in new_dirs {
            self.overlays.push(dir);
            self.workers.push(None);
            self.pending_restores.push(Vec::new());
        }
        Ok(())
    }

    fn ensure_overlays_for_file(
        &mut self,
        target_count: usize,
        target: OverlayTarget<'_>,
        importers: &HashSet<String>,
    ) -> std::io::Result<()> {
        self.update_existing_overlays(target, importers)?;
        self.grow_overlays(target_count, target, importers)?;
        self.materialized_files.insert(target.relative.to_string());
        for imp in importers {
            self.materialized_files.insert(imp.clone());
        }
        Ok(())
    }

    fn take_restore_files(&mut self, worker_idx: usize) -> Vec<(String, PathBuf)> {
        let Some(list) = self.pending_restores.get_mut(worker_idx) else {
            return Vec::new();
        };
        let Some(overlay) = self.overlays.get(worker_idx) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        list.drain(..)
            .filter(|rel| seen.insert(rel.clone()))
            .map(|rel| (rel.clone(), overlay.join(&rel)))
            .collect()
    }

    fn mark_restored_file(&mut self, worker_idx: usize, rel: &str) {
        if let Some(list) = self.pending_restores.get_mut(worker_idx) {
            list.push(rel.to_string());
        }
    }
}

fn read_importers_parallel<'a>(
    root_resolved: &Path,
    importers: &[&'a str],
) -> std::io::Result<Vec<(&'a str, Vec<u8>)>> {
    importers
        .par_iter()
        .map(|&rel| std::fs::read(root_resolved.join(rel)).map(|bytes| (rel, bytes)))
        .collect()
}

fn config_with_tier_filters(base: &VitestConfig, filters: Vec<String>) -> VitestConfig {
    let mut cfg = base.clone();
    cfg.test_filters = filters;
    cfg.filter_source = FilterSource::ImportGraph;
    cfg.related_source = None;
    cfg
}

pub(crate) fn build_execution_tiers(
    tiered_specs: Option<&TieredSpecs>,
    config: &VitestConfig,
    full_graph: bool,
) -> Vec<VitestConfig> {
    if config.filter_source == FilterSource::Explicit {
        return vec![config.clone()];
    }
    let Some(tiered) = tiered_specs else {
        return vec![config.clone()];
    };
    let lists = if full_graph {
        tiered.escalation_tiers()
    } else {
        tiered.depth2_tiers()
    };
    if lists.is_empty() {
        return vec![config.clone()];
    }
    lists
        .into_iter()
        .map(|filters| config_with_tier_filters(config, filters))
        .collect()
}

pub(crate) fn can_widen_filter(source: FilterSource) -> bool {
    matches!(source, FilterSource::ImportGraph | FilterSource::RelatedFallback)
}

enum SessionFailure {
    FallbackToSubprocess {
        reason: String,
        record_cwd_disable: bool,
        fallback: Command,
    },
    BaselineFailed {
        command_display: String,
        output_tail: String,
    },
    TimeoutCapTooLow {
        message: String,
    },
    OverlayError(std::io::Error),
}

struct Worker0Args<'a> {
    work_dir: &'a Path,
    unfiltered_fallback: &'a Command,
    boot_timeout: f64,
    verbose: bool,
}

fn widen_worker_after_no_specs(
    mut worker: VitestWorker,
    active_config: &mut VitestConfig,
    active_fallback: &mut Command,
    unfiltered_fallback: &Command,
    boot_timeout: f64,
) -> Result<VitestWorker, SessionFailure> {
    if !can_widen_filter(active_config.filter_source) {
        worker.close();
        return Err(SessionFailure::FallbackToSubprocess {
            reason: "explicit Vitest filter matched 0 specs".into(),
            record_cwd_disable: false,
            fallback: active_fallback.clone(),
        });
    }
    active_config.test_filters.clear();
    active_config.related_source = None;
    active_config.filter_source = FilterSource::Unfiltered;
    *active_fallback = unfiltered_fallback.clone();
    if let Err(err) = worker.widen_to_unfiltered(boot_timeout) {
        worker.close();
        return Err(SessionFailure::FallbackToSubprocess {
            reason: err.to_string(),
            record_cwd_disable: false,
            fallback: active_fallback.clone(),
        });
    }
    Ok(worker)
}

fn spawn_worker0_fresh(
    pool: &mut ReusableVitestPool,
    args: &Worker0Args<'_>,
    active_config: &mut VitestConfig,
    active_fallback: &mut Command,
    prune_projects: bool,
) -> Result<VitestWorker, SessionFailure> {
    let started = Instant::now();
    let res = VitestWorker::spawn_with_spec(&WorkerSpawnSpec {
        driver_path: &pool.driver_path,
        worker_root: &pool.overlays[0],
        work_dir: args.work_dir,
        config: active_config,
        boot_timeout: args.boot_timeout,
        verbose: args.verbose,
        prune_projects,
        schemata: None,
    });
    match res {
        Ok(SpawnOutcome::Ready(w)) => {
            pool.boot_seconds = started.elapsed().as_secs_f64();
            Ok(w)
        }
        Ok(SpawnOutcome::NoSpecs(w)) => widen_worker_after_no_specs(
            w,
            active_config,
            active_fallback,
            args.unfiltered_fallback,
            args.boot_timeout,
        ),
        Err(err) => Err(SessionFailure::FallbackToSubprocess {
            reason: err.to_string(),
            record_cwd_disable: true,
            fallback: active_fallback.clone(),
        }),
    }
}

fn acquire_tier_worker0(
    pool: &mut ReusableVitestPool,
    args: &Worker0Args<'_>,
    active_config: &mut VitestConfig,
    active_fallback: &mut Command,
) -> Result<VitestWorker, SessionFailure> {
    let Some(mut w0) = pool.workers[0].take() else {
        return spawn_worker0_fresh(pool, args, active_config, active_fallback, true);
    };
    let restores = pool.take_restore_files(0);
    match w0.retarget(active_config, &restores, args.boot_timeout) {
        Ok(RetargetOutcome::Ready) => Ok(w0),
        Ok(RetargetOutcome::NoSpecs) => widen_worker_after_no_specs(
            w0,
            active_config,
            active_fallback,
            args.unfiltered_fallback,
            args.boot_timeout,
        ),
        Ok(RetargetOutcome::PrunedProjectMiss) => {
            w0.close();
            spawn_worker0_fresh(pool, args, active_config, active_fallback, false)
        }
        Err(_) => {
            w0.close();
            spawn_worker0_fresh(pool, args, active_config, active_fallback, true)
        }
    }
}

struct TierBaselineOutput {
    seconds: f64,
    probe_plan: Option<ProbePlan>,
    diagnostics: Vec<SpecDiag>,
}

fn try_cached_batch_baseline(
    pool: &ReusableVitestPool,
    bkey: &BaselineKey,
    relative: &str,
    selected_len: usize,
) -> Option<TierBaselineOutput> {
    let cached = pool.cached_batch_baselines.get(bkey)?;
    let plan = cached.batch_plan.plans.get(relative).cloned();
    if let Some(ref p) = plan
        && p.site_probe_ids.len() != selected_len
    {
        return None;
    }
    Some(TierBaselineOutput {
        seconds: cached.seconds,
        probe_plan: plan,
        diagnostics: cached.diagnostics.clone(),
    })
}

struct ProbedFileRestore {
    rel: String,
    abs: PathBuf,
    original: Vec<u8>,
}

struct PreparedProbes {
    probe_plan: Option<ProbePlan>,
    batch_plan: Option<BatchProbePlan>,
    probe_setup: Option<PathBuf>,
    written_files: Vec<ProbedFileRestore>,
}

fn write_batch_probe_files(
    pool: &mut ReusableVitestPool,
    batch_targets: &[BatchProbeTarget],
    batch_plan: &BatchProbePlan,
) -> Option<(PathBuf, Vec<ProbedFileRestore>)> {
    let setup_path = pool.ensure_probe_setup().ok()?;
    let mut written = Vec::new();
    for target in batch_targets {
        let Some(plan) = batch_plan.plans.get(&target.rel) else {
            continue;
        };
        let dest = pool.overlays[0].join(&target.rel);
        if std::fs::write(&dest, &plan.instrumented).is_ok() {
            written.push(ProbedFileRestore {
                rel: target.rel.clone(),
                abs: dest,
                original: target.original.clone(),
            });
        }
    }
    (!written.is_empty()).then_some((setup_path, written))
}

fn prepare_shared_batch_probes(
    pool: &mut ReusableVitestPool,
    batch_targets: &[BatchProbeTarget],
    relative: &str,
) -> PreparedProbes {
    let batch_plan = BatchProbePlan::build(batch_targets);
    let probe_plan = batch_plan.plans.get(relative).cloned();
    let (probe_setup, written_files) = match write_batch_probe_files(pool, batch_targets, &batch_plan)
    {
        Some((s, f)) => (Some(s), f),
        None => (None, Vec::new()),
    };
    PreparedProbes {
        probe_plan,
        batch_plan: Some(batch_plan),
        probe_setup,
        written_files,
    }
}

fn prepare_single_file_probes(
    pool: &mut ReusableVitestPool,
    req: &FileExecutionRequest<'_>,
    relative: &str,
    remaining_sites: &[&Site],
) -> PreparedProbes {
    let sites_owned: Vec<Site> = remaining_sites.iter().map(|s| (*s).clone()).collect();
    let probe_plan = instrument_source_for_probes(req.original, req.language, relative, &sites_owned);
    let dest = pool.overlays[0].join(relative);
    let (probe_setup, written_files) = if let Some(ref plan) = probe_plan
        && std::fs::write(&dest, &plan.instrumented).is_ok()
        && let Ok(setup_p) = pool.ensure_probe_setup()
    {
        (
            Some(setup_p),
            vec![ProbedFileRestore {
                rel: relative.to_string(),
                abs: dest,
                original: req.original.to_vec(),
            }],
        )
    } else {
        let _ = std::fs::write(&dest, req.original);
        (None, Vec::new())
    };
    PreparedProbes {
        probe_plan,
        batch_plan: None,
        probe_setup,
        written_files,
    }
}

fn prepare_tier_probes(
    pool: &mut ReusableVitestPool,
    env: &TierRunEnv<'_>,
    remaining_sites: &[&Site],
    tier_idx: usize,
    active_config: &VitestConfig,
) -> PreparedProbes {
    let use_shared_batch = tier_idx == 0
        && active_config.filter_source == FilterSource::Explicit
        && env.batch_targets.len() > 1
        && env.batch_targets.iter().any(|t| t.rel == env.target.relative);
    if use_shared_batch {
        prepare_shared_batch_probes(pool, env.batch_targets, env.target.relative)
    } else {
        prepare_single_file_probes(pool, env.req, env.target.relative, remaining_sites)
    }
}

fn restore_probed_files(pool: &mut ReusableVitestPool, written: &[ProbedFileRestore]) {
    for item in written {
        let _ = std::fs::write(&item.abs, &item.original);
        pool.mark_restored_file(0, &item.rel);
    }
}

fn close_worker_opt(worker0: &mut Option<VitestWorker>) {
    if let Some(w) = worker0.take() {
        w.close();
    }
}

fn interpret_completed_baseline(
    outcome: VitestRunOutcome,
    worker0: &mut Option<VitestWorker>,
    bkey: BaselineKey,
    active_fallback: &Command,
    pass_with_no_tests: bool,
    baselines: &mut BaselineCache,
) -> Result<(f64, Vec<SpecDiag>), SessionFailure> {
    let VitestRunOutcome::Completed {
        passed,
        seconds,
        failed_tests,
        total_tests,
        output_tail,
        spec_diagnostics,
        ..
    } = outcome
    else {
        unreachable!("only Completed passed to interpret_completed_baseline")
    };
    if passed && total_tests == 0 && !pass_with_no_tests {
        return Err(SessionFailure::FallbackToSubprocess {
            reason: "Vitest baseline executed 0 tests".into(),
            record_cwd_disable: false,
            fallback: active_fallback.clone(),
        });
    }
    if passed {
        baselines.insert(bkey, (true, seconds, String::new()));
        return Ok((seconds, spec_diagnostics));
    }
    close_worker_opt(worker0);
    if failed_tests > 0 {
        baselines.insert(bkey, (false, seconds, output_tail.clone()));
        return Err(SessionFailure::BaselineFailed {
            command_display: display_command(active_fallback),
            output_tail,
        });
    }
    let reason = if output_tail.is_empty() {
        "Vitest baseline crashed with 0 test failures".into()
    } else {
        tail_lines(&output_tail, 3)
    };
    Err(SessionFailure::FallbackToSubprocess {
        reason,
        record_cwd_disable: true,
        fallback: active_fallback.clone(),
    })
}

fn interpret_baseline_result(
    res: Result<VitestRunOutcome, VitestDriverError>,
    worker0: &mut Option<VitestWorker>,
    bkey: BaselineKey,
    active_fallback: &Command,
    pass_with_no_tests: bool,
    baselines: &mut BaselineCache,
) -> Result<(f64, Vec<SpecDiag>), SessionFailure> {
    match res {
        Ok(outcome @ VitestRunOutcome::Completed { .. }) => interpret_completed_baseline(
            outcome,
            worker0,
            bkey,
            active_fallback,
            pass_with_no_tests,
            baselines,
        ),
        Ok(VitestRunOutcome::TimedOut { seconds }) => Err(SessionFailure::FallbackToSubprocess {
            reason: format!("Vitest baseline timed out after {seconds:.1}s"),
            record_cwd_disable: false,
            fallback: active_fallback.clone(),
        }),
        Err(err) => {
            close_worker_opt(worker0);
            Err(SessionFailure::FallbackToSubprocess {
                reason: err.to_string(),
                record_cwd_disable: true,
                fallback: active_fallback.clone(),
            })
        }
    }
}

fn split_probe_paths(
    written_files: &[ProbedFileRestore],
) -> (Option<&str>, Option<&Path>, Vec<(String, PathBuf)>) {
    match written_files.split_first() {
        Some((first, rest)) => (
            Some(first.rel.as_str()),
            Some(first.abs.as_path()),
            rest.iter()
                .map(|item| (item.rel.clone(), item.abs.clone()))
                .collect(),
        ),
        None => (None, None, Vec::new()),
    }
}

struct TierBaselineReq<'a> {
    tier_idx: usize,
    remaining_sites: &'a [&'a Site],
    active_config: &'a VitestConfig,
    active_fallback: &'a Command,
}

fn run_tier_baseline(
    pool: &mut ReusableVitestPool,
    worker0: &mut Option<VitestWorker>,
    env: &TierRunEnv<'_>,
    req: &TierBaselineReq<'_>,
    baselines: &mut BaselineCache,
) -> Result<TierBaselineOutput, SessionFailure> {
    let bkey = (
        req.active_config.baseline_identity(),
        env.target.cwd.to_string_lossy().into_owned(),
    );
    if req.tier_idx == 0
        && let Some(cached) = try_cached_batch_baseline(
            pool,
            &bkey,
            env.target.relative,
            req.remaining_sites.len(),
        )
    {
        return Ok(cached);
    }

    let prepared = prepare_tier_probes(
        pool,
        env,
        req.remaining_sites,
        req.tier_idx,
        req.active_config,
    );
    let (primary_rel, primary_abs, extras) = split_probe_paths(&prepared.written_files);
    let res = worker0
        .as_mut()
        .expect("worker0 present")
        .run_baseline_probed(
            primary_rel,
            primary_abs,
            &extras,
            None,
            prepared.probe_setup.as_deref(),
        );
    restore_probed_files(pool, &prepared.written_files);

    let (seconds, diagnostics) = interpret_baseline_result(
        res,
        worker0,
        bkey.clone(),
        req.active_fallback,
        req.active_config.pass_with_no_tests,
        baselines,
    )?;
    if let Some(batch_plan) = prepared.batch_plan {
        pool.cached_batch_baselines.insert(
            bkey,
            CachedBatchBaseline {
                seconds,
                diagnostics: diagnostics.clone(),
                batch_plan,
            },
        );
    }
    Ok(TierBaselineOutput {
        seconds,
        probe_plan: prepared.probe_plan,
        diagnostics,
    })
}

pub(crate) fn choose_effective_workers(
    remaining_sites: usize,
    max_workers: Option<usize>,
    warm_workers: usize,
    baseline_seconds: f64,
    boot_seconds: f64,
) -> usize {
    let desired = worker_count(remaining_sites, max_workers);
    if desired <= 1 || warm_workers >= desired {
        return desired;
    }
    let est_single_s = (remaining_sites as f64) * baseline_seconds;
    let boot_cost_s = boot_seconds.max(0.5);
    if est_single_s < boot_cost_s * ADAPTIVE_BOOT_RATIO {
        warm_workers.max(1)
    } else {
        desired
    }
}

struct VitestWorkerSlot {
    idx: usize,
    driver_path: PathBuf,
    worker_root: PathBuf,
    work_dir: PathBuf,
    config: VitestConfig,
    fallback: Command,
    unfiltered_fallback: Command,
    boot_timeout: f64,
    mutant_timeout: f64,
    verbose: bool,
    worker: Option<VitestWorker>,
    needs_retarget: bool,
    restore_files: Vec<(String, PathBuf)>,
    restarts: usize,
    fallen_back: bool,
    mutated_any: bool,
}

struct SiteRunCtx<'a> {
    relative: &'a str,
    file_key: &'a str,
    original: &'a [u8],
    router: &'a CoverageRouter,
    tracker: &'a ProgressTracker<'a>,
    is_final_tier: bool,
}

impl VitestWorkerSlot {
    fn widen_worker(&mut self, mut worker: VitestWorker) -> Option<VitestWorker> {
        if !can_widen_filter(self.config.filter_source) {
            worker.close();
            return None;
        }
        self.config.test_filters.clear();
        self.config.related_source = None;
        self.config.filter_source = FilterSource::Unfiltered;
        self.fallback = self.unfiltered_fallback.clone();
        match worker.widen_to_unfiltered(self.boot_timeout) {
            Ok(()) => Some(worker),
            Err(_) => {
                worker.close();
                None
            }
        }
    }

    fn spawn_fresh(&mut self, prune_projects: bool) -> Option<VitestWorker> {
        let res = VitestWorker::spawn_with_spec(&WorkerSpawnSpec {
            driver_path: &self.driver_path,
            worker_root: &self.worker_root,
            work_dir: &self.work_dir,
            config: &self.config,
            boot_timeout: self.boot_timeout,
            verbose: self.verbose,
            prune_projects,
            schemata: None,
        });
        match res {
            Ok(SpawnOutcome::Ready(w)) => Some(w),
            Ok(SpawnOutcome::NoSpecs(w)) => self.widen_worker(w),
            Err(_) => None,
        }
    }

    fn retarget_existing_worker(&mut self, mut w: VitestWorker) -> Option<VitestWorker> {
        let restores = std::mem::take(&mut self.restore_files);
        match w.retarget(&self.config, &restores, self.boot_timeout) {
            Ok(RetargetOutcome::Ready) => Some(w),
            Ok(RetargetOutcome::NoSpecs) => self.widen_worker(w),
            Ok(RetargetOutcome::PrunedProjectMiss) => {
                w.close();
                self.spawn_fresh(false)
            }
            Err(_) => {
                w.close();
                self.spawn_fresh(true)
            }
        }
    }

    /// Ensure this worker is ready BEFORE popping a site from the shared queue.
    fn ensure_ready_before_pop(&mut self) {
        if self.fallen_back {
            return;
        }
        if self.needs_retarget
            && let Some(w) = self.worker.take()
        {
            self.needs_retarget = false;
            self.worker = self.retarget_existing_worker(w);
        } else if self.worker.is_none() {
            self.worker = self.spawn_fresh(true);
        }
        if self.worker.is_none() {
            self.fallen_back = true;
        }
    }

    fn handle_run_outcome(
        &mut self,
        res: Result<VitestRunOutcome, VitestDriverError>,
        router: &CoverageRouter,
    ) -> Option<SiteRunOutcome> {
        match res {
            Ok(VitestRunOutcome::Completed {
                passed: true,
                dirty: false,
                seconds,
                ..
            }) => Some(SiteRunOutcome {
                status: "survived".into(),
                label: "SURVIVED",
                seconds,
            }),
            Ok(VitestRunOutcome::Completed {
                passed: false,
                dirty: false,
                seconds,
                failing_spec_rel,
                ..
            }) => {
                if let Some(spec_rel) = failing_spec_rel {
                    router.record_killer(&spec_rel);
                }
                Some(SiteRunOutcome {
                    status: "killed".into(),
                    label: "KILLED",
                    seconds,
                })
            }
            Ok(VitestRunOutcome::TimedOut { seconds }) => {
                // Worker was killed on timeout; record distinct non-passing `timeout` status.
                self.worker = None;
                Some(SiteRunOutcome {
                    status: "timeout".into(),
                    label: "TIMEOUT",
                    seconds,
                })
            }
            // Driver/IPC/dirty errors must NEVER be classified as KILLED -> restart or fall back.
            Ok(VitestRunOutcome::Completed { dirty: true, .. }) | Err(_) => {
                if let Some(w) = self.worker.take() {
                    w.close();
                }
                None
            }
        }
    }

    fn run_site_routed<R: Runner>(
        &mut self,
        runner: &R,
        site: &Site,
        ctx: &SiteRunCtx<'_>,
        route_specs: Option<&[RouteSpec]>,
    ) -> SiteRunOutcome {
        let Some(destination) =
            prepare_site_mutation(&self.worker_root, site, ctx.relative, ctx.file_key, ctx.original)
        else {
            return SiteRunOutcome {
                status: "survived".into(),
                label: "SURVIVED",
                seconds: 0.0,
            };
        };
        self.mutated_any = true;

        if !self.fallen_back {
            if self.worker.is_none() {
                self.worker = self.spawn_fresh(true);
            }
            if let Some(worker) = self.worker.as_mut() {
                let res = worker.run_mutant_routed(
                    ctx.relative,
                    &destination,
                    self.mutant_timeout,
                    route_specs,
                );
                if let Some(outcome) = self.handle_run_outcome(res, ctx.router) {
                    return outcome;
                }
                self.restarts += 1;
                if self.restarts > MAX_WORKER_RESTARTS {
                    self.fallen_back = true;
                }
            } else {
                self.fallen_back = true;
            }
        }

        let _ = std::fs::write(&destination, ctx.original);
        let cfg = MutantRunConfig {
            root: &self.worker_root,
            original: ctx.original,
            command: &self.fallback,
            cwd: &self.work_dir,
            timeout: self.mutant_timeout,
            file_key: ctx.file_key,
        };
        execute_site_impl(&self.worker_root, site, ctx.relative, runner, &cfg, &self.work_dir, false)
    }
}

struct SlotBuildSpec<'a> {
    effective_workers: usize,
    root_resolved: &'a Path,
    cwd: &'a Path,
    active_config: &'a VitestConfig,
    active_fallback: &'a Command,
    unfiltered_fallback: &'a Command,
    boot_timeout: f64,
    mutant_timeout: f64,
    verbose: bool,
}

fn build_worker_slots(
    pool: &mut ReusableVitestPool,
    worker0: VitestWorker,
    spec: &SlotBuildSpec<'_>,
) -> Vec<VitestWorkerSlot> {
    let mut slots = Vec::with_capacity(spec.effective_workers);
    let mut w0_slot = Some(worker0);
    for idx in 0..spec.effective_workers {
        let w_root = pool.overlays[idx].clone();
        let w_dir = mapped_cwd(&w_root, spec.root_resolved, spec.cwd);
        let (worker_opt, needs_retarget, restore_files) = if idx == 0 {
            (w0_slot.take(), false, Vec::new())
        } else {
            let existing = pool.workers[idx].take();
            let needs_rt = existing.is_some();
            (existing, needs_rt, pool.take_restore_files(idx))
        };
        slots.push(VitestWorkerSlot {
            idx,
            driver_path: pool.driver_path.clone(),
            worker_root: w_root,
            work_dir: w_dir,
            config: spec.active_config.clone(),
            fallback: spec.active_fallback.clone(),
            unfiltered_fallback: spec.unfiltered_fallback.clone(),
            boot_timeout: spec.boot_timeout,
            mutant_timeout: spec.mutant_timeout,
            verbose: spec.verbose,
            worker: worker_opt,
            needs_retarget,
            restore_files,
            restarts: 0,
            fallen_back: false,
            mutated_any: false,
        });
    }
    slots
}

fn execute_routed_site<R: Runner>(
    slot: &mut VitestWorkerSlot,
    runner: &R,
    local_idx: usize,
    site: &Site,
    ctx: &SiteRunCtx<'_>,
) -> SiteRunOutcome {
    match ctx.router.route_for_site(local_idx) {
        SiteRoute::NotCoveredInTier | SiteRoute::NotInfectedInTier => SiteRunOutcome {
            status: "survived".into(),
            label: "SURVIVED",
            seconds: 0.0,
        },
        SiteRoute::AllInTier => slot.run_site_routed(runner, site, ctx, None),
        SiteRoute::Scoped(routes) => slot.run_site_routed(runner, site, ctx, Some(&routes)),
    }
}

fn run_slot_worker_loop<'s, R: Runner>(
    slot: &mut VitestWorkerSlot,
    queue: &Mutex<VecDeque<(usize, &'s Site)>>,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
    runner: &R,
    ctx: &SiteRunCtx<'_>,
) {
    loop {
        if queue.lock().expect("queue lock").is_empty() {
            break;
        }
        if slot.worker.is_none() || slot.needs_retarget {
            slot.ensure_ready_before_pop();
        }
        let Some((local_idx, site)) = queue.lock().expect("queue lock").pop_front() else {
            break;
        };
        if runner.is_verbose() {
            eprintln!("{}:{} {}", ctx.file_key, site.line, site.description());
        }
        let outcome = execute_routed_site(slot, runner, local_idx, site, ctx);
        if outcome.status == "killed" || outcome.status == "timeout" || ctx.is_final_tier {
            ctx.tracker.record(site, outcome);
        } else {
            survivors.lock().expect("survivors lock").push((local_idx, site));
        }
    }
}

fn run_tier_sites<'s, R: Runner + Sync>(
    slots: &mut [VitestWorkerSlot],
    remaining_sites: &[&'s Site],
    runner: &R,
    ctx: &SiteRunCtx<'_>,
) -> Vec<&'s Site> {
    let queue: Mutex<VecDeque<(usize, &'s Site)>> =
        Mutex::new(remaining_sites.iter().copied().enumerate().collect());
    let survivors: Mutex<Vec<(usize, &'s Site)>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for slot in slots.iter_mut() {
            let q_ref = &queue;
            let surv_ref = &survivors;
            scope.spawn(move || run_slot_worker_loop(slot, q_ref, surv_ref, runner, ctx));
        }
    });

    let mut next_rem = survivors.into_inner().expect("survivors unwrap");
    next_rem.sort_by_key(|(idx, _)| *idx);
    next_rem.into_iter().map(|(_, s)| s).collect()
}

fn return_slots_to_pool(
    pool: &mut ReusableVitestPool,
    slots: Vec<VitestWorkerSlot>,
    relative: &str,
    original: &[u8],
) {
    for mut slot in slots {
        if slot.mutated_any {
            let dest = pool.overlays[slot.idx].join(relative);
            let _ = std::fs::write(&dest, original);
            pool.mark_restored_file(slot.idx, relative);
        }
        if let Some(w) = slot.worker.take() {
            pool.workers[slot.idx] = Some(w);
        }
    }
}

fn merge_extra_importers(
    pool: &mut ReusableVitestPool,
    overlay_importers: &mut HashSet<String>,
    extras: &HashSet<String>,
    target: OverlayTarget<'_>,
) -> std::io::Result<()> {
    let mut added_any = false;
    for imp in extras {
        if overlay_importers.insert(imp.clone()) {
            added_any = true;
        }
    }
    if added_any {
        pool.ensure_overlays_for_file(pool.overlays.len(), target, overlay_importers)?;
    }
    Ok(())
}

struct TierRunEnv<'a> {
    req: &'a FileExecutionRequest<'a>,
    target: OverlayTarget<'a>,
    fallback: &'a Command,
    unfiltered_fallback: &'a Command,
    boot_timeout: f64,
    batch_targets: &'a [BatchProbeTarget],
}

struct TierStep<'a> {
    idx: usize,
    is_final: bool,
    config: &'a VitestConfig,
    importers: &'a HashSet<String>,
}

struct TierRuntime<'a, R> {
    runner: &'a R,
    baselines: &'a mut BaselineCache,
    tracker: &'a ProgressTracker<'a>,
}

struct TierDispatch<'a, 's> {
    is_final: bool,
    overlay_importers: &'a HashSet<String>,
    remaining_sites: &'a [&'s Site],
    active_config: &'a VitestConfig,
    active_fallback: &'a Command,
}

fn dispatch_tier_sites<'s, R: Runner + Sync>(
    pool: &mut ReusableVitestPool,
    worker0: VitestWorker,
    baseline: &TierBaselineOutput,
    dispatch: &TierDispatch<'_, 's>,
    env: &TierRunEnv<'_>,
    rt: &TierRuntime<'_, R>,
) -> Result<Vec<&'s Site>, SessionFailure> {
    let mutant_timeout = match env.req.timeout_policy.validate_against_baseline(baseline.seconds) {
        Ok(t) => t,
        Err(message) => {
            pool.workers[0] = Some(worker0);
            return Err(SessionFailure::TimeoutCapTooLow { message });
        }
    };

    let router = CoverageRouter::build(baseline.probe_plan.as_ref(), &baseline.diagnostics);
    let warm_total = 1 + (1..pool.workers.len())
        .filter(|&i| pool.workers[i].is_some())
        .count();
    let effective_workers = choose_effective_workers(
        dispatch.remaining_sites.len(),
        env.req.max_workers,
        warm_total,
        baseline.seconds,
        pool.boot_seconds,
    );

    if effective_workers > pool.overlays.len()
        && let Err(err) = pool.ensure_overlays_for_file(
            effective_workers,
            env.target,
            dispatch.overlay_importers,
        )
    {
        pool.workers[0] = Some(worker0);
        return Err(SessionFailure::OverlayError(err));
    }

    let slot_spec = SlotBuildSpec {
        effective_workers,
        root_resolved: env.target.root_resolved,
        cwd: env.target.cwd,
        active_config: dispatch.active_config,
        active_fallback: dispatch.active_fallback,
        unfiltered_fallback: env.unfiltered_fallback,
        boot_timeout: env.boot_timeout,
        mutant_timeout,
        verbose: rt.runner.is_verbose(),
    };
    let mut slots = build_worker_slots(pool, worker0, &slot_spec);
    let site_ctx = SiteRunCtx {
        relative: env.target.relative,
        file_key: env.req.file_key,
        original: env.req.original,
        router: &router,
        tracker: rt.tracker,
        is_final_tier: dispatch.is_final,
    };
    let next_remaining = run_tier_sites(&mut slots, dispatch.remaining_sites, rt.runner, &site_ctx);
    return_slots_to_pool(pool, slots, env.target.relative, env.req.original);
    Ok(next_remaining)
}

fn execute_single_tier<'s, R: Runner + Sync>(
    pool: &mut ReusableVitestPool,
    step: &TierStep<'_>,
    overlay_importers: &mut HashSet<String>,
    remaining_sites: &[&'s Site],
    env: &TierRunEnv<'_>,
    rt: &mut TierRuntime<'_, R>,
) -> Result<Vec<&'s Site>, SessionFailure> {
    if step.idx > 0 {
        merge_extra_importers(pool, overlay_importers, step.importers, env.target)
            .map_err(SessionFailure::OverlayError)?;
    }

    let mut active_config = step.config.clone();
    let mut active_fallback = env.fallback.clone();
    let work_dir_0 = mapped_cwd(&pool.overlays[0], env.target.root_resolved, env.target.cwd);
    let w0_args = Worker0Args {
        work_dir: &work_dir_0,
        unfiltered_fallback: env.unfiltered_fallback,
        boot_timeout: env.boot_timeout,
        verbose: rt.runner.is_verbose(),
    };
    let worker0 = acquire_tier_worker0(pool, &w0_args, &mut active_config, &mut active_fallback)?;

    if active_config.test_filters.is_empty()
        && overlay_importers.len() < env.req.importers.len()
        && let Err(err) =
            merge_extra_importers(pool, overlay_importers, env.req.importers, env.target)
    {
        pool.workers[0] = Some(worker0);
        return Err(SessionFailure::OverlayError(err));
    }

    let mut worker0_opt = Some(worker0);
    let base_req = TierBaselineReq {
        tier_idx: step.idx,
        remaining_sites,
        active_config: &active_config,
        active_fallback: &active_fallback,
    };
    let baseline = run_tier_baseline(pool, &mut worker0_opt, env, &base_req, rt.baselines)?;
    let worker0 = worker0_opt.expect("worker0 present after baseline");

    let dispatch = TierDispatch {
        is_final: step.is_final,
        overlay_importers,
        remaining_sites,
        active_config: &active_config,
        active_fallback: &active_fallback,
    };
    dispatch_tier_sites(pool, worker0, &baseline, &dispatch, env, rt)
}

/// Persistent Vitest plan configuration passed from `workers::execute_file_plan`.
pub(crate) struct VitestPlanInput<'a> {
    pub config: &'a VitestConfig,
    pub fallback: &'a Command,
    pub unfiltered_fallback: &'a Command,
    pub cwd: &'a Path,
}

/// Pre-computed per-file session state and reusable pool handle owned by `WorkerContext`.
pub(crate) struct SessionResources<'a> {
    pub pool: &'a mut Option<ReusableVitestPool>,
    pub persistent_disabled: &'a mut bool,
    pub tiers: &'a [VitestConfig],
    pub tier_overlays: &'a [HashSet<String>],
    pub batch_targets: &'a [BatchProbeTarget],
}

fn ensure_pool<'a>(
    slot: &'a mut Option<ReusableVitestPool>,
    root_resolved: &Path,
    key: PoolKey,
) -> std::io::Result<&'a mut ReusableVitestPool> {
    if !slot.as_ref().is_some_and(|p| p.key == key) {
        *slot = None;
        *slot = Some(ReusableVitestPool::create(root_resolved, key)?);
    }
    Ok(slot.as_mut().expect("reusable pool initialized"))
}

fn run_all_tiers<R: Runner + Sync>(
    pool: &mut ReusableVitestPool,
    tiers: &[VitestConfig],
    tier_overlays: &[HashSet<String>],
    overlay_importers: &mut HashSet<String>,
    env: &TierRunEnv<'_>,
    rt: &mut TierRuntime<'_, R>,
) -> Result<(), SessionFailure> {
    let mut remaining_sites: Vec<&Site> = env.req.selected.iter().collect();
    for (idx, tier_cfg) in tiers.iter().enumerate() {
        if remaining_sites.is_empty() {
            break;
        }
        let step = TierStep {
            idx,
            is_final: idx + 1 == tiers.len(),
            config: tier_cfg,
            importers: &tier_overlays[idx],
        };
        remaining_sites =
            execute_single_tier(pool, &step, overlay_importers, &remaining_sites, env, rt)?;
    }
    Ok(())
}

fn handle_session_failure<R: Runner + Sync>(
    err: SessionFailure,
    req: &FileExecutionRequest<'_>,
    plan: &VitestPlanInput<'_>,
    resources: &mut SessionResources<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
) -> PlanExecutionOutcome {
    match err {
        SessionFailure::TimeoutCapTooLow { message } => {
            PlanExecutionOutcome::TimeoutCapTooLow { message }
        }
        SessionFailure::BaselineFailed {
            command_display,
            output_tail,
        } => PlanExecutionOutcome::BaselineFailed {
            command_display,
            output_tail,
        },
        SessionFailure::OverlayError(io_err) => PlanExecutionOutcome::OverlayError(io_err),
        SessionFailure::FallbackToSubprocess {
            reason,
            record_cwd_disable,
            fallback,
        } => {
            *resources.pool = None;
            eprintln!(
                "[mutator] WARN: persistent Vitest unavailable ({reason}); falling back to subprocess."
            );
            if record_cwd_disable {
                *resources.persistent_disabled = true;
            }
            execute_subprocess_plan(
                req,
                runner,
                baselines,
                &fallback,
                plan.cwd,
                plan.config.config_file.as_deref(),
            )
        }
    }
}

/// Execute a Vitest persistent session plan with tiered routing, `R ∩ F` overlays, and cross-file pool reuse.
pub(crate) fn execute_vitest_persistent_plan<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    plan: &VitestPlanInput<'_>,
    resources: &mut SessionResources<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
) -> PlanExecutionOutcome {
    if !runner.allows_persistent_sessions() || *resources.persistent_disabled {
        return execute_subprocess_plan(
            req,
            runner,
            baselines,
            plan.fallback,
            plan.cwd,
            plan.config.config_file.as_deref(),
        );
    }

    let root_resolved = resolve_path(req.root);
    let Some(relative) = relative_posix(req.source, &root_resolved) else {
        return PlanExecutionOutcome::OverlayError(std::io::Error::other(
            "source is outside project root",
        ));
    };

    let target = OverlayTarget {
        root_resolved: &root_resolved,
        relative: &relative,
        original: req.original,
        cwd: plan.cwd,
        extra_config: plan.config.config_file.as_deref(),
    };
    let mut overlay_importers = resources
        .tier_overlays
        .first()
        .cloned()
        .unwrap_or_else(|| req.importers.clone());

    let pool_key = PoolKey::from_config(&root_resolved, plan.cwd, plan.config);
    let pool = match ensure_pool(resources.pool, &root_resolved, pool_key) {
        Ok(p) => p,
        Err(err) => return PlanExecutionOutcome::OverlayError(err),
    };

    let initial_overlays = pool.live_worker_count().max(1);
    if let Err(err) = pool.ensure_overlays_for_file(initial_overlays, target, &overlay_importers) {
        return PlanExecutionOutcome::OverlayError(err);
    }

    let requested_workers = worker_count(req.selected.len(), req.max_workers);
    let tracker = ProgressTracker::new(
        req.file_key,
        req.selected.len(),
        requested_workers,
        None,
        Some("vitest-persistent"),
        req.checkpoint,
    );
    let env = TierRunEnv {
        req,
        target,
        fallback: plan.fallback,
        unfiltered_fallback: plan.unfiltered_fallback,
        boot_timeout: req.timeout_policy.persistent_boot(),
        batch_targets: resources.batch_targets,
    };

    let mut rt = TierRuntime {
        runner,
        baselines,
        tracker: &tracker,
    };
    if let Err(err) = run_all_tiers(
        pool,
        resources.tiers,
        resources.tier_overlays,
        &mut overlay_importers,
        &env,
        &mut rt,
    ) {
        return handle_session_failure(err, req, plan, resources, runner, baselines);
    }

    let mut outcomes = HashMap::new();
    tracker.finish(&mut outcomes);
    PlanExecutionOutcome::Completed {
        outcomes,
        killers: HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vitest::VitestLauncher;

    fn sample_config(filters: Vec<String>, source: FilterSource) -> VitestConfig {
        VitestConfig {
            test_filters: filters,
            filter_source: source,
            related_source: None,
            launcher: VitestLauncher::VitestCli,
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
        }
    }

    #[test]
    fn build_execution_tiers_respects_depth2_default_full_graph_and_explicit() {
        let tiered = TieredSpecs {
            tier0_colocated: vec!["a.spec.ts".into()],
            tier1_direct: vec!["b.spec.ts".into()],
            tier2_depth2: vec!["c.spec.ts".into()],
            tier3_deep: vec!["d.spec.ts".into()],
        };
        let import_cfg = sample_config(vec!["a.spec.ts".into()], FilterSource::ImportGraph);
        let default_tiers = build_execution_tiers(Some(&tiered), &import_cfg, false);
        assert_eq!(default_tiers.len(), 3);
        assert_eq!(default_tiers[2].test_filters, vec!["c.spec.ts"]);

        let full_tiers = build_execution_tiers(Some(&tiered), &import_cfg, true);
        assert_eq!(full_tiers.len(), 3);
        assert_eq!(full_tiers[2].test_filters, vec!["c.spec.ts", "d.spec.ts"]);

        let explicit_cfg = sample_config(vec!["only.spec.ts".into()], FilterSource::Explicit);
        let explicit_tiers = build_execution_tiers(Some(&tiered), &explicit_cfg, true);
        assert_eq!(explicit_tiers.len(), 1);
        assert_eq!(explicit_tiers[0].test_filters, vec!["only.spec.ts"]);
    }

    #[test]
    fn choose_effective_workers_applies_adaptive_single_worker_skip() {
        // 4 sites * 0.5s = 2.0s < 1.5 * 5.0s = 7.5s -> keep 1 warm worker
        assert_eq!(choose_effective_workers(4, Some(2), 1, 0.5, 5.0), 1);
        // 17 sites * 2.0s = 34.0s >= 7.5s -> scale to 2 workers
        assert_eq!(choose_effective_workers(17, Some(2), 1, 2.0, 5.0), 2);
        // Already warm 2 workers -> keep 2 even for 2 sites
        assert_eq!(choose_effective_workers(2, Some(2), 2, 0.5, 5.0), 2);
    }

    #[test]
    fn interpret_baseline_and_slot_timeout_never_classify_timeout_or_error_as_killed() {
        let fb = Command::Argv(vec!["vitest".into()]);
        let key = (vec!["vitest".into()], ".".into());
        let mut baselines = BaselineCache::new();
        let mut w0: Option<VitestWorker> = None;

        assert!(matches!(
            interpret_baseline_result(
                Ok(VitestRunOutcome::Completed {
                    passed: true,
                    seconds: 1.2,
                    failed_tests: 0,
                    total_tests: 2,
                    dirty: false,
                    unhandled_errors: 0,
                    output_tail: String::new(),
                    failing_spec_rel: None,
                    failing_test_ids: Vec::new(),
                    failing_spec_rels: Vec::new(),
                    spec_diagnostics: Vec::new(),
                }),
                &mut w0,
                key.clone(),
                &fb,
                false,
                &mut baselines,
            ),
            Ok((s, _)) if (s - 1.2).abs() < f64::EPSILON
        ));
        // Zero executed tests without pass_with_no_tests falls back instead of false PASS.
        assert!(matches!(
            interpret_baseline_result(
                Ok(VitestRunOutcome::Completed {
                    passed: true,
                    seconds: 0.2,
                    failed_tests: 0,
                    total_tests: 0,
                    dirty: false,
                    unhandled_errors: 0,
                    output_tail: String::new(),
                    failing_spec_rel: None,
                    failing_test_ids: Vec::new(),
                    failing_spec_rels: Vec::new(),
                    spec_diagnostics: Vec::new(),
                }),
                &mut w0,
                key.clone(),
                &fb,
                false,
                &mut baselines,
            ),
            Err(SessionFailure::FallbackToSubprocess { record_cwd_disable: false, .. })
        ));
        assert!(
            interpret_baseline_result(
                Ok(VitestRunOutcome::Completed {
                    passed: true,
                    seconds: 0.2,
                    failed_tests: 0,
                    total_tests: 0,
                    dirty: false,
                    unhandled_errors: 0,
                    output_tail: String::new(),
                    failing_spec_rel: None,
                    failing_test_ids: Vec::new(),
                    failing_spec_rels: Vec::new(),
                    spec_diagnostics: Vec::new(),
                }),
                &mut w0,
                key.clone(),
                &fb,
                true,
                &mut baselines,
            )
            .is_ok()
        );
        assert!(matches!(
            interpret_baseline_result(
                Ok(VitestRunOutcome::Completed {
                    passed: false,
                    seconds: 0.9,
                    failed_tests: 1,
                    total_tests: 1,
                    dirty: false,
                    unhandled_errors: 0,
                    output_tail: "failed assertion".into(),
                    failing_spec_rel: None,
                    failing_test_ids: Vec::new(),
                    failing_spec_rels: Vec::new(),
                    spec_diagnostics: Vec::new(),
                }),
                &mut w0,
                key.clone(),
                &fb,
                false,
                &mut baselines,
            ),
            Err(SessionFailure::BaselineFailed { .. })
        ));
        assert!(matches!(
            interpret_baseline_result(
                Ok(VitestRunOutcome::TimedOut { seconds: 10.0 }),
                &mut w0,
                key.clone(),
                &fb,
                false,
                &mut baselines,
            ),
            Err(SessionFailure::FallbackToSubprocess { record_cwd_disable: false, .. })
        ));
        assert!(matches!(
            interpret_baseline_result(
                Err(VitestDriverError::BootTimeout { seconds: 5.0 }),
                &mut w0,
                key,
                &fb,
                false,
                &mut baselines,
            ),
            Err(SessionFailure::FallbackToSubprocess { record_cwd_disable: true, .. })
        ));

        let mut slot = VitestWorkerSlot {
            idx: 0,
            driver_path: PathBuf::from("driver.mjs"),
            worker_root: PathBuf::from("."),
            work_dir: PathBuf::from("."),
            config: sample_config(Vec::new(), FilterSource::Unfiltered),
            fallback: fb.clone(),
            unfiltered_fallback: fb,
            boot_timeout: 5.0,
            mutant_timeout: 5.0,
            verbose: false,
            worker: None,
            needs_retarget: false,
            restore_files: Vec::new(),
            restarts: 0,
            fallen_back: false,
            mutated_any: false,
        };
        let router = CoverageRouter::build(None, &[]);
        // Mutant timeout MUST record distinct non-passing `timeout` status, NOT `killed`!
        let to = slot
            .handle_run_outcome(Ok(VitestRunOutcome::TimedOut { seconds: 3.5 }), &router)
            .expect("TimedOut produces explicit timeout outcome");
        assert_eq!(to.status, "timeout");
        assert_eq!(to.label, "TIMEOUT");
        // Driver/IPC/dirty errors MUST return None (triggering restart/fallback), NEVER `killed`!
        assert!(
            slot.handle_run_outcome(
                Ok(VitestRunOutcome::Completed {
                    passed: false,
                    seconds: 0.1,
                    failed_tests: 0,
                    total_tests: 0,
                    dirty: true,
                    unhandled_errors: 0,
                    output_tail: "crash".into(),
                    failing_spec_rel: None,
                    failing_test_ids: Vec::new(),
                    failing_spec_rels: Vec::new(),
                    spec_diagnostics: Vec::new(),
                }),
                &router,
            )
            .is_none()
        );
        assert!(
            slot.handle_run_outcome(
                Err(VitestDriverError::ProtocolError {
                    detail: "eof".into(),
                    output_tail: String::new(),
                }),
                &router,
            )
            .is_none()
        );
    }
}
