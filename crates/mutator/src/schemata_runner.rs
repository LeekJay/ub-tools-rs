//! Production zero-overlay in-memory Vitest Mutant Schemata execution engine.
//!
//! Integrates full P0 + P1 + P2 synergy:
//! - Zero `target/mutation-workers` disk overlays via Vite's in-memory `transform` hook.
//! - Alias-aware tiered `ImportGraph` escalation (`depth<=1` -> `depth<=2`, or `--full-graph`),
//!   `PreserveOrderSequencer`, and baseline expression-level hit-probe per-test routing.
//! - Cross-file persistent worker reuse (`ReusableSchemataPool` + `set_schemata_files`) and
//!   shared multi-file batch Schemata compilation + baseline probe caching.
//! - P0 safety guards: `TimeoutPolicy::validate_against_baseline` (`exit 2`), distinct `"timeout"`
//!   status (`exit 3`, never `KILLED`), `total_tests == 0` guard, adaptive 1-worker skip, and
//!   direct `node.exe` spawning without parallel W1 prewarm.
//! - Hardened P2 safety guards: `isolate: false` + generic state guard + end-of-worker baseline
//!   canary auto-fallback to `isolate: true`, plus non-kill isolated/subprocess retry on driver/IPC
//!   errors.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::import_graph::{has_js_extension, importers_of};
use crate::model::Site;
use crate::overlay::{
    FileExecutionRequest, PlanExecutionOutcome, SiteRunOutcome, WorkerOverlaySpec,
    apply_site_bytes, create_workers_with_extras, delete_tree, mapped_cwd, outcome_from_command,
    prepare_site_mutation, tail_lines,
};
use crate::path_util::{relative_posix, resolve_path};
use crate::probe::{BatchProbeTarget, ProbePlan};
use crate::routing::{CoverageRouter, PackedBatch, PackedSiteEntry, SiteRoute, pack_disjoint_sites};
use crate::runner::{BaselineCache, BaselineKey, Command, Runner, SchemataMode, display_command};
use crate::schemata::{SchemataPlan, SchemataSiteMode, compile_schemata_with_offset};
use crate::vitest::{
    FilterSource, RetargetOutcome, RouteSpec, RunScript, SchemataFileSpec, SchemataInit,
    SpawnOutcome, SpecDiag, VitestConfig, VitestDriverError, VitestRunOutcome, VitestWorker,
    WorkerSpawnSpec, ensure_probe_setup_in, write_run_script,
};
use crate::vitest_session::{
    PoolKey, can_widen_filter, choose_effective_workers,
};

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = delete_tree(&self.0);
    }
}

pub(crate) enum SchemataExecution {
    Done(PlanExecutionOutcome),
    Unavailable {
        reason: String,
        record_cwd_disable: bool,
    },
}

pub(crate) struct SchemataPlanArgs<'a> {
    pub req: &'a FileExecutionRequest<'a>,
    pub config: &'a VitestConfig,
    pub fallback: &'a Command,
    pub unfiltered_fallback: &'a Command,
    pub cwd: &'a Path,
}

pub(crate) struct SchemataResources<'a> {
    pub pool: &'a mut Option<ReusableSchemataPool>,
    pub tiers: &'a [VitestConfig],
    pub batch_targets: &'a [BatchProbeTarget],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SchemataPoolKey {
    base: PoolKey,
    force_isolate: bool,
}

struct SchemataWorkerState {
    worker: VitestWorker,
    loaded_files_sig: Vec<String>,
    loaded_filters: Vec<String>,
    loaded_related: Option<String>,
    isolate: bool,
}

#[derive(Clone)]
struct CachedSchemataBatch {
    seconds: f64,
    diagnostics: Vec<SpecDiag>,
    file_specs: Vec<SchemataFileSpec>,
    plans_by_rel: HashMap<String, SchemataPlan>,
    loaded_files_sig: Vec<String>,
}

/// Reusable persistent zero-overlay Vitest Schemata pool (lives across files in the same package).
pub(crate) struct ReusableSchemataPool {
    key: SchemataPoolKey,
    scratch_dir: PathBuf,
    driver_path: PathBuf,
    probe_setup_path: Option<PathBuf>,
    fs_cache_path: String,
    workers: Vec<Option<SchemataWorkerState>>,
    isolate_effective: bool,
    boot_seconds: f64,
    cached_batch_baselines: HashMap<BaselineKey, CachedSchemataBatch>,
}

impl std::fmt::Debug for ReusableSchemataPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReusableSchemataPool")
            .field("scratch_dir", &self.scratch_dir)
            .field("live_workers", &self.live_worker_count())
            .field("isolate_effective", &self.isolate_effective)
            .finish()
    }
}

impl Drop for ReusableSchemataPool {
    fn drop(&mut self) {
        for slot in &mut self.workers {
            if let Some(state) = slot.take() {
                state.worker.close();
            }
        }
        let _ = delete_tree(&self.scratch_dir);
    }
}

impl ReusableSchemataPool {
    fn create(root_resolved: &Path, key: SchemataPoolKey) -> std::io::Result<Self> {
        let scratch_dir = std::env::temp_dir().join(format!(
            "mutator-schemata-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&scratch_dir)?;
        let driver_path = match write_run_script(&scratch_dir, RunScript::Driver) {
            Ok(p) => p,
            Err(err) => {
                let _ = delete_tree(&scratch_dir);
                return Err(err);
            }
        };
        Ok(Self {
            isolate_effective: key.force_isolate,
            key,
            scratch_dir,
            driver_path,
            probe_setup_path: None,
            fs_cache_path: schemata_fs_cache_path(root_resolved),
            workers: vec![None],
            boot_seconds: 0.0,
            cached_batch_baselines: HashMap::new(),
        })
    }

    fn live_worker_count(&self) -> usize {
        self.workers.iter().filter(|w| w.is_some()).count()
    }

    fn ensure_slot_capacity(&mut self, count: usize) {
        if self.workers.len() < count {
            self.workers.resize_with(count, || None);
        }
    }

    fn ensure_probe_setup(&mut self) -> std::io::Result<PathBuf> {
        ensure_probe_setup_in(&self.scratch_dir, &mut self.probe_setup_path)
    }

    fn cache_root_for(&self, idx: usize) -> PathBuf {
        self.scratch_dir.join(format!("cache-{idx}"))
    }
}

struct CompiledSchemataBundle {
    root_resolved: PathBuf,
    relative: String,
    target_abs_posix: String,
    plan: SchemataPlan,
    file_specs: Vec<SchemataFileSpec>,
    loaded_files_sig: Vec<String>,
    batch_plans: Option<HashMap<String, SchemataPlan>>,
}

struct SpawnSchemataSpec<'a> {
    driver_path: &'a Path,
    cache_root: &'a Path,
    work_dir: &'a Path,
    fs_cache_path: &'a str,
    file_specs: &'a [SchemataFileSpec],
    loaded_files_sig: &'a [String],
    unfiltered_fallback: &'a Command,
    boot_timeout: f64,
    verbose: bool,
    isolate: bool,
    prune_projects: bool,
}

enum TierFailure {
    BaselineFailed {
        command_display: String,
        output_tail: String,
    },
    TimeoutCapTooLow {
        message: String,
    },
    Unavailable {
        reason: String,
        record_cwd_disable: bool,
    },
}

struct TierBaselineReady {
    worker0: SchemataWorkerState,
    seconds: f64,
    diagnostics: Vec<SpecDiag>,
    active_config: VitestConfig,
    active_fallback: Command,
}

type SiteItem<'a> = (usize, usize, &'a Site);
type SiteQueue<'a> = VecDeque<SiteItem<'a>>;

struct SharedTierCtx<'a, R> {
    req: &'a FileExecutionRequest<'a>,
    runner: &'a R,
    bundle: &'a CompiledSchemataBundle,
    driver_path: &'a Path,
    fs_cache_path: &'a str,
    cwd: &'a Path,
    active_fallback: &'a Command,
    unfiltered_fallback: &'a Command,
    boot_timeout: f64,
    mutant_timeout: f64,
    isolate_effective: bool,
    is_final_tier: bool,
    router: &'a CoverageRouter,
    outcomes: &'a Mutex<HashMap<String, String>>,
    killers: &'a Mutex<HashMap<String, String>>,
    done_counter: &'a AtomicUsize,
    canary_triggered_isolate: &'a AtomicBool,
}

struct SlotRuntime {
    idx: usize,
    worker: Option<SchemataWorkerState>,
    cache_root: PathBuf,
    cfg_local: VitestConfig,
}

struct KilledRecord<'a> {
    orig_idx: usize,
    site: &'a Site,
    route: Option<Vec<RouteSpec>>,
}

struct SlotCanaryTrack<'a> {
    killed_while_noiso: Vec<KilledRecord<'a>>,
    executed_specs: HashSet<String>,
    used_all_in_tier: bool,
}

fn schemata_fs_cache_path(root: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(root.to_string_lossy().as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    std::env::temp_dir()
        .join(format!("mutator-vitest-fs-cache-{}", &hex[..12]))
        .to_string_lossy()
        .replace('\\', "/")
}

fn ensure_schemata_pool<'a>(
    slot: &'a mut Option<ReusableSchemataPool>,
    root_resolved: &Path,
    key: SchemataPoolKey,
) -> std::io::Result<&'a mut ReusableSchemataPool> {
    if !slot.as_ref().is_some_and(|p| p.key == key) {
        *slot = None;
        *slot = Some(ReusableSchemataPool::create(root_resolved, key)?);
    }
    Ok(slot.as_mut().expect("reusable schemata pool initialized"))
}

fn build_schemata_init(
    fs_cache_path: &str,
    files: &[SchemataFileSpec],
    isolate: bool,
    prune_projects: bool,
) -> SchemataInit {
    SchemataInit {
        shared_vite_server: true,
        prune_projects,
        fs_module_cache: true,
        fs_module_cache_path: Some(fs_cache_path.to_string()),
        files: files.to_vec(),
        isolate,
        persistent_pool: !isolate,
    }
}

fn sorted_file_sig(files: &[SchemataFileSpec]) -> Vec<String> {
    let mut sig: Vec<String> = files.iter().map(|f| f.target_file_rel.clone()).collect();
    sig.sort();
    sig
}

fn try_compile_batch_bundle(
    root_resolved: &Path,
    relative: &str,
    target_abs_posix: &str,
    batch_targets: &[BatchProbeTarget],
) -> Option<CompiledSchemataBundle> {
    let mut plans_by_rel = HashMap::with_capacity(batch_targets.len());
    let mut file_specs = Vec::with_capacity(batch_targets.len());
    let mut next_offset = 0usize;
    for target in batch_targets {
        let src_str = std::str::from_utf8(&target.original).ok()?;
        let plan = compile_schemata_with_offset(
            src_str,
            target.language,
            &target.rel,
            &target.selected,
            next_offset,
        )
        .ok()?;
        next_offset += target.selected.len();
        let abs_posix = resolve_path(&root_resolved.join(&target.rel))
            .to_string_lossy()
            .replace('\\', "/");
        file_specs.push(SchemataFileSpec {
            target_file_rel: target.rel.clone(),
            target_file_abs: abs_posix,
            schemata_source: plan.transformed_source.clone(),
        });
        plans_by_rel.insert(target.rel.clone(), plan);
    }
    let current_plan = plans_by_rel.get(relative)?.clone();
    let loaded_files_sig = sorted_file_sig(&file_specs);
    Some(CompiledSchemataBundle {
        root_resolved: root_resolved.to_path_buf(),
        relative: relative.to_string(),
        target_abs_posix: target_abs_posix.to_string(),
        plan: current_plan,
        file_specs,
        loaded_files_sig,
        batch_plans: Some(plans_by_rel),
    })
}

fn compile_single_bundle(
    req: &FileExecutionRequest<'_>,
    root_resolved: &Path,
    relative: &str,
    target_abs_posix: &str,
) -> Result<CompiledSchemataBundle, SchemataExecution> {
    let source_str = std::str::from_utf8(req.original).map_err(|err| {
        SchemataExecution::Done(PlanExecutionOutcome::OverlayError(std::io::Error::other(
            format!("source is not UTF-8: {err}"),
        )))
    })?;
    let plan = compile_schemata_with_offset(source_str, req.language, relative, req.selected, 0)
        .map_err(|err| SchemataExecution::Unavailable {
            reason: format!("schemata compile unsupported: {err}"),
            record_cwd_disable: false,
        })?;
    let spec = SchemataFileSpec {
        target_file_rel: relative.to_string(),
        target_file_abs: target_abs_posix.to_string(),
        schemata_source: plan.transformed_source.clone(),
    };
    let loaded_files_sig = vec![relative.to_string()];
    Ok(CompiledSchemataBundle {
        root_resolved: root_resolved.to_path_buf(),
        relative: relative.to_string(),
        target_abs_posix: target_abs_posix.to_string(),
        plan,
        file_specs: vec![spec],
        loaded_files_sig,
        batch_plans: None,
    })
}

fn prepare_bundle(
    req: &FileExecutionRequest<'_>,
    pool: &ReusableSchemataPool,
    first_tier: &VitestConfig,
    cwd: &Path,
    batch_targets: &[BatchProbeTarget],
) -> Result<(CompiledSchemataBundle, Option<CachedSchemataBatch>), SchemataExecution> {
    let root_resolved = resolve_path(req.root);
    let Some(relative) = relative_posix(req.source, &root_resolved) else {
        return Err(SchemataExecution::Done(PlanExecutionOutcome::OverlayError(
            std::io::Error::other("source is outside project root"),
        )));
    };
    let target_abs_posix = resolve_path(req.source)
        .to_string_lossy()
        .replace('\\', "/");
    let use_batch = matches!(
        first_tier.filter_source,
        FilterSource::Explicit | FilterSource::ImportGraph
    ) && batch_targets.len() > 1
        && batch_targets.iter().any(|t| t.rel == relative);
    if use_batch {
        let bkey = (
            first_tier.baseline_identity(),
            cwd.to_string_lossy().into_owned(),
        );
        if let Some(cached) = pool.cached_batch_baselines.get(&bkey)
            && let Some(plan) = cached.plans_by_rel.get(&relative)
            && plan.site_plans.len() == req.selected.len()
        {
            let bundle = CompiledSchemataBundle {
                root_resolved,
                relative,
                target_abs_posix,
                plan: plan.clone(),
                file_specs: cached.file_specs.clone(),
                loaded_files_sig: cached.loaded_files_sig.clone(),
                batch_plans: None,
            };
            return Ok((bundle, Some(cached.clone())));
        }
        if let Some(bundle) =
            try_compile_batch_bundle(&root_resolved, &relative, &target_abs_posix, batch_targets)
        {
            return Ok((bundle, None));
        }
    }
    let bundle = compile_single_bundle(req, &root_resolved, &relative, &target_abs_posix)?;
    Ok((bundle, None))
}

fn probe_plan_from_schemata(plan: &SchemataPlan, remaining: &[(usize, &Site)]) -> ProbePlan {
    let mut site_probe_ids = Vec::with_capacity(remaining.len());
    let mut site_infection_sound = Vec::with_capacity(remaining.len());
    for &(orig_idx, _) in remaining {
        let sp = &plan.site_plans[orig_idx];
        let is_sch = sp.mode == SchemataSiteMode::Schematized;
        site_probe_ids.push(is_sch.then_some(sp.site_index));
        site_infection_sound.push(is_sch && sp.infection_sound);
    }
    let probe_count = site_probe_ids.iter().flatten().count();
    ProbePlan {
        instrumented: Vec::new(),
        site_probe_ids,
        site_infection_sound,
        probe_count,
    }
}

fn widen_worker_state(
    mut worker: VitestWorker,
    spec: &SpawnSchemataSpec<'_>,
    config: &mut VitestConfig,
    fallback: &mut Command,
) -> Result<SchemataWorkerState, VitestDriverError> {
    if can_widen_filter(config.filter_source)
        && worker.widen_to_unfiltered(spec.boot_timeout).is_ok()
    {
        config.test_filters.clear();
        config.filter_source = FilterSource::Unfiltered;
        config.related_source = None;
        *fallback = spec.unfiltered_fallback.clone();
        return Ok(SchemataWorkerState {
            worker,
            loaded_files_sig: spec.loaded_files_sig.to_vec(),
            loaded_filters: Vec::new(),
            loaded_related: None,
            isolate: spec.isolate,
        });
    }
    worker.close();
    Err(VitestDriverError::InitFailed {
        reason: "matched 0 specs in schemata worker".to_string(),
        output_tail: String::new(),
    })
}

fn spawn_schemata_worker(
    spec: &SpawnSchemataSpec<'_>,
    config: &mut VitestConfig,
    fallback: &mut Command,
) -> Result<(SchemataWorkerState, f64), VitestDriverError> {
    let init = build_schemata_init(
        spec.fs_cache_path,
        spec.file_specs,
        spec.isolate,
        spec.prune_projects,
    );
    let started = Instant::now();
    let outcome = VitestWorker::spawn_with_spec(&WorkerSpawnSpec {
        driver_path: spec.driver_path,
        worker_root: spec.cache_root,
        work_dir: spec.work_dir,
        config,
        boot_timeout: spec.boot_timeout,
        verbose: spec.verbose,
        prune_projects: spec.prune_projects,
        schemata: Some(&init),
    })?;
    let elapsed = started.elapsed().as_secs_f64();
    match outcome {
        SpawnOutcome::Ready(worker) => Ok((
            SchemataWorkerState {
                worker,
                loaded_files_sig: spec.loaded_files_sig.to_vec(),
                loaded_filters: config.test_filters.clone(),
                loaded_related: config.related_source.clone(),
                isolate: spec.isolate,
            },
            elapsed,
        )),
        SpawnOutcome::NoSpecs(worker) => {
            widen_worker_state(worker, spec, config, fallback).map(|st| (st, elapsed))
        }
    }
}

fn align_worker_isolate(
    mut state: SchemataWorkerState,
    desired_isolate: bool,
    boot_timeout: f64,
) -> Option<SchemataWorkerState> {
    if state.isolate == desired_isolate {
        return Some(state);
    }
    if desired_isolate && state.worker.switch_isolate(boot_timeout).is_ok() {
        state.isolate = true;
        return Some(state);
    }
    state.worker.close();
    None
}

fn retarget_existing_schemata(
    mut state: SchemataWorkerState,
    spec: &SpawnSchemataSpec<'_>,
    config: &mut VitestConfig,
    fallback: &mut Command,
) -> Result<(SchemataWorkerState, Option<f64>), VitestDriverError> {
    let files_match = state.loaded_files_sig == spec.loaded_files_sig;
    let filters_match =
        state.loaded_filters == config.test_filters && state.loaded_related == config.related_source;
    if files_match && filters_match {
        return Ok((state, None));
    }
    let files_arg = (!files_match).then_some(spec.file_specs);
    let filters_arg = (!filters_match).then_some(config.test_filters.as_slice());
    let related_arg = (!filters_match)
        .then_some(config.related_source.as_deref())
        .flatten();
    match state
        .worker
        .set_schemata_files(files_arg, filters_arg, related_arg, spec.boot_timeout)
    {
        Ok(RetargetOutcome::Ready) => {
            state.loaded_files_sig = spec.loaded_files_sig.to_vec();
            state.loaded_filters = config.test_filters.clone();
            state.loaded_related = config.related_source.clone();
            Ok((state, None))
        }
        Ok(RetargetOutcome::NoSpecs) => {
            widen_worker_state(state.worker, spec, config, fallback).map(|st| (st, None))
        }
        Ok(RetargetOutcome::PrunedProjectMiss) => {
            state.worker.close();
            let unpruned = SpawnSchemataSpec {
                prune_projects: false,
                ..*spec
            };
            spawn_schemata_worker(&unpruned, config, fallback).map(|(st, s)| (st, Some(s)))
        }
        Err(_) => {
            state.worker.close();
            spawn_schemata_worker(spec, config, fallback).map(|(st, s)| (st, Some(s)))
        }
    }
}

fn acquire_schemata_worker(
    existing: Option<SchemataWorkerState>,
    spec: &SpawnSchemataSpec<'_>,
    config: &mut VitestConfig,
    fallback: &mut Command,
) -> Result<(SchemataWorkerState, Option<f64>), VitestDriverError> {
    if let Some(state) = existing
        && let Some(aligned) = align_worker_isolate(state, spec.isolate, spec.boot_timeout)
    {
        return retarget_existing_schemata(aligned, spec, config, fallback);
    }
    spawn_schemata_worker(spec, config, fallback).map(|(st, s)| (st, Some(s)))
}

fn is_valid_passing_baseline(
    res: &Result<VitestRunOutcome, VitestDriverError>,
    pass_with_no_tests: bool,
) -> bool {
    matches!(
        res,
        Ok(VitestRunOutcome::Completed {
            passed: true,
            total_tests,
            ..
        }) if *total_tests > 0 || pass_with_no_tests
    )
}

fn classify_baseline_outcome(
    worker0: SchemataWorkerState,
    res: Result<VitestRunOutcome, VitestDriverError>,
    active_config: VitestConfig,
    active_fallback: Command,
    bkey: BaselineKey,
    baselines: &mut BaselineCache,
) -> Result<TierBaselineReady, TierFailure> {
    match res {
        Ok(VitestRunOutcome::Completed {
            passed: true,
            total_tests: 0,
            ..
        }) if !active_config.pass_with_no_tests => {
            worker0.worker.close();
            Err(TierFailure::Unavailable {
                reason: "Vitest schemata baseline executed 0 tests".into(),
                record_cwd_disable: false,
            })
        }
        Ok(VitestRunOutcome::Completed {
            passed: true,
            seconds,
            spec_diagnostics,
            ..
        }) => {
            baselines.insert(bkey, (true, seconds, String::new()));
            Ok(TierBaselineReady {
                worker0,
                seconds,
                diagnostics: spec_diagnostics,
                active_config,
                active_fallback,
            })
        }
        Ok(VitestRunOutcome::Completed {
            failed_tests,
            seconds,
            output_tail,
            ..
        }) => {
            worker0.worker.close();
            if failed_tests > 0 {
                baselines.insert(bkey, (false, seconds, output_tail.clone()));
                Err(TierFailure::BaselineFailed {
                    command_display: display_command(&active_fallback),
                    output_tail,
                })
            } else {
                let reason = if output_tail.is_empty() {
                    "Vitest schemata baseline crashed with 0 test failures".into()
                } else {
                    tail_lines(&output_tail, 3)
                };
                Err(TierFailure::Unavailable {
                    reason,
                    record_cwd_disable: false,
                })
            }
        }
        Ok(VitestRunOutcome::TimedOut { seconds }) => {
            worker0.worker.close();
            Err(TierFailure::Unavailable {
                reason: format!("Vitest schemata baseline timed out after {seconds:.1}s"),
                record_cwd_disable: false,
            })
        }
        Err(err) => {
            worker0.worker.close();
            Err(TierFailure::Unavailable {
                reason: err.to_string(),
                record_cwd_disable: false,
            })
        }
    }
}

struct TierBaselineInput<'a> {
    args: &'a SchemataPlanArgs<'a>,
    bundle: &'a CompiledSchemataBundle,
    tier_cfg: &'a VitestConfig,
    boot_timeout: f64,
    verbose: bool,
    cached_batch: Option<&'a CachedSchemataBatch>,
}

fn run_tier_baseline(
    pool: &mut ReusableSchemataPool,
    input: &TierBaselineInput<'_>,
    baselines: &mut BaselineCache,
) -> Result<TierBaselineReady, TierFailure> {
    let mut active_config = input.tier_cfg.clone();
    let mut active_fallback = input.args.fallback.clone();
    let cache_root_0 = pool.cache_root_for(0);
    let spec = SpawnSchemataSpec {
        driver_path: &pool.driver_path,
        cache_root: &cache_root_0,
        work_dir: input.args.cwd,
        fs_cache_path: &pool.fs_cache_path,
        file_specs: &input.bundle.file_specs,
        loaded_files_sig: &input.bundle.loaded_files_sig,
        unfiltered_fallback: input.args.unfiltered_fallback,
        boot_timeout: input.boot_timeout,
        verbose: input.verbose,
        isolate: pool.isolate_effective,
        prune_projects: true,
    };
    let existing = pool.workers[0].take();
    let (mut worker0, booted) =
        acquire_schemata_worker(existing, &spec, &mut active_config, &mut active_fallback)
            .map_err(|err| TierFailure::Unavailable {
                reason: err.to_string(),
                record_cwd_disable: matches!(err, VitestDriverError::SpawnFailed(_)),
            })?;
    if let Some(secs) = booted {
        pool.boot_seconds = secs;
    }

    if let Some(cached) = input.cached_batch {
        return Ok(TierBaselineReady {
            worker0,
            seconds: cached.seconds,
            diagnostics: cached.diagnostics.clone(),
            active_config,
            active_fallback,
        });
    }

    let probe_setup = pool.ensure_probe_setup().ok();
    let mut res = worker0
        .worker
        .run_schemata_baseline_probed(None, probe_setup.as_deref(), None);
    if !pool.isolate_effective
        && !is_valid_passing_baseline(&res, active_config.pass_with_no_tests)
    {
        eprintln!(
            "[mutator] WARN: isolate:false schemata baseline failed on {}; falling back to isolate: true",
            input.args.req.file_key
        );
        if worker0.worker.switch_isolate(input.boot_timeout).is_ok() {
            worker0.isolate = true;
            pool.isolate_effective = true;
            res = worker0
                .worker
                .run_schemata_baseline_probed(None, probe_setup.as_deref(), None);
        }
    }
    let bkey = (
        active_config.baseline_identity(),
        input.args.cwd.to_string_lossy().into_owned(),
    );
    let ready = classify_baseline_outcome(
        worker0,
        res,
        active_config,
        active_fallback,
        bkey.clone(),
        baselines,
    )?;
    if let Some(batch_plans) = &input.bundle.batch_plans {
        pool.cached_batch_baselines.insert(
            bkey,
            CachedSchemataBatch {
                seconds: ready.seconds,
                diagnostics: ready.diagnostics.clone(),
                file_specs: input.bundle.file_specs.clone(),
                plans_by_rel: batch_plans.clone(),
                loaded_files_sig: input.bundle.loaded_files_sig.clone(),
            },
        );
    }
    Ok(ready)
}

fn build_fallback_patch(req: &FileExecutionRequest<'_>, site: &Site) -> Result<String, String> {
    let bytes = apply_site_bytes(req.original, site.start, site.end, &site.mutant)?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

fn outcome_from_vitest(
    outcome: VitestRunOutcome,
    router: &CoverageRouter,
) -> (Option<SiteRunOutcome>, Option<String>, bool) {
    match outcome {
        VitestRunOutcome::Completed {
            passed: true,
            dirty: false,
            seconds,
            ..
        } => (
            Some(SiteRunOutcome {
                status: "survived".to_string(),
                label: "SURVIVED",
                seconds,
            }),
            None,
            false,
        ),
        VitestRunOutcome::Completed {
            passed: false,
            dirty: false,
            seconds,
            failing_spec_rel,
            ..
        } => {
            if let Some(ref spec) = failing_spec_rel {
                router.record_killer(spec);
            }
            (
                Some(SiteRunOutcome {
                    status: "killed".to_string(),
                    label: "KILLED",
                    seconds,
                }),
                failing_spec_rel,
                false,
            )
        }
        VitestRunOutcome::TimedOut { seconds } => (
            Some(SiteRunOutcome {
                status: "timeout".to_string(),
                label: "TIMEOUT",
                seconds,
            }),
            None,
            true,
        ),
        VitestRunOutcome::Completed { dirty: true, .. } => (None, None, true),
    }
}

fn zero_sec_survived(label: &'static str) -> SiteRunOutcome {
    SiteRunOutcome {
        status: "survived".to_string(),
        label,
        seconds: 0.0,
    }
}

fn survived_fallback_outcome() -> SiteRunOutcome {
    zero_sec_survived("SURVIVED")
}

fn no_infection_outcome() -> SiteRunOutcome {
    zero_sec_survived("SURVIVED (no-infection)")
}

fn resolve_subprocess_importers(
    req: &FileExecutionRequest<'_>,
    bundle: &CompiledSchemataBundle,
) -> HashSet<String> {
    if !req.importers.is_empty() || !has_js_extension(Path::new(&bundle.relative)) {
        return req.importers.clone();
    }
    importers_of(&bundle.root_resolved, &bundle.relative)
}

fn run_single_site_subprocess<R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    site: &Site,
    config_file: Option<&str>,
) -> SiteRunOutcome {
    let temp_base = std::env::temp_dir().join(format!(
        "mutator-subproc-fallback-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let _guard = TempDirGuard(temp_base.clone());
    if std::fs::create_dir_all(&temp_base).is_err() {
        return survived_fallback_outcome();
    }
    let importers = resolve_subprocess_importers(ctx.req, ctx.bundle);
    let spec = WorkerOverlaySpec {
        base: &temp_base,
        root_resolved: &ctx.bundle.root_resolved,
        relative: &ctx.bundle.relative,
        original: ctx.req.original,
        count: 1,
        importers: &importers,
        cwd: ctx.cwd,
        extra_config: config_file,
    };
    let Ok(dirs) = create_workers_with_extras(&spec) else {
        return survived_fallback_outcome();
    };
    if prepare_site_mutation(
        &dirs[0],
        site,
        &ctx.bundle.relative,
        ctx.req.file_key,
        ctx.req.original,
    )
    .is_none()
    {
        return survived_fallback_outcome();
    }
    let work_dir = mapped_cwd(&dirs[0], &ctx.bundle.root_resolved, ctx.cwd);
    let res = ctx
        .runner
        .run(ctx.active_fallback, &work_dir, Some(ctx.mutant_timeout));
    outcome_from_command(res.seconds, res.timed_out, res.code)
}

fn run_on_worker(
    worker: &mut VitestWorker,
    bundle: &CompiledSchemataBundle,
    active_id: usize,
    fallback_patch: Option<&str>,
    timeout: f64,
    route_specs: Option<&[RouteSpec]>,
) -> Result<VitestRunOutcome, VitestDriverError> {
    let (fb_rel, fb_abs) = if fallback_patch.is_some() {
        (
            Some(bundle.relative.as_str()),
            Some(bundle.target_abs_posix.as_str()),
        )
    } else {
        (None, None)
    };
    worker.run_schemata_mutant_routed(
        active_id,
        fb_rel,
        fb_abs,
        fallback_patch,
        timeout,
        route_specs,
    )
}

fn ensure_slot_worker<R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    isolate: bool,
) -> Result<(), VitestDriverError> {
    let mut fb_copy = ctx.active_fallback.clone();
    let spec = SpawnSchemataSpec {
        driver_path: ctx.driver_path,
        cache_root: &slot.cache_root,
        work_dir: ctx.cwd,
        fs_cache_path: ctx.fs_cache_path,
        file_specs: &ctx.bundle.file_specs,
        loaded_files_sig: &ctx.bundle.loaded_files_sig,
        unfiltered_fallback: ctx.unfiltered_fallback,
        boot_timeout: ctx.boot_timeout,
        verbose: ctx.runner.is_verbose(),
        isolate,
        prune_projects: true,
    };
    let existing = slot.worker.take();
    let (ready, _) = acquire_schemata_worker(existing, &spec, &mut slot.cfg_local, &mut fb_copy)?;
    slot.worker = Some(ready);
    Ok(())
}

fn retry_driver_error_safely<R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    site: &Site,
    active_id: usize,
    fallback_patch: Option<&str>,
    route_specs: Option<&[RouteSpec]>,
) -> SiteRunOutcome {
    let mut fb_copy = ctx.active_fallback.clone();
    let spec = SpawnSchemataSpec {
        driver_path: ctx.driver_path,
        cache_root: &slot.cache_root,
        work_dir: ctx.cwd,
        fs_cache_path: ctx.fs_cache_path,
        file_specs: &ctx.bundle.file_specs,
        loaded_files_sig: &ctx.bundle.loaded_files_sig,
        unfiltered_fallback: ctx.unfiltered_fallback,
        boot_timeout: ctx.boot_timeout,
        verbose: ctx.runner.is_verbose(),
        isolate: true,
        prune_projects: true,
    };
    if let Ok((mut fresh, _)) = spawn_schemata_worker(&spec, &mut slot.cfg_local, &mut fb_copy) {
        let retry_res = run_on_worker(
            &mut fresh.worker,
            ctx.bundle,
            active_id,
            fallback_patch,
            ctx.mutant_timeout,
            route_specs,
        );
        fresh.worker.close();
        if let Ok(v_out) = retry_res
            && let (Some(outcome), killer, _) = outcome_from_vitest(v_out, ctx.router)
        {
            if let Some(spec) = killer {
                ctx.killers
                    .lock()
                    .expect("killers lock")
                    .insert(site.mutation_id.clone(), spec);
            }
            return outcome;
        }
    }
    eprintln!(
        "[mutator] WARN: driver/IPC error on {}:{} {}; falling back to subprocess",
        ctx.req.file_key,
        site.line,
        site.description()
    );
    run_single_site_subprocess(ctx, site, slot.cfg_local.config_file.as_deref())
}

fn record_final_outcome<R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    site: &Site,
    outcome: SiteRunOutcome,
) {
    let done = ctx.done_counter.fetch_add(1, Ordering::Relaxed) + 1;
    eprintln!(
        "[mutator] [{done}/{}] {:<8} {}:{} {} ({:.2}s)",
        ctx.req.selected.len(),
        outcome.label,
        ctx.req.file_key,
        site.line,
        site.description(),
        outcome.seconds
    );
    if let Some(cp) = ctx.req.checkpoint {
        cp.record_outcome(&site.mutation_id, &outcome.status);
    }
    ctx.outcomes
        .lock()
        .expect("outcomes lock")
        .insert(site.mutation_id.clone(), outcome.status);
}

fn resolve_site_execution_input(
    req: &FileExecutionRequest<'_>,
    plan: &SchemataPlan,
    orig_idx: usize,
    site: &Site,
) -> Result<(usize, Option<String>), String> {
    let sp = &plan.site_plans[orig_idx];
    match sp.mode {
        SchemataSiteMode::Schematized => Ok((sp.site_index, None)),
        SchemataSiteMode::FallbackInMemory => {
            build_fallback_patch(req, site).map(|patched| (0, Some(patched)))
        }
    }
}

fn close_slot_worker(slot: &mut SlotRuntime) {
    if let Some(old) = slot.worker.take() {
        old.worker.close();
    }
}

fn record_site_killer<R: Runner>(ctx: &SharedTierCtx<'_, R>, site: &Site, killer: Option<String>) {
    if let Some(spec) = killer {
        ctx.killers
            .lock()
            .expect("killers lock")
            .insert(site.mutation_id.clone(), spec);
    }
}

struct SlotExecInput<'a> {
    site: &'a Site,
    active_id: usize,
    fallback_patch: Option<&'a str>,
    route_specs: Option<&'a [RouteSpec]>,
}

fn finish_slot_run<R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    input: SlotExecInput<'_>,
    run_res: Result<VitestRunOutcome, VitestDriverError>,
) -> SiteRunOutcome {
    let Ok(v_out) = run_res else {
        close_slot_worker(slot);
        return retry_driver_error_safely(
            ctx,
            slot,
            input.site,
            input.active_id,
            input.fallback_patch,
            input.route_specs,
        );
    };
    let (maybe_out, killer, dirty) = outcome_from_vitest(v_out, ctx.router);
    if dirty {
        close_slot_worker(slot);
    }
    let Some(out) = maybe_out else {
        return retry_driver_error_safely(
            ctx,
            slot,
            input.site,
            input.active_id,
            input.fallback_patch,
            input.route_specs,
        );
    };
    record_site_killer(ctx, input.site, killer);
    out
}

fn execute_site_on_slot<R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    orig_idx: usize,
    site: &Site,
    route_specs: Option<&[RouteSpec]>,
) -> SiteRunOutcome {
    let Ok((active_id, fallback_patch)) =
        resolve_site_execution_input(ctx.req, &ctx.bundle.plan, orig_idx, site)
    else {
        return survived_fallback_outcome();
    };
    if ensure_slot_worker(ctx, slot, ctx.isolate_effective).is_err() {
        return retry_driver_error_safely(
            ctx,
            slot,
            site,
            active_id,
            fallback_patch.as_deref(),
            route_specs,
        );
    }
    let run_res = run_on_worker(
        &mut slot.worker.as_mut().expect("worker present").worker,
        ctx.bundle,
        active_id,
        fallback_patch.as_deref(),
        ctx.mutant_timeout,
        route_specs,
    );
    finish_slot_run(
        ctx,
        slot,
        SlotExecInput {
            site,
            active_id,
            fallback_patch: fallback_patch.as_deref(),
            route_specs,
        },
        run_res,
    )
}

fn ensure_isolated_slot<R: Runner>(ctx: &SharedTierCtx<'_, R>, slot: &mut SlotRuntime) {
    if let Some(state) = slot.worker.as_mut()
        && state.worker.switch_isolate(ctx.boot_timeout).is_ok()
    {
        state.isolate = true;
        return;
    }
    if let Some(old) = slot.worker.take() {
        old.worker.close();
    }
    let _ = ensure_slot_worker(ctx, slot, true);
}

fn recheck_site_isolated<R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    record: &KilledRecord<'_>,
) -> String {
    let sp = &ctx.bundle.plan.site_plans[record.orig_idx];
    let recheck = slot.worker.as_mut().and_then(|iso| {
        run_on_worker(
            &mut iso.worker,
            ctx.bundle,
            sp.site_index,
            None,
            ctx.mutant_timeout,
            record.route.as_deref(),
        )
        .ok()
    });
    match recheck {
        Some(VitestRunOutcome::Completed {
            passed: true,
            dirty: false,
            ..
        }) => "survived".to_string(),
        Some(VitestRunOutcome::Completed {
            passed: false,
            dirty: false,
            ..
        }) => "killed".to_string(),
        Some(VitestRunOutcome::TimedOut { .. }) => {
            slot.worker = None;
            "timeout".to_string()
        }
        _ => run_single_site_subprocess(ctx, record.site, slot.cfg_local.config_file.as_deref())
            .status,
    }
}

fn build_canary_routes(track: &SlotCanaryTrack<'_>) -> Option<Vec<RouteSpec>> {
    if track.used_all_in_tier || track.executed_specs.is_empty() {
        return None;
    }
    let mut specs: Vec<String> = track.executed_specs.iter().cloned().collect();
    specs.sort();
    Some(
        specs
            .into_iter()
            .map(|rel_path| RouteSpec {
                rel_path,
                test_ids: Vec::new(),
            })
            .collect(),
    )
}

fn apply_canary_recheck_status<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    record: &KilledRecord<'s>,
    status: &str,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
) {
    if status == "killed" {
        return;
    }
    ctx.killers
        .lock()
        .expect("killers lock")
        .remove(&record.site.mutation_id);
    if status == "survived" && !ctx.is_final_tier {
        ctx.done_counter.fetch_sub(1, Ordering::Relaxed);
        ctx.outcomes
            .lock()
            .expect("outcomes lock")
            .remove(&record.site.mutation_id);
        survivors
            .lock()
            .expect("survivors lock")
            .push((record.orig_idx, record.site));
        return;
    }
    if let Some(cp) = ctx.req.checkpoint {
        cp.record_outcome(&record.site.mutation_id, status);
    }
    ctx.outcomes
        .lock()
        .expect("outcomes lock")
        .insert(record.site.mutation_id.clone(), status.to_string());
}

fn verify_canary_and_recheck<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    track: &SlotCanaryTrack<'s>,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
) {
    if ctx.isolate_effective || track.killed_while_noiso.is_empty() {
        return;
    }
    let Some(state) = slot.worker.as_mut() else {
        return;
    };
    let canary_routes = build_canary_routes(track);
    let canary = state.worker.run_schemata_baseline_probed(
        Some(ctx.mutant_timeout),
        None,
        canary_routes.as_deref(),
    );
    if matches!(canary, Ok(VitestRunOutcome::Completed { passed: true, .. })) {
        return;
    }
    ctx.canary_triggered_isolate.store(true, Ordering::Relaxed);
    eprintln!(
        "[mutator] WARN: canary baseline failed in isolate:false on {}; re-verifying {} killed sites with isolate: true",
        ctx.req.file_key,
        track.killed_while_noiso.len()
    );
    ensure_isolated_slot(ctx, slot);
    for record in &track.killed_while_noiso {
        let status = recheck_site_isolated(ctx, slot, record);
        apply_canary_recheck_status(ctx, record, &status, survivors);
    }
}

fn record_route_for_canary(track: &mut SlotCanaryTrack<'_>, route: &Option<Vec<RouteSpec>>) {
    match route {
        None => track.used_all_in_tier = true,
        Some(specs) => {
            for r in specs {
                track.executed_specs.insert(r.rel_path.clone());
            }
        }
    }
}

fn finish_site_outcome<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    orig_idx: usize,
    site: &'s Site,
    outcome: SiteRunOutcome,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
) {
    if outcome.status == "killed" || outcome.status == "timeout" || ctx.is_final_tier {
        record_final_outcome(ctx, site, outcome);
    } else {
        survivors.lock().expect("survivors lock").push((orig_idx, site));
    }
}

fn worker_needs_prepare(slot: &SlotRuntime, bundle: &CompiledSchemataBundle, isolate: bool) -> bool {
    let Some(state) = slot.worker.as_ref() else {
        return true;
    };
    state.isolate != isolate
        || state.loaded_files_sig != bundle.loaded_files_sig
        || state.loaded_filters != slot.cfg_local.test_filters
        || state.loaded_related != slot.cfg_local.related_source
}

fn run_one_schematized_site<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    item: SiteItem<'s>,
    track: &mut SlotCanaryTrack<'s>,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
) {
    let (local_idx, orig_idx, site) = item;
    if ctx.runner.is_verbose() {
        eprintln!("{}:{} {}", ctx.req.file_key, site.line, site.description());
    }
    let route = match ctx.router.route_for_site(local_idx) {
        SiteRoute::NotCoveredInTier => {
            finish_site_outcome(ctx, orig_idx, site, survived_fallback_outcome(), survivors);
            return;
        }
        SiteRoute::NotInfectedInTier => {
            finish_site_outcome(ctx, orig_idx, site, no_infection_outcome(), survivors);
            return;
        }
        SiteRoute::AllInTier => None,
        SiteRoute::Scoped(routes) => Some(routes),
    };
    record_route_for_canary(track, &route);
    let outcome = execute_site_on_slot(ctx, slot, orig_idx, site, route.as_deref());
    if !ctx.isolate_effective && outcome.status == "killed" {
        track.killed_while_noiso.push(KilledRecord {
            orig_idx,
            site,
            route,
        });
    }
    finish_site_outcome(ctx, orig_idx, site, outcome, survivors);
}

fn matching_killer_spec(
    entry: &PackedSiteEntry,
    failing_tests: &HashSet<&str>,
    failing_specs: &HashSet<String>,
) -> Option<String> {
    for r in &entry.routed {
        let hit = if r.test_ids.is_empty() {
            let key = if cfg!(windows) {
                r.rel_path.to_ascii_lowercase()
            } else {
                r.rel_path.clone()
            };
            failing_specs.contains(&key)
        } else {
            r.test_ids.iter().any(|tid| failing_tests.contains(tid.as_str()))
        };
        if hit {
            return Some(r.rel_path.clone());
        }
    }
    None
}

struct BatchOutcome<'a> {
    seconds: f64,
    failing_test_ids: &'a [String],
    failing_spec_rels: &'a [String],
}

fn attribute_packed_batch<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    batch: &PackedBatch,
    remaining: &[(usize, &'s Site)],
    track: &mut SlotCanaryTrack<'s>,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
    outcome: BatchOutcome<'_>,
) {
    let failing_tests: HashSet<&str> = outcome
        .failing_test_ids
        .iter()
        .map(String::as_str)
        .collect();
    let failing_specs: HashSet<String> = outcome
        .failing_spec_rels
        .iter()
        .map(|s| {
            if cfg!(windows) {
                s.to_ascii_lowercase()
            } else {
                s.clone()
            }
        })
        .collect();
    let per_site_secs = outcome.seconds / batch.sites.len().max(1) as f64;
    record_route_for_canary(track, &Some(batch.union_routes.clone()));
    for entry in &batch.sites {
        let (_, site) = remaining[entry.local_idx];
        if let Some(killer) = matching_killer_spec(entry, &failing_tests, &failing_specs) {
            ctx.router.record_killer(&killer);
            ctx.killers
                .lock()
                .expect("killers lock")
                .insert(site.mutation_id.clone(), killer);
            if !ctx.isolate_effective {
                track.killed_while_noiso.push(KilledRecord {
                    orig_idx: entry.orig_idx,
                    site,
                    route: Some(entry.routed.clone()),
                });
            }
            finish_site_outcome(
                ctx,
                entry.orig_idx,
                site,
                SiteRunOutcome {
                    status: "killed".to_string(),
                    label: "KILLED",
                    seconds: per_site_secs,
                },
                survivors,
            );
        } else {
            finish_site_outcome(
                ctx,
                entry.orig_idx,
                site,
                SiteRunOutcome {
                    status: "survived".to_string(),
                    label: "SURVIVED",
                    seconds: per_site_secs,
                },
                survivors,
            );
        }
    }
}

fn fallback_batch_individually<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    batch: &PackedBatch,
    remaining: &[(usize, &'s Site)],
    track: &mut SlotCanaryTrack<'s>,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
) {
    for entry in &batch.sites {
        let (orig_idx, site) = remaining[entry.local_idx];
        run_one_schematized_site(ctx, slot, (entry.local_idx, orig_idx, site), track, survivors);
    }
}

fn run_one_packed_batch<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    batch: &PackedBatch,
    remaining: &[(usize, &'s Site)],
    track: &mut SlotCanaryTrack<'s>,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
) {
    if ensure_slot_worker(ctx, slot, ctx.isolate_effective).is_err() {
        fallback_batch_individually(ctx, slot, batch, remaining, track, survivors);
        return;
    }
    let active_ids: Vec<usize> = batch.sites.iter().map(|e| e.active_id).collect();
    let res = slot
        .worker
        .as_mut()
        .expect("worker present")
        .worker
        .run_schemata_batch_routed(&active_ids, ctx.mutant_timeout, &batch.union_routes);
    match res {
        Ok(VitestRunOutcome::Completed {
            passed,
            dirty: false,
            unhandled_errors: 0,
            seconds,
            failing_test_ids,
            failing_spec_rels,
            ..
        }) if passed || !failing_test_ids.is_empty() || !failing_spec_rels.is_empty() => {
            attribute_packed_batch(
                ctx,
                batch,
                remaining,
                track,
                survivors,
                BatchOutcome {
                    seconds,
                    failing_test_ids: &failing_test_ids,
                    failing_spec_rels: &failing_spec_rels,
                },
            );
        }
        _ => {
            if let Some(old) = slot.worker.take() {
                old.worker.close();
            }
            fallback_batch_individually(ctx, slot, batch, remaining, track, survivors);
        }
    }
}

fn process_packed_queue<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    batch_queue: &Mutex<VecDeque<PackedBatch>>,
    remaining: &[(usize, &'s Site)],
    track: &mut SlotCanaryTrack<'s>,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
) {
    loop {
        if batch_queue.lock().expect("batch queue lock").is_empty() {
            break;
        }
        if worker_needs_prepare(slot, ctx.bundle, ctx.isolate_effective) {
            let _ = ensure_slot_worker(ctx, slot, ctx.isolate_effective);
        }
        let Some(batch) = batch_queue.lock().expect("batch queue lock").pop_front() else {
            break;
        };
        run_one_packed_batch(ctx, slot, &batch, remaining, track, survivors);
    }
}

fn process_schematized_queue<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    batch_queue: &Mutex<VecDeque<PackedBatch>>,
    sch_queue: &Mutex<SiteQueue<'s>>,
    remaining: &[(usize, &'s Site)],
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
) -> SlotCanaryTrack<'s> {
    let mut track = SlotCanaryTrack {
        killed_while_noiso: Vec::new(),
        executed_specs: HashSet::new(),
        used_all_in_tier: false,
    };
    process_packed_queue(ctx, slot, batch_queue, remaining, &mut track, survivors);
    loop {
        if sch_queue.lock().expect("schemata queue lock").is_empty() {
            break;
        }
        // Ensure W1+ is booted/retargeted BEFORE popping so slow boot never stalls the final site.
        if worker_needs_prepare(slot, ctx.bundle, ctx.isolate_effective) {
            let _ = ensure_slot_worker(ctx, slot, ctx.isolate_effective);
        }
        let Some(item) = sch_queue.lock().expect("schemata queue lock").pop_front() else {
            break;
        };
        run_one_schematized_site(ctx, slot, item, &mut track, survivors);
    }
    track
}

fn process_fallback_queue<'s, R: Runner>(
    ctx: &SharedTierCtx<'_, R>,
    slot: &mut SlotRuntime,
    fb_queue: &Mutex<SiteQueue<'s>>,
    survivors: &Mutex<Vec<(usize, &'s Site)>>,
) {
    while let Some((local_idx, orig_idx, site)) =
        fb_queue.lock().expect("fallback queue lock").pop_front()
    {
        if ctx.runner.is_verbose() {
            eprintln!("{}:{} {}", ctx.req.file_key, site.line, site.description());
        }
        let route = match ctx.router.route_for_site(local_idx) {
            SiteRoute::Scoped(routes) => Some(routes),
            SiteRoute::AllInTier | SiteRoute::NotCoveredInTier | SiteRoute::NotInfectedInTier => {
                None
            }
        };
        let outcome = execute_site_on_slot(ctx, slot, orig_idx, site, route.as_deref());
        finish_site_outcome(ctx, orig_idx, site, outcome, survivors);
    }
}

struct TierWorkPlan<'a> {
    skipped: Vec<(usize, &'a Site, SiteRunOutcome)>,
    packed_batches: VecDeque<PackedBatch>,
    single_sch: SiteQueue<'a>,
    fallbacks: SiteQueue<'a>,
}

impl TierWorkPlan<'_> {
    fn effective_work_units(&self) -> usize {
        self.packed_batches.len() + self.single_sch.len() + self.fallbacks.len()
    }
}

fn classify_site_for_plan<'a>(
    work: &mut TierWorkPlan<'a>,
    packable: &mut Vec<PackedSiteEntry>,
    item: (usize, usize, &'a Site),
    sp: &crate::schemata::SchemataSitePlan,
    router: &CoverageRouter,
) {
    let (local_idx, orig_idx, site) = item;
    if sp.mode == SchemataSiteMode::FallbackInMemory {
        work.fallbacks.push_back(item);
        return;
    }
    match router.route_for_site(local_idx) {
        SiteRoute::NotCoveredInTier => {
            work.skipped.push((orig_idx, site, survived_fallback_outcome()));
        }
        SiteRoute::NotInfectedInTier => {
            work.skipped.push((orig_idx, site, no_infection_outcome()));
        }
        SiteRoute::AllInTier => work.single_sch.push_back(item),
        SiteRoute::Scoped(routed) => packable.push(PackedSiteEntry {
            local_idx,
            orig_idx,
            active_id: sp.site_index,
            routed,
        }),
    }
}

fn collect_packed_batches<'a>(
    work: &mut TierWorkPlan<'a>,
    remaining: &[(usize, &'a Site)],
    router: &CoverageRouter,
    packable: Vec<PackedSiteEntry>,
) {
    for batch in pack_disjoint_sites(router, packable) {
        if batch.sites.len() >= 2 {
            work.packed_batches.push_back(batch);
        } else if let Some(only) = batch.sites.into_iter().next() {
            let (_, site) = remaining[only.local_idx];
            work.single_sch.push_back((only.local_idx, only.orig_idx, site));
        }
    }
}

fn build_tier_work_plan<'a>(
    remaining: &[(usize, &'a Site)],
    plan: &SchemataPlan,
    router: &CoverageRouter,
) -> TierWorkPlan<'a> {
    let mut work = TierWorkPlan {
        skipped: Vec::new(),
        packed_batches: VecDeque::new(),
        single_sch: VecDeque::new(),
        fallbacks: VecDeque::new(),
    };
    let mut packable = Vec::new();
    for (local_idx, &(orig_idx, site)) in remaining.iter().enumerate() {
        classify_site_for_plan(
            &mut work,
            &mut packable,
            (local_idx, orig_idx, site),
            &plan.site_plans[orig_idx],
            router,
        );
    }
    collect_packed_batches(&mut work, remaining, router, packable);
    work
}

fn build_slot_runtimes(
    pool: &mut ReusableSchemataPool,
    worker0: SchemataWorkerState,
    effective_workers: usize,
    active_config: &VitestConfig,
) -> Vec<SlotRuntime> {
    pool.ensure_slot_capacity(effective_workers);
    let mut slots = Vec::with_capacity(effective_workers);
    let mut w0 = Some(worker0);
    for idx in 0..effective_workers {
        let worker = if idx == 0 {
            w0.take()
        } else {
            pool.workers[idx].take()
        };
        slots.push(SlotRuntime {
            idx,
            worker,
            cache_root: pool.cache_root_for(idx),
            cfg_local: active_config.clone(),
        });
    }
    slots
}

fn run_tier_workers<'s, R: Runner + Sync>(
    ctx: &SharedTierCtx<'_, R>,
    slots: &mut [SlotRuntime],
    remaining: &[(usize, &'s Site)],
    work_plan: TierWorkPlan<'s>,
) -> Vec<(usize, &'s Site)> {
    let has_work = work_plan.effective_work_units() > 0;
    let survivors: Mutex<Vec<(usize, &'s Site)>> = Mutex::new(Vec::new());
    for (orig_idx, site, outcome) in work_plan.skipped {
        finish_site_outcome(ctx, orig_idx, site, outcome, &survivors);
    }
    if has_work {
        let batch_queue = Mutex::new(work_plan.packed_batches);
        let sch_queue = Mutex::new(work_plan.single_sch);
        let fb_queue = Mutex::new(work_plan.fallbacks);

        std::thread::scope(|scope| {
            for slot in slots.iter_mut() {
                let batch_ref = &batch_queue;
                let sch_ref = &sch_queue;
                let fb_ref = &fb_queue;
                let surv_ref = &survivors;
                scope.spawn(move || {
                    let track = process_schematized_queue(
                        ctx, slot, batch_ref, sch_ref, remaining, surv_ref,
                    );
                    // Run canary BEFORE fallback sites recycle the persistent worker thread.
                    verify_canary_and_recheck(ctx, slot, &track, surv_ref);
                    process_fallback_queue(ctx, slot, fb_ref, surv_ref);
                });
            }
        });
    }

    let mut next_rem = survivors.into_inner().expect("survivors unwrap");
    next_rem.sort_by_key(|(orig_idx, _)| *orig_idx);
    next_rem
}

fn return_schemata_slots(pool: &mut ReusableSchemataPool, slots: Vec<SlotRuntime>) {
    for slot in slots {
        if let Some(worker) = slot.worker {
            pool.workers[slot.idx] = Some(worker);
        }
    }
}

struct TierExecState<'a, R> {
    args: &'a SchemataPlanArgs<'a>,
    bundle: &'a CompiledSchemataBundle,
    runner: &'a R,
    boot_timeout: f64,
    outcomes: &'a Mutex<HashMap<String, String>>,
    killers: &'a Mutex<HashMap<String, String>>,
    done_counter: &'a AtomicUsize,
}

struct SchemataTierStep<'a> {
    idx: usize,
    is_final: bool,
    config: &'a VitestConfig,
    cached_batch: Option<&'a CachedSchemataBatch>,
}

fn log_tier_plan(file_key: &str, work_plan: &TierWorkPlan<'_>) {
    let skipped = work_plan.skipped.len();
    let packed = work_plan.packed_batches.len();
    if skipped > 0 || packed > 0 {
        eprintln!(
            "[mutator] PLAN  {file_key} (skipped={skipped}, packed={packed}, single={}, fallback={})",
            work_plan.single_sch.len(),
            work_plan.fallbacks.len()
        );
    }
}

fn select_tier_workers(
    effective_work_units: usize,
    pool: &ReusableSchemataPool,
    max_workers: Option<usize>,
    baseline_seconds: f64,
) -> usize {
    if effective_work_units == 0 {
        return 1;
    }
    let warm_total = 1 + (1..pool.workers.len())
        .filter(|&i| pool.workers[i].is_some())
        .count();
    choose_effective_workers(
        effective_work_units,
        max_workers,
        warm_total,
        baseline_seconds,
        pool.boot_seconds,
    )
}

fn execute_schemata_tier<'s, R: Runner + Sync>(
    pool: &mut ReusableSchemataPool,
    step: &SchemataTierStep<'_>,
    remaining: &[(usize, &'s Site)],
    state: &TierExecState<'_, R>,
    baselines: &mut BaselineCache,
) -> Result<Vec<(usize, &'s Site)>, TierFailure> {
    let base_input = TierBaselineInput {
        args: state.args,
        bundle: state.bundle,
        tier_cfg: step.config,
        boot_timeout: state.boot_timeout,
        verbose: state.runner.is_verbose(),
        cached_batch: (step.idx == 0).then_some(step.cached_batch).flatten(),
    };
    let ready = run_tier_baseline(pool, &base_input, baselines)?;

    let mutant_timeout = match state
        .args
        .req
        .timeout_policy
        .validate_against_baseline(ready.seconds)
    {
        Ok(t) => t,
        Err(message) => {
            pool.workers[0] = Some(ready.worker0);
            return Err(TierFailure::TimeoutCapTooLow { message });
        }
    };

    let probe_plan = probe_plan_from_schemata(&state.bundle.plan, remaining);
    let router = CoverageRouter::build(Some(&probe_plan), &ready.diagnostics);
    let work_plan = build_tier_work_plan(remaining, &state.bundle.plan, &router);
    let effective_work_units = work_plan.effective_work_units();
    log_tier_plan(state.args.req.file_key, &work_plan);
    let effective_workers = select_tier_workers(
        effective_work_units,
        pool,
        state.args.req.max_workers,
        ready.seconds,
    );

    if step.idx == 0 {
        eprintln!(
            "[mutator] START {} ({} sites [schematized={}, fallback={}], {} workers, baseline {:.2}s, vitest-schemata, isolate={})",
            state.args.req.file_key,
            state.args.req.selected.len(),
            state.bundle.plan.schematized_count,
            state.bundle.plan.fallback_count,
            effective_workers,
            ready.seconds,
            pool.isolate_effective
        );
    }

    let canary_triggered = AtomicBool::new(false);
    let mut slots = if effective_work_units == 0 {
        pool.workers[0] = Some(ready.worker0);
        Vec::new()
    } else {
        build_slot_runtimes(pool, ready.worker0, effective_workers, &ready.active_config)
    };
    let shared_ctx = SharedTierCtx {
        req: state.args.req,
        runner: state.runner,
        bundle: state.bundle,
        driver_path: &pool.driver_path,
        fs_cache_path: &pool.fs_cache_path,
        cwd: state.args.cwd,
        active_fallback: &ready.active_fallback,
        unfiltered_fallback: state.args.unfiltered_fallback,
        boot_timeout: state.boot_timeout,
        mutant_timeout,
        isolate_effective: pool.isolate_effective,
        is_final_tier: step.is_final,
        router: &router,
        outcomes: state.outcomes,
        killers: state.killers,
        done_counter: state.done_counter,
        canary_triggered_isolate: &canary_triggered,
    };
    let next_remaining = run_tier_workers(&shared_ctx, &mut slots, remaining, work_plan);
    if canary_triggered.load(Ordering::Relaxed) {
        pool.isolate_effective = true;
    }
    return_schemata_slots(pool, slots);
    Ok(next_remaining)
}

fn log_schemata_done(file_key: &str, final_outcomes: &HashMap<String, String>, elapsed: f64) {
    let killed = final_outcomes.values().filter(|s| s.as_str() == "killed").count();
    let survived = final_outcomes
        .values()
        .filter(|s| s.as_str() == "survived")
        .count();
    let timeout = final_outcomes
        .values()
        .filter(|s| s.as_str() == "timeout")
        .count();
    if timeout > 0 {
        eprintln!(
            "[mutator] DONE  {file_key} (killed={killed}, survived={survived}, timeout={timeout}, elapsed={elapsed:.2}s, vitest-schemata)"
        );
    } else {
        eprintln!(
            "[mutator] DONE  {file_key} (killed={killed}, survived={survived}, elapsed={elapsed:.2}s, vitest-schemata)"
        );
    }
}

fn map_tier_failure(err: TierFailure, pool_slot: &mut Option<ReusableSchemataPool>) -> SchemataExecution {
    match err {
        TierFailure::TimeoutCapTooLow { message } => {
            SchemataExecution::Done(PlanExecutionOutcome::TimeoutCapTooLow { message })
        }
        TierFailure::BaselineFailed {
            command_display,
            output_tail,
        } => SchemataExecution::Done(PlanExecutionOutcome::BaselineFailed {
            command_display,
            output_tail,
        }),
        TierFailure::Unavailable {
            reason,
            record_cwd_disable,
        } => {
            *pool_slot = None;
            SchemataExecution::Unavailable {
                reason,
                record_cwd_disable,
            }
        }
    }
}

fn run_schemata_tiers<R: Runner + Sync>(
    pool: &mut ReusableSchemataPool,
    tiers: &[VitestConfig],
    cached_batch: Option<&CachedSchemataBatch>,
    state: &TierExecState<'_, R>,
    baselines: &mut BaselineCache,
) -> Result<(), TierFailure> {
    let mut remaining: Vec<(usize, &Site)> = state.args.req.selected.iter().enumerate().collect();
    for (idx, tier_cfg) in tiers.iter().enumerate() {
        if remaining.is_empty() {
            break;
        }
        let step = SchemataTierStep {
            idx,
            is_final: idx + 1 == tiers.len(),
            config: tier_cfg,
            cached_batch,
        };
        remaining = execute_schemata_tier(pool, &step, &remaining, state, baselines)?;
    }
    Ok(())
}

/// Execute zero-overlay in-memory Vitest Mutant Schemata with full P0+P1+P2 synergy.
pub(crate) fn execute_vitest_schemata_plan<R: Runner + Sync>(
    args: &SchemataPlanArgs<'_>,
    resources: &mut SchemataResources<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
) -> SchemataExecution {
    let t_total = Instant::now();
    let root_resolved = resolve_path(args.req.root);
    let force_isolate =
        args.req.schemata_mode == SchemataMode::Isolated || args.config.isolate == Some(true);
    let pool_key = SchemataPoolKey {
        base: PoolKey::from_config(&root_resolved, args.cwd, args.config),
        force_isolate,
    };
    let pool = match ensure_schemata_pool(resources.pool, &root_resolved, pool_key) {
        Ok(p) => p,
        Err(err) => return SchemataExecution::Done(PlanExecutionOutcome::OverlayError(err)),
    };

    let tiers_slice: &[VitestConfig] = if resources.tiers.is_empty() {
        std::slice::from_ref(args.config)
    } else {
        resources.tiers
    };
    let (bundle, cached_batch) = match prepare_bundle(
        args.req,
        pool,
        &tiers_slice[0],
        args.cwd,
        resources.batch_targets,
    ) {
        Ok(pair) => pair,
        Err(early) => return early,
    };

    let outcomes = Mutex::new(HashMap::with_capacity(args.req.selected.len()));
    let killers = Mutex::new(HashMap::new());
    let done_counter = AtomicUsize::new(0);
    let state = TierExecState {
        args,
        bundle: &bundle,
        runner,
        boot_timeout: args.req.timeout_policy.persistent_boot(),
        outcomes: &outcomes,
        killers: &killers,
        done_counter: &done_counter,
    };
    if let Err(err) =
        run_schemata_tiers(pool, tiers_slice, cached_batch.as_ref(), &state, baselines)
    {
        return map_tier_failure(err, resources.pool);
    }

    let final_outcomes = outcomes.into_inner().expect("outcomes unwrap");
    let final_killers = killers.into_inner().expect("killers unwrap");
    log_schemata_done(
        args.req.file_key,
        &final_outcomes,
        t_total.elapsed().as_secs_f64(),
    );
    SchemataExecution::Done(PlanExecutionOutcome::Completed {
        outcomes: final_outcomes,
        killers: final_killers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::sites_in_file;
    use crate::runner::{CommandResult, TestPlan, TimeoutPolicy};
    use crate::vitest::VitestLauncher;

    struct SubprocessPassRunner;
    impl Runner for SubprocessPassRunner {
        fn run(&self, _command: &Command, _cwd: &Path, _timeout: Option<f64>) -> CommandResult {
            CommandResult {
                code: 0,
                timed_out: false,
                seconds: 0.01,
                output: String::new(),
            }
        }
        fn is_verbose(&self) -> bool {
            false
        }
    }

    fn make_fake_vitest_repo(name: &str, node_mjs: &str, source: &str) -> (PathBuf, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("{name}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::create_dir_all(tmp.join("node_modules/vitest")).unwrap();
        std::fs::write(
            tmp.join("package.json"),
            r#"{"name":"fake-schemata","type":"module"}"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("node_modules/vitest/package.json"),
            r#"{"name":"vitest","type":"module","exports":{"./node":"./node.mjs"}}"#,
        )
        .unwrap();
        std::fs::write(tmp.join("node_modules/vitest/node.mjs"), node_mjs).unwrap();
        let src_path = tmp.join("src/demo.ts");
        std::fs::write(&src_path, source).unwrap();
        (tmp, src_path)
    }

    fn make_vitest_cfg(filters: Vec<String>, source: FilterSource, isolate: Option<bool>) -> VitestConfig {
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
            isolate,
            globals: None,
            dir: None,
            vitest_root: None,
            pass_with_no_tests: false,
            test_timeout_ms: None,
        }
    }

    #[test]
    fn schemata_detects_state_leak_via_canary_and_re_verifies_in_isolate_true() {
        let source = "export function check(x: number): boolean {\n  return x > 0;\n}\n";
        let (tmp, src_path) = make_fake_vitest_repo(
            "schemata_canary",
            r#"
import path from 'node:path';
export async function createVitest(_mode, cli, viteOverrides) {
  const plugins = viteOverrides?.plugins || [];
  const schemataPlugin = plugins.find((p) => p.name === 'mutator:in-memory-schemata');
  const isolate = cli.isolate !== false;
  let active = 0;
  let poisoned = false;
  const project = {
    config: { isolate },
    provide(k, v) { if (k === '__mutator_active__') active = v; },
    vite: { moduleGraph: { getModulesByFile: () => null, invalidateModule: () => {} } },
  };
  let transformedCode = null;
  return {
    config: { root: process.cwd(), isolate, fsModuleCache: cli.fsModuleCache, sharedViteServer: cli.sharedViteServer },
    projects: [project],
    provide(k, v) { if (k === '__mutator_active__') active = v; },
    state: { filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() },
    watcher: { changedTests: new Set(), invalidates: new Set() },
    async getRelevantTestSpecifications() { return [{ moduleId: 'src/demo.spec.ts' }]; },
    async runTestSpecifications() {
      const targetId = path.resolve(process.cwd(), 'src/demo.ts').replace(/\\/g, '/');
      if (!transformedCode && schemataPlugin?.transform) {
        const res = schemataPlugin.transform('', targetId);
        if (res && res.code) transformedCode = res.code;
      }
      if (!transformedCode || !transformedCode.includes('__mut_gt(')) {
        throw new Error('expected schemata transform');
      }
      if (active === 1) {
        if (!isolate) poisoned = true;
        return {
          testModules: [{
            moduleId: 'src/demo.spec.ts',
            ok: () => false,
            errors: () => [],
            children: { allTests: () => [{ id: 't1', name: 't1', result: () => ({ state: 'failed', errors: [new Error('killed m1')] }) }] },
          }],
          unhandledErrors: [],
        };
      }
      if (!isolate && poisoned) {
        return {
          testModules: [{
            moduleId: 'src/demo.spec.ts',
            ok: () => false,
            errors: () => [],
            children: { allTests: () => [{ id: 't1', name: 't1', result: () => ({ state: 'failed', errors: [new Error('leaked poison')] }) }] },
          }],
          unhandledErrors: [],
        };
      }
      return {
        testModules: [{
          moduleId: 'src/demo.spec.ts',
          ok: () => true,
          errors: () => [],
          children: { allTests: () => [{ id: 't1', name: 't1', result: () => ({ state: 'passed' }) }] },
        }],
        unhandledErrors: [],
      };
    },
    async close() {},
  };
}
"#,
            source,
        );
        let sites = sites_in_file(source, &src_path, &tmp, "src/demo.ts");
        assert_eq!(sites.len(), 2);

        let cfg = make_vitest_cfg(vec!["src/demo.spec.ts".into()], FilterSource::Explicit, None);
        let fallback = Command::Argv(vec!["vitest".to_string()]);
        let plan = TestPlan::VitestPersistent {
            config: Box::new(cfg.clone()),
            fallback: fallback.clone(),
            unfiltered_fallback: fallback.clone(),
            cwd: tmp.clone(),
        };
        let empty_importers = HashSet::new();
        let req = FileExecutionRequest {
            root: &tmp,
            source: &src_path,
            file_key: "src/demo.ts",
            language: "typescript",
            original: source.as_bytes(),
            selected: &sites,
            plan: &plan,
            importers: &empty_importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        };
        let mut pool = None;
        let mut baselines = BaselineCache::new();
        let res = execute_vitest_schemata_plan(
            &SchemataPlanArgs {
                req: &req,
                config: &cfg,
                fallback: &fallback,
                unfiltered_fallback: &fallback,
                cwd: &tmp,
            },
            &mut SchemataResources {
                pool: &mut pool,
                tiers: std::slice::from_ref(&cfg),
                batch_targets: &[],
            },
            &SubprocessPassRunner,
            &mut baselines,
        );
        drop(pool);
        assert!(!tmp.join("target").exists(), "zero overlays must be created in target repo");
        match res {
            SchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                assert_eq!(outcomes.get(&sites[0].mutation_id).map(String::as_str), Some("killed"));
                assert_eq!(
                    outcomes.get(&sites[1].mutation_id).map(String::as_str),
                    Some("survived"),
                    "canary fallback must recover false kill from state leak"
                );
            }
            _ => panic!("expected Completed"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn schemata_driver_ipc_error_is_never_classified_as_killed() {
        let source = "export function check(x: number): boolean {\n  return x > 0;\n}\n";
        let (tmp, src_path) = make_fake_vitest_repo(
            "schemata_ipc_err",
            r#"
export async function createVitest(_mode, cli) {
  let active = 0;
  return {
    config: { root: process.cwd(), isolate: cli.isolate !== false },
    projects: [{
      config: { isolate: cli.isolate !== false },
      provide(k, v) { if (k === '__mutator_active__') active = v; },
      vite: { moduleGraph: { getModulesByFile: () => null, invalidateModule: () => {} } },
    }],
    provide(k, v) { if (k === '__mutator_active__') active = v; },
    state: { filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() },
    watcher: { changedTests: new Set(), invalidates: new Set() },
    async getRelevantTestSpecifications() { return [{ moduleId: 'src/demo.spec.ts' }]; },
    async runTestSpecifications() {
      if (active === 0) {
        return {
          testModules: [{
            moduleId: 'src/demo.spec.ts',
            ok: () => true,
            errors: () => [],
            children: { allTests: () => [{ id: 't1', name: 't1', result: () => ({ state: 'passed' }) }] },
          }],
          unhandledErrors: [],
        };
      }
      throw new Error('IPC transport broken');
    },
    async close() {},
  };
}
"#,
            source,
        );
        let sites = sites_in_file(source, &src_path, &tmp, "src/demo.ts");
        let cfg = make_vitest_cfg(vec!["src/demo.spec.ts".into()], FilterSource::Explicit, None);
        let fallback = Command::Argv(vec!["vitest".to_string()]);
        let plan = TestPlan::VitestPersistent {
            config: Box::new(cfg.clone()),
            fallback: fallback.clone(),
            unfiltered_fallback: fallback.clone(),
            cwd: tmp.clone(),
        };
        let empty_importers = HashSet::new();
        let req = FileExecutionRequest {
            root: &tmp,
            source: &src_path,
            file_key: "src/demo.ts",
            language: "typescript",
            original: source.as_bytes(),
            selected: &sites[..1],
            plan: &plan,
            importers: &empty_importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        };
        let mut pool = None;
        let mut baselines = BaselineCache::new();
        let res = execute_vitest_schemata_plan(
            &SchemataPlanArgs {
                req: &req,
                config: &cfg,
                fallback: &fallback,
                unfiltered_fallback: &fallback,
                cwd: &tmp,
            },
            &mut SchemataResources {
                pool: &mut pool,
                tiers: std::slice::from_ref(&cfg),
                batch_targets: &[],
            },
            &SubprocessPassRunner,
            &mut baselines,
        );
        drop(pool);
        match res {
            SchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                assert_eq!(
                    outcomes.get(&sites[0].mutation_id).map(String::as_str),
                    Some("survived"),
                    "driver/IPC crash must fall back to subprocess instead of falsely marking KILLED"
                );
            }
            _ => panic!("expected Completed"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn schemata_enforces_timeout_guard_and_distinct_timeout_status() {
        let source = "export function check(x: number): boolean {\n  return x > 0;\n}\n";
        let (tmp, src_path) = make_fake_vitest_repo(
            "schemata_timeout_guard",
            r#"
export async function createVitest(_mode, cli) {
  let active = 0;
  return {
    config: { root: process.cwd(), isolate: cli.isolate !== false },
    projects: [{
      config: { isolate: cli.isolate !== false },
      provide(k, v) { if (k === '__mutator_active__') active = v; },
      vite: { moduleGraph: { getModulesByFile: () => null, invalidateModule: () => {} } },
    }],
    provide(k, v) { if (k === '__mutator_active__') active = v; },
    state: { filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() },
    watcher: { changedTests: new Set(), invalidates: new Set() },
    async getRelevantTestSpecifications() { return [{ moduleId: 'src/demo.spec.ts' }]; },
    async runTestSpecifications() {
      if (active === 0) {
        await new Promise((r) => setTimeout(r, 80));
        return {
          testModules: [{
            moduleId: 'src/demo.spec.ts',
            ok: () => true,
            errors: () => [],
            children: { allTests: () => [{ id: 't1', name: 't1', result: () => ({ state: 'passed' }) }] },
          }],
          unhandledErrors: [],
        };
      }
      // Hang mutant 1 so timeout triggers; kill mutant 2 fast.
      if (active === 1) {
        await new Promise((r) => setTimeout(r, 4000));
      }
      return {
        testModules: [{
          moduleId: 'src/demo.spec.ts',
          ok: () => false,
          errors: () => [],
          children: { allTests: () => [{ id: 't1', name: 't1', result: () => ({ state: 'failed', errors: [new Error('k')] }) }] },
        }],
        unhandledErrors: [],
      };
    },
    async close() {},
  };
}
"#,
            source,
        );
        let sites = sites_in_file(source, &src_path, &tmp, "src/demo.ts");
        let cfg = make_vitest_cfg(vec!["src/demo.spec.ts".into()], FilterSource::Explicit, None);
        let fallback = Command::Argv(vec!["vitest".to_string()]);
        let plan = TestPlan::VitestPersistent {
            config: Box::new(cfg.clone()),
            fallback: fallback.clone(),
            unfiltered_fallback: fallback.clone(),
            cwd: tmp.clone(),
        };
        let empty_importers = HashSet::new();

        // 1. Unsafe --timeout <= 1.5 * baseline hard-fails with TimeoutCapTooLow (exit 2).
        let unsafe_req = FileExecutionRequest {
            root: &tmp,
            source: &src_path,
            file_key: "src/demo.ts",
            language: "typescript",
            original: source.as_bytes(),
            selected: &sites[..1],
            plan: &plan,
            importers: &empty_importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy {
                factor: 10.0,
                max_seconds: Some(0.05),
            },
            max_workers: Some(1),
            schemata_mode: SchemataMode::Isolated,
            checkpoint: None,
        };
        let mut pool = None;
        let mut baselines = BaselineCache::new();
        match execute_vitest_schemata_plan(
            &SchemataPlanArgs {
                req: &unsafe_req,
                config: &cfg,
                fallback: &fallback,
                unfiltered_fallback: &fallback,
                cwd: &tmp,
            },
            &mut SchemataResources {
                pool: &mut pool,
                tiers: std::slice::from_ref(&cfg),
                batch_targets: &[],
            },
            &SubprocessPassRunner,
            &mut baselines,
        ) {
            SchemataExecution::Done(PlanExecutionOutcome::TimeoutCapTooLow { message }) => {
                assert!(message.contains("false PASS"), "unexpected message: {message}");
            }
            _ => panic!("expected TimeoutCapTooLow for unsafe timeout cap"),
        }

        // 2. Mutant timeout records distinct `"timeout"` status (NEVER `"killed"`).
        let timeout_req = FileExecutionRequest {
            root: &tmp,
            source: &src_path,
            file_key: "src/demo.ts",
            language: "typescript",
            original: source.as_bytes(),
            selected: &sites,
            plan: &plan,
            importers: &empty_importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy {
                factor: 5.0,
                max_seconds: Some(0.5),
            },
            max_workers: Some(1),
            schemata_mode: SchemataMode::Isolated,
            checkpoint: None,
        };
        match execute_vitest_schemata_plan(
            &SchemataPlanArgs {
                req: &timeout_req,
                config: &cfg,
                fallback: &fallback,
                unfiltered_fallback: &fallback,
                cwd: &tmp,
            },
            &mut SchemataResources {
                pool: &mut pool,
                tiers: std::slice::from_ref(&cfg),
                batch_targets: &[],
            },
            &SubprocessPassRunner,
            &mut baselines,
        ) {
            SchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                assert_eq!(
                    outcomes.get(&sites[0].mutation_id).map(String::as_str),
                    Some("timeout"),
                    "hanging mutant must be recorded as timeout, never killed"
                );
                assert_eq!(
                    outcomes.get(&sites[1].mutation_id).map(String::as_str),
                    Some("killed")
                );
            }
            _ => panic!("expected Completed"),
        }
        drop(pool);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn schemata_tiered_escalation_hit_probe_and_shared_batch_cross_file_reuse() {
        let src_a = "export function fa(x: number): boolean {\n  return x > 0;\n}\n";
        let src_b = "export function fb(y: number): boolean {\n  return y === 1;\n}\n";
        let (tmp, path_a) = make_fake_vitest_repo(
            "schemata_synergy",
            r#"
import fs from 'node:fs';
import path from 'node:path';
export async function createVitest(_mode, cli, viteOverrides) {
  const cwd = process.cwd();
  fs.appendFileSync(path.join(cwd, 'boots.log'), `boot:${cli.isolate}\n`);
  const sch = (viteOverrides?.plugins || []).find((p) => p.name === 'mutator:in-memory-schemata');
  let active = 0;
  let probing = false;
  const proj = {
    config: { setupFiles: [] },
    serializedConfig: { setupFiles: [] },
    createSpecification(moduleId, opts) {
      return { moduleId, project: proj, testIds: opts?.testIds || [] };
    },
    provide(k, v) {
      if (k === '__mutator_active__') active = v;
      if (k === '__mutator_probing__') probing = v;
    },
    vite: { moduleGraph: { getModulesByFile: () => null, invalidateModule: () => {} } },
  };
  return {
    config: { root: cwd },
    projects: [proj],
    provide(k, v) {
      if (k === '__mutator_active__') active = v;
      if (k === '__mutator_probing__') probing = v;
    },
    state: { filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() },
    watcher: { changedTests: new Set(), invalidates: new Set() },
    clearSpecificationsCache() {},
    async getRelevantTestSpecifications(filters) {
      return (filters || []).map((f) => ({ moduleId: path.resolve(cwd, f).replace(/\\/g, '/'), project: proj }));
    },
    async runTestSpecifications(specList) {
      const names = specList.map((s) => path.basename(s.moduleId));
      const ids = specList.map((s) => s.testIds || []);
      fs.appendFileSync(path.join(cwd, 'runs.log'), JSON.stringify({ active, probing, names, ids }) + '\n');
      if (active === 0 && probing) {
        return {
          testModules: specList.map((s) => {
            const base = path.basename(s.moduleId);
            if (base === 'a.spec.ts') {
              return {
                moduleId: s.moduleId,
                ok: () => true,
                errors: () => [],
                diagnostic: () => ({ duration: 10 }),
                children: {
                  allTests: () => [
                    { id: 'ta1', name: 'ta1', diagnostic: () => ({ duration: 5 }), meta: () => ({ __mutHits: [1], __mutInfects: [1] }), result: () => ({ state: 'passed' }) },
                    { id: 'ta2', name: 'ta2', diagnostic: () => ({ duration: 5 }), meta: () => ({ __mutHits: [] }), result: () => ({ state: 'passed' }) },
                  ],
                },
              };
            }
            if (base === 'tier1.spec.ts') {
              return {
                moduleId: s.moduleId,
                ok: () => true,
                errors: () => [],
                diagnostic: () => ({ duration: 20 }),
                children: {
                  allTests: () => [
                    { id: 't1_0', name: 't1_0', diagnostic: () => ({ duration: 10 }), meta: () => ({ __mutHits: [2] }), result: () => ({ state: 'passed' }) },
                  ],
                },
              };
            }
            // b.spec.ts covers file B's disjoint IDs 3 and 4
            return {
              moduleId: s.moduleId,
              ok: () => true,
              errors: () => [],
              diagnostic: () => ({ duration: 15 }),
              children: {
                allTests: () => [
                  { id: 'tb1', name: 'tb1', diagnostic: () => ({ duration: 5 }), meta: () => ({ __mutHits: [3, 4], __mutInfects: [3] }), result: () => ({ state: 'passed' }) },
                ],
              },
            };
          }),
          unhandledErrors: [],
        };
      }
      if (active === 0) {
        return {
          testModules: specList.map((s) => ({
            moduleId: s.moduleId,
            ok: () => true,
            errors: () => [],
            children: { allTests: () => [{ id: 'c', name: 'c', result: () => ({ state: 'passed' }) }] },
          })),
          unhandledErrors: [],
        };
      }
      // Verify Schemata transform map contains requested file(s).
      const aOk = Boolean(sch?.transform?.('', path.resolve(cwd, 'src/demo.ts').replace(/\\/g, '/'))?.code);
      if (!aOk) throw new Error('missing transformed src/demo.ts');
      const killed = (active === 1 && names.includes('a.spec.ts'))
        || (active === 2 && names.includes('tier1.spec.ts'))
        || ((active === 3 || active === 4) && names.includes('b.spec.ts'));
      return {
        testModules: specList.map((s) => ({
          moduleId: s.moduleId,
          ok: () => !killed,
          errors: () => [],
          children: {
            allTests: () => [{
              id: 't',
              name: 't',
              result: () => killed ? { state: 'failed', errors: [new Error('killed')] } : { state: 'passed' },
            }],
          },
        })),
        unhandledErrors: [],
      };
    },
    async close() {},
  };
}
"#,
            src_a,
        );
        let path_b = tmp.join("src/b.ts");
        std::fs::write(&path_b, src_b).unwrap();
        let sites_a = sites_in_file(src_a, &path_a, &tmp, "src/demo.ts");
        let sites_b = sites_in_file(src_b, &path_b, &tmp, "src/b.ts");
        assert_eq!(sites_a.len(), 2);
        assert_eq!(sites_b.len(), 2);

        // Part 1: Tiered escalation + hit-probe per-test routing on ONE warm worker (1 boot total!).
        let tier0 = make_vitest_cfg(vec!["a.spec.ts".into()], FilterSource::ImportGraph, None);
        let tier1 = make_vitest_cfg(vec!["tier1.spec.ts".into()], FilterSource::ImportGraph, None);
        let fallback = Command::Argv(vec!["vitest".into()]);
        let plan_tiered = TestPlan::VitestPersistent {
            config: Box::new(tier0.clone()),
            fallback: fallback.clone(),
            unfiltered_fallback: fallback.clone(),
            cwd: tmp.clone(),
        };
        let empty_importers = HashSet::new();
        let req_tiered = FileExecutionRequest {
            root: &tmp,
            source: &path_a,
            file_key: "src/demo.ts",
            language: "typescript",
            original: src_a.as_bytes(),
            selected: &sites_a,
            plan: &plan_tiered,
            importers: &empty_importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        };
        let mut pool = None;
        let mut baselines = BaselineCache::new();
        match execute_vitest_schemata_plan(
            &SchemataPlanArgs {
                req: &req_tiered,
                config: &tier0,
                fallback: &fallback,
                unfiltered_fallback: &fallback,
                cwd: &tmp,
            },
            &mut SchemataResources {
                pool: &mut pool,
                tiers: &[tier0.clone(), tier1.clone()],
                batch_targets: &[],
            },
            &SubprocessPassRunner,
            &mut baselines,
        ) {
            SchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                assert_eq!(outcomes.get(&sites_a[0].mutation_id).map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get(&sites_a[1].mutation_id).map(String::as_str), Some("killed"));
            }
            _ => panic!("expected tiered Completed"),
        }
        // Only 1 Vitest boot across BOTH tiers, and site 1 routed specifically to testId ["ta1"]!
        let boots_t = std::fs::read_to_string(tmp.join("boots.log")).unwrap();
        assert_eq!(boots_t.lines().count(), 1, "tiered escalation must reuse warm worker");
        let runs_t = std::fs::read_to_string(tmp.join("runs.log")).unwrap();
        assert!(runs_t.contains(r#""active":1,"probing":false,"names":["a.spec.ts"],"ids":[["ta1"]]"#));
        assert!(runs_t.contains(r#""active":2,"probing":false,"names":["tier1.spec.ts"],"ids":[[]]"#));
        drop(pool);

        // Part 2: Shared multi-file explicit batch (like T5!) -> 1 boot + 1 probed baseline across 2 files!
        let _ = std::fs::remove_file(tmp.join("boots.log"));
        let _ = std::fs::remove_file(tmp.join("runs.log"));
        let batch_cfg = make_vitest_cfg(
            vec!["a.spec.ts".into(), "b.spec.ts".into()],
            FilterSource::Explicit,
            None,
        );
        let plan_batch = TestPlan::VitestPersistent {
            config: Box::new(batch_cfg.clone()),
            fallback: fallback.clone(),
            unfiltered_fallback: fallback.clone(),
            cwd: tmp.clone(),
        };
        let batch_targets = vec![
            BatchProbeTarget {
                rel: "src/demo.ts".into(),
                original: src_a.as_bytes().to_vec(),
                language: "typescript",
                selected: sites_a.clone(),
            },
            BatchProbeTarget {
                rel: "src/b.ts".into(),
                original: src_b.as_bytes().to_vec(),
                language: "typescript",
                selected: sites_b.clone(),
            },
        ];
        let mut batch_pool = None;
        let mut batch_baselines = BaselineCache::new();
        for (src, key, orig, sites) in [
            (&path_a, "src/demo.ts", src_a.as_bytes(), sites_a.as_slice()),
            (&path_b, "src/b.ts", src_b.as_bytes(), sites_b.as_slice()),
        ] {
            let req = FileExecutionRequest {
                root: &tmp,
                source: src,
                file_key: key,
                language: "typescript",
                original: orig,
                selected: sites,
                plan: &plan_batch,
                importers: &empty_importers,
                tiered_specs: None,
                full_graph: false,
                timeout_policy: TimeoutPolicy::default(),
                max_workers: Some(1),
                schemata_mode: SchemataMode::Auto,
                checkpoint: None,
            };
            match execute_vitest_schemata_plan(
                &SchemataPlanArgs {
                    req: &req,
                    config: &batch_cfg,
                    fallback: &fallback,
                    unfiltered_fallback: &fallback,
                    cwd: &tmp,
                },
                &mut SchemataResources {
                    pool: &mut batch_pool,
                    tiers: std::slice::from_ref(&batch_cfg),
                    batch_targets: &batch_targets,
                },
                &SubprocessPassRunner,
                &mut batch_baselines,
            ) {
                SchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                    assert_eq!(outcomes.len(), 2);
                    assert_eq!(outcomes.get(&sites[0].mutation_id).map(String::as_str), Some("killed"));
                }
                _ => panic!("expected batch Completed for {key}"),
            }
        }
        drop(batch_pool);
        assert!(!tmp.join("target").exists(), "zero target overlays in batch mode");
        let batch_boots = std::fs::read_to_string(tmp.join("boots.log")).unwrap();
        assert_eq!(batch_boots.lines().count(), 1, "shared batch must reuse 1 warm worker across files");
        let batch_runs = std::fs::read_to_string(tmp.join("runs.log")).unwrap();
        let probed_count = batch_runs.lines().filter(|l| l.contains(r#""probing":true"#)).count();
        assert_eq!(probed_count, 1, "shared batch must run probed baseline ONLY ONCE across both files");
        // File B's disjoint IDs (3 and 4) routed ONLY to b.spec.ts (never a.spec.ts)!
        assert!(batch_runs.contains(r#""active":3,"probing":false,"names":["b.spec.ts"]"#));
        assert!(batch_runs.contains(r#""active":4,"probing":false,"names":["b.spec.ts"]"#));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn schemata_packs_disjoint_mutants_skips_uninfected_and_falls_back_on_batch_error() {
        let source = "export function f(a: number, b: number, c: number) {\n  return (a > 0) && (b > 0) && (c > 0);\n}\n";
        let (tmp, src_path) = make_fake_vitest_repo(
            "schemata_pack",
            r#"
import fs from 'node:fs';
import path from 'node:path';
export async function createVitest(_mode, cli) {
  let active = 0;
  let activeIds = [];
  let probing = false;
  const proj = {
    config: { bail: 1, isolate: cli.isolate !== false },
    serializedConfig: { bail: 1 },
    provide(k, v) {
      if (k === '__mutator_active__') active = v;
      if (k === '__mutator_active_ids__') activeIds = v;
      if (k === '__mutator_probing__') probing = v;
    },
    createSpecification(moduleId, opts) { return { moduleId, testIds: opts?.testIds || [], project: proj }; },
    vite: { moduleGraph: { getModulesByFile: () => null, invalidateModule: () => {} } },
  };
  const cfg = { root: process.cwd(), bail: 1, isolate: cli.isolate !== false };
  return {
    config: cfg,
    projects: [proj],
    provide(k, v) {
      if (k === '__mutator_active__') active = v;
      if (k === '__mutator_active_ids__') activeIds = v;
      if (k === '__mutator_probing__') probing = v;
    },
    state: { filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() },
    watcher: { changedTests: new Set(), invalidates: new Set() },
    async getRelevantTestSpecifications() { return [{ moduleId: 's.spec.ts', project: proj }]; },
    async runTestSpecifications(specs) {
      const logLine = JSON.stringify({ active, activeIds, probing, bail: cfg.bail, ids: specs.map((s) => s.testIds || []) });
      fs.appendFileSync(path.join(process.cwd(), 'runs.log'), logLine + '\n');
      if (probing) {
        return {
          testModules: [{
            moduleId: 's.spec.ts',
            ok: () => true,
            errors: () => [],
            children: {
              allTests: () => [
                { id: 't1', name: 't1', meta: () => ({ __mutHits: [1, 3, 4], __mutInfects: [1] }), result: () => ({ state: 'passed' }) },
                { id: 't2', name: 't2', meta: () => ({ __mutHits: [2, 3], __mutInfects: [2, 3] }), result: () => ({ state: 'passed' }) },
                { id: 't3', name: 't3', meta: () => ({ __mutHits: [], __mutInfects: [] }), result: () => ({ state: 'passed' }) },
              ],
            },
          }],
          unhandledErrors: [],
        };
      }
      if (activeIds.length > 0 && fs.existsSync(path.join(process.cwd(), 'fail-batch'))) {
        return {
          testModules: [{
            moduleId: 's.spec.ts',
            ok: () => false,
            errors: () => [new Error('module boom')],
            children: { allTests: () => [] },
          }],
          unhandledErrors: [new Error('module boom')],
        };
      }
      if (activeIds.length > 0) {
        // Disjoint batch: fail t1 (kills site 1), pass t2 (site 2 survives).
        return {
          testModules: [{
            moduleId: 's.spec.ts',
            ok: () => false,
            errors: () => [],
            children: {
              allTests: () => [
                { id: 't1', name: 't1', result: () => ({ state: 'failed', errors: [new Error('k1')] }) },
                { id: 't2', name: 't2', result: () => ({ state: 'passed' }) },
              ],
            },
          }],
          unhandledErrors: [],
        };
      }
      const killed = active === 1;
      return {
        testModules: [{
          moduleId: 's.spec.ts',
          ok: () => !killed,
          errors: () => [],
          children: {
            allTests: () => [
              { id: 't1', name: 't1', result: () => ({ state: killed ? 'failed' : 'passed', errors: killed ? [new Error('k')] : [] }) },
            ],
          },
        }],
        unhandledErrors: [],
      };
    },
    async close() {},
  };
}
"#,
            source,
        );
        let all_sites: Vec<Site> = sites_in_file(source, &src_path, &tmp, "src/demo.ts")
            .into_iter()
            .filter(|s| s.original == ">" || s.original == "&&")
            .take(4)
            .collect();
        assert_eq!(all_sites.len(), 4);

        let cfg = make_vitest_cfg(vec!["s.spec.ts".into()], FilterSource::Explicit, Some(true));
        let fallback = Command::Argv(vec!["vitest".into()]);
        let plan = TestPlan::VitestPersistent {
            config: Box::new(cfg.clone()),
            fallback: fallback.clone(),
            unfiltered_fallback: fallback.clone(),
            cwd: tmp.clone(),
        };
        let empty_importers = HashSet::new();
        let req = FileExecutionRequest {
            root: &tmp,
            source: &src_path,
            file_key: "src/demo.ts",
            language: "typescript",
            original: source.as_bytes(),
            selected: &all_sites,
            plan: &plan,
            importers: &empty_importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        };

        // Run 1: Packed disjoint batch (sites 1 & 2 packed into 1 run with bail=0; site 4 skipped via no-infection).
        let mut pool = None;
        let mut baselines = BaselineCache::new();
        let res1 = execute_vitest_schemata_plan(
            &SchemataPlanArgs {
                req: &req,
                config: &cfg,
                fallback: &fallback,
                unfiltered_fallback: &fallback,
                cwd: &tmp,
            },
            &mut SchemataResources {
                pool: &mut pool,
                tiers: std::slice::from_ref(&cfg),
                batch_targets: &[],
            },
            &SubprocessPassRunner,
            &mut baselines,
        );
        match res1 {
            SchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                assert_eq!(outcomes.get(&all_sites[0].mutation_id).map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get(&all_sites[1].mutation_id).map(String::as_str), Some("survived"));
                assert_eq!(outcomes.get(&all_sites[2].mutation_id).map(String::as_str), Some("survived"));
                assert_eq!(outcomes.get(&all_sites[3].mutation_id).map(String::as_str), Some("survived"));
            }
            _ => panic!("expected Completed"),
        }
        let runs1 = std::fs::read_to_string(tmp.join("runs.log")).unwrap();
        let packed_line = runs1.lines().find(|l| l.contains(r#""activeIds":[1,2]"#)).expect("expected packed run");
        assert!(packed_line.contains(r#""bail":0"#), "packed run must disable bail: {packed_line}");
        assert!(!runs1.contains(r#""active":4"#) && !runs1.contains(r#""activeIds":[1,2,4]"#), "site 4 must skip in 0ms");
        // Verify total mutant runs == 2 (one packed batch for 1+2, one single run for 3) — site 4 skipped!
        let mutant_runs1 = runs1.lines().filter(|l| l.contains(r#""probing":false"#)).count();
        assert_eq!(mutant_runs1, 2, "expected 1 packed + 1 single run, got:\n{runs1}");
        drop(pool);

        // Run 2: Module-level error in packed batch falls back cleanly to individual site runs!
        let _ = std::fs::remove_file(tmp.join("runs.log"));
        std::fs::write(tmp.join("fail-batch"), "1").unwrap();
        let mut pool2 = None;
        let mut baselines2 = BaselineCache::new();
        let res2 = execute_vitest_schemata_plan(
            &SchemataPlanArgs {
                req: &req,
                config: &cfg,
                fallback: &fallback,
                unfiltered_fallback: &fallback,
                cwd: &tmp,
            },
            &mut SchemataResources {
                pool: &mut pool2,
                tiers: std::slice::from_ref(&cfg),
                batch_targets: &[],
            },
            &SubprocessPassRunner,
            &mut baselines2,
        );
        match res2 {
            SchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                assert_eq!(outcomes.get(&all_sites[0].mutation_id).map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get(&all_sites[1].mutation_id).map(String::as_str), Some("survived"));
            }
            _ => panic!("expected Completed on fallback"),
        }
        let runs2 = std::fs::read_to_string(tmp.join("runs.log")).unwrap();
        assert!(runs2.contains(r#""active":1,"activeIds":[]"#), "must fall back to individual site 1:\n{runs2}");
        assert!(runs2.contains(r#""active":2,"activeIds":[]"#), "must fall back to individual site 2:\n{runs2}");
        drop(pool2);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn prepare_bundle_enables_multi_file_batching_for_import_graph() {
        let src_a = "export function a(x: number) { return x > 0; }\n";
        let src_b = "export function b(y: number) { return y > 0; }\n";
        let tmp = std::env::temp_dir().join(format!("schemata_ig_batch_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        let path_a = tmp.join("src/a.ts");
        let path_b = tmp.join("src/b.ts");
        std::fs::write(&path_a, src_a).unwrap();
        std::fs::write(&path_b, src_b).unwrap();
        let sites_a = sites_in_file(src_a, &path_a, &tmp, "src/a.ts");
        let sites_b = sites_in_file(src_b, &path_b, &tmp, "src/b.ts");
        let batch_targets = vec![
            BatchProbeTarget {
                rel: "src/a.ts".into(),
                original: src_a.as_bytes().to_vec(),
                language: "typescript",
                selected: sites_a.clone(),
            },
            BatchProbeTarget {
                rel: "src/b.ts".into(),
                original: src_b.as_bytes().to_vec(),
                language: "typescript",
                selected: sites_b.clone(),
            },
        ];
        let tier0 = make_vitest_cfg(vec!["shared.spec.ts".into()], FilterSource::ImportGraph, Some(true));
        let fallback = Command::Argv(vec!["vitest".into()]);
        let plan = TestPlan::VitestPersistent {
            config: Box::new(tier0.clone()),
            fallback,
            unfiltered_fallback: Command::Argv(vec!["vitest".into()]),
            cwd: tmp.clone(),
        };
        let empty = HashSet::new();
        let req = FileExecutionRequest {
            root: &tmp,
            source: &path_a,
            file_key: "src/a.ts",
            language: "typescript",
            original: src_a.as_bytes(),
            selected: &sites_a,
            plan: &plan,
            importers: &empty,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        };
        let pool_key = SchemataPoolKey {
            base: PoolKey::from_config(&resolve_path(&tmp), &tmp, &tier0),
            force_isolate: true,
        };
        let pool = ReusableSchemataPool::create(&resolve_path(&tmp), pool_key).unwrap();
        let Ok((bundle, _)) = prepare_bundle(&req, &pool, &tier0, &tmp, &batch_targets) else {
            panic!("expected multi-file ImportGraph bundle");
        };
        assert_eq!(bundle.file_specs.len(), 2, "ImportGraph must compile multi-file batch bundle");
        assert!(bundle.batch_plans.is_some());
        drop(pool);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn mocked_tier_with_probe_loaded_skips_all_mutant_runs_on_single_worker() {
        let source = "export function g(x: number) { return x > 0; }\n";
        let (tmp, src_path) = make_fake_vitest_repo(
            "schemata_mocked_tier",
            r#"
import fs from 'node:fs';
import path from 'node:path';
export async function createVitest() {
  fs.appendFileSync(path.join(process.cwd(), 'boots.log'), 'boot\n');
  let active = 0;
  let probing = false;
  const proj = {
    config: { bail: 1, isolate: true },
    serializedConfig: { bail: 1 },
    provide(k, v) {
      if (k === '__mutator_active__') active = v;
      if (k === '__mutator_probing__') probing = v;
    },
    createSpecification(moduleId, opts) { return { moduleId, testIds: opts?.testIds || [], project: proj }; },
    vite: { moduleGraph: { getModulesByFile: () => null, invalidateModule: () => {} } },
  };
  return {
    config: { root: process.cwd(), bail: 1, isolate: true },
    projects: [proj],
    provide(k, v) {
      if (k === '__mutator_active__') active = v;
      if (k === '__mutator_probing__') probing = v;
    },
    state: { filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() },
    watcher: { changedTests: new Set(), invalidates: new Set() },
    async getRelevantTestSpecifications(filters) {
      return (filters || []).map((f) => ({ moduleId: f, project: proj }));
    },
    async runTestSpecifications(specs) {
      const spec = specs[0]?.moduleId || '';
      const logLine = JSON.stringify({ spec, active, probing });
      fs.appendFileSync(path.join(process.cwd(), 'runs.log'), logLine + '\n');
      const isTier0 = spec.includes('t0');
      const meta = isTier0
        ? { __mutProbeRan: true, __mutHits: [1], __mutInfects: [1] }
        : { __mutProbeRan: true, __mutHits: [], __mutInfects: [] };
      return {
        testModules: [{
          moduleId: spec,
          ok: () => true,
          errors: () => [],
          children: {
            allTests: () => [
              { id: 't1', name: 't1', meta: () => meta, result: () => ({ state: 'passed' }) },
            ],
          },
        }],
        unhandledErrors: [],
      };
    },
    async close() {},
  };
}
"#,
            source,
        );
        let site = sites_in_file(source, &src_path, &tmp, "src/demo.ts")
            .into_iter()
            .find(|s| s.original == ">")
            .expect("expected > site");
        let tier0 = make_vitest_cfg(vec!["t0.spec.ts".into()], FilterSource::Explicit, Some(true));
        let tier1 = make_vitest_cfg(vec!["t1.spec.ts".into()], FilterSource::Explicit, Some(true));
        let fallback = Command::Argv(vec!["vitest".into()]);
        let plan = TestPlan::VitestPersistent {
            config: Box::new(tier0.clone()),
            fallback: fallback.clone(),
            unfiltered_fallback: fallback.clone(),
            cwd: tmp.clone(),
        };
        let empty = HashSet::new();
        let req = FileExecutionRequest {
            root: &tmp,
            source: &src_path,
            file_key: "src/demo.ts",
            language: "typescript",
            original: source.as_bytes(),
            selected: std::slice::from_ref(&site),
            plan: &plan,
            importers: &empty,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(2),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        };
        let mut pool = None;
        let mut baselines = BaselineCache::new();
        let tiers = [tier0.clone(), tier1];
        let res = execute_vitest_schemata_plan(
            &SchemataPlanArgs {
                req: &req,
                config: &tier0,
                fallback: &fallback,
                unfiltered_fallback: &fallback,
                cwd: &tmp,
            },
            &mut SchemataResources {
                pool: &mut pool,
                tiers: &tiers,
                batch_targets: &[],
            },
            &SubprocessPassRunner,
            &mut baselines,
        );
        match res {
            SchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                assert_eq!(outcomes.get(&site.mutation_id).map(String::as_str), Some("survived"));
            }
            _ => panic!("expected Completed"),
        }
        let runs = std::fs::read_to_string(tmp.join("runs.log")).unwrap();
        let tier1_mutant_runs = runs
            .lines()
            .filter(|l| l.contains("t1.spec.ts") && l.contains(r#""probing":false"#))
            .count();
        assert_eq!(tier1_mutant_runs, 0, "mocked tier 1 must skip all mutant runs:\n{runs}");
        let boots = std::fs::read_to_string(tmp.join("boots.log")).unwrap();
        assert_eq!(boots.lines().count(), 1, "mocked tier 1 must reuse single worker:\n{boots}");
        drop(pool);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
