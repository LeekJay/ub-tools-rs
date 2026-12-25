//! Per-run worker context, tiered overlay computation, and unified file-plan dispatch.
//!
//! Low-level symlink overlay and subprocess helpers live in [`crate::overlay`];
//! persistent Vitest session orchestration lives in [`crate::vitest_session`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::import_graph::has_js_extension;
pub use crate::import_graph::{ImportGraph, importers_of};
use crate::model::Site;
use crate::overlay::{SubprocessPoolArgs, execute_subprocess_plan, run_subprocess_pool};
pub use crate::overlay::{
    CONFIGS, CheckpointSink, MutantRunConfig, SKIP_LINK, apply_site, apply_site_bytes,
    create_workers, delete_tree, delete_tree_with, execute_site, mapped_cwd, new_run_dir, symlink,
    worker_count,
};
pub(crate) use crate::overlay::{FileExecutionRequest, PlanExecutionOutcome};
use crate::path_util::{relative_posix, resolve_path};
use crate::probe::BatchProbeTarget;
use crate::python_runner::{
    PythonSchemataExecution, ReusablePythonPool, execute_python_schemata_plan_with_killers,
};
use crate::runner::{BaselineCache, Command, Runner, SchemataMode, TestPlan};
use crate::rust_runner::{ReusableRustPool, execute_rust_schemata_plan};
use crate::schemata_runner::{
    ReusableSchemataPool, SchemataExecution, SchemataPlanArgs, SchemataResources,
    execute_vitest_schemata_plan,
};
use crate::vitest::VitestConfig;
use crate::vitest_session::{
    ReusableVitestPool, SessionResources, VitestPlanInput, build_execution_tiers,
    execute_vitest_persistent_plan,
};

/// Per-run worker state caching the repository's alias-aware `ImportGraph`, persistent runner
/// fallback state, and cross-file reusable Vitest worker pool.
#[derive(Debug, Default)]
pub struct WorkerContext {
    cached: Option<(PathBuf, ImportGraph)>,
    disabled_persistent_cwds: HashSet<PathBuf>,
    use_cache: bool,
    pub(crate) reusable_pool: Option<ReusableVitestPool>,
    pub(crate) reusable_schemata_pool: Option<ReusableSchemataPool>,
    pub(crate) reusable_python_pool: Option<ReusablePythonPool>,
    pub(crate) reusable_rust_pool: Option<ReusableRustPool>,
    batch_files: Vec<String>,
    batch_probe_targets: Vec<BatchProbeTarget>,
}

impl WorkerContext {
    /// Create an empty worker context without disk cache persistence.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a worker context that optionally persists the JS/TS `ImportGraph` specifier cache.
    pub fn with_cache(use_cache: bool) -> Self {
        Self {
            use_cache,
            ..Self::default()
        }
    }

    /// Register all relative source files in a multi-file batch so reusable overlays can
    /// pre-materialize every target file and its importers before Vitest caches symlink realpaths.
    pub fn set_batch_files(&mut self, root: &Path, files: &[PathBuf]) {
        let root_resolved = resolve_path(root);
        self.batch_files = files
            .iter()
            .filter_map(|f| relative_posix(f, &root_resolved))
            .collect();
    }

    pub(crate) fn batch_files(&self) -> &[String] {
        &self.batch_files
    }

    pub(crate) fn set_batch_probe_targets(&mut self, targets: Vec<BatchProbeTarget>) {
        self.batch_probe_targets = targets;
    }

    pub(crate) fn batch_probe_targets(&self) -> &[BatchProbeTarget] {
        &self.batch_probe_targets
    }

    pub(crate) fn is_persistent_disabled(&self, cwd: &Path) -> bool {
        self.disabled_persistent_cwds.contains(&resolve_path(cwd))
    }

    pub(crate) fn disable_persistent(&mut self, cwd: PathBuf) {
        self.disabled_persistent_cwds.insert(resolve_path(&cwd));
    }

    fn ensure_graph(&mut self, root: &Path) -> (&PathBuf, &ImportGraph) {
        let root_resolved = if self.cached.as_ref().is_some_and(|(r, _)| r == root) {
            root.to_path_buf()
        } else {
            resolve_path(root)
        };
        let needs_build = !self.cached.as_ref().is_some_and(|(r, _)| r == &root_resolved);
        if needs_build {
            let graph = ImportGraph::build_with_cache(&root_resolved, self.use_cache);
            self.cached = Some((root_resolved, graph));
        }
        let (r, g) = self.cached.as_ref().expect("graph cached");
        (r, g)
    }

    /// Look up transitive JS/TS/Vue importers with shortest BFS depth (resolving path aliases).
    pub fn importers_with_depth(&mut self, root: &Path, relative: &str) -> HashMap<String, usize> {
        if !has_js_extension(Path::new(relative)) {
            return HashMap::new();
        }
        let (_, graph) = self.ensure_graph(root);
        graph.importers_with_depth(relative)
    }

    /// Look up transitive JS/TS/Vue importers for `relative` under `root`, caching the graph per root.
    pub fn importers_of(&mut self, root: &Path, relative: &str) -> HashSet<String> {
        self.importers_with_depth(root, relative).into_keys().collect()
    }

    /// Compute the exact minimal overlay importer subgraph `R(target) ∩ F(test_filters)` for a run
    /// executing `test_filters` (paths relative to `cwd`).
    pub fn overlay_importers_for_specs(
        &mut self,
        root: &Path,
        target_rel: &str,
        cwd: &Path,
        test_filters: &[String],
    ) -> HashSet<String> {
        if !has_js_extension(Path::new(target_rel)) {
            return HashSet::new();
        }
        let (root_resolved, graph) = self.ensure_graph(root);
        if test_filters.is_empty() {
            return graph.importers_of(target_rel);
        }
        let cwd_resolved = resolve_path(cwd);
        let mut spec_rels = Vec::with_capacity(test_filters.len());
        for filter in test_filters {
            let joined = cwd_resolved.join(filter);
            if let Some(rel) = relative_posix(&joined, root_resolved) {
                spec_rels.push(rel);
            } else {
                return graph.importers_of(target_rel);
            }
        }
        graph.overlay_importers_for_specs(target_rel, &spec_rels)
    }
}

fn add_batch_overlay_importers(
    ctx: &mut WorkerContext,
    root_resolved: &Path,
    relative: &str,
    cwd: &Path,
    tier_cfg: &VitestConfig,
    batch_list: &[String],
    set: &mut HashSet<String>,
) {
    for bf in batch_list {
        if bf != relative {
            set.insert(bf.clone());
        }
        let bf_imps = if tier_cfg.test_filters.is_empty() {
            ctx.importers_of(root_resolved, bf)
        } else {
            ctx.overlay_importers_for_specs(root_resolved, bf, cwd, &tier_cfg.test_filters)
        };
        for imp in bf_imps {
            if imp != relative {
                set.insert(imp);
            }
        }
    }
}

fn compute_tier_overlays(
    ctx: &mut WorkerContext,
    root_resolved: &Path,
    relative: &str,
    cwd: &Path,
    tiers: &[VitestConfig],
    fallback_importers: &HashSet<String>,
) -> Vec<HashSet<String>> {
    let batch_list = ctx.batch_files().to_vec();
    let mut per_tier = Vec::with_capacity(tiers.len());
    for (tier_i, tier_cfg) in tiers.iter().enumerate() {
        let mut set = if tier_cfg.test_filters.is_empty() {
            fallback_importers.clone()
        } else {
            ctx.overlay_importers_for_specs(root_resolved, relative, cwd, &tier_cfg.test_filters)
        };
        if tier_i == 0 && batch_list.len() > 1 {
            add_batch_overlay_importers(
                ctx,
                root_resolved,
                relative,
                cwd,
                tier_cfg,
                &batch_list,
                &mut set,
            );
        }
        per_tier.push(set);
    }
    per_tier
}

/// Unified per-file execution: runs baseline + overlays + parallel workers with automatic fallback.
pub(crate) fn execute_file_plan<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    ctx: &mut WorkerContext,
) -> PlanExecutionOutcome {
    if req.selected.is_empty() {
        return PlanExecutionOutcome::Completed {
            outcomes: HashMap::new(),
            killers: HashMap::new(),
        };
    }
    match req.plan {
        TestPlan::Subprocess { command, cwd } => {
            execute_subprocess_plan(req, runner, baselines, command, cwd, None)
        }
        TestPlan::PythonPersistent { command, cwd } => {
            dispatch_python_persistent(req, command, cwd, runner, baselines, ctx)
        }
        TestPlan::RustSchemata { command, cwd } => {
            dispatch_rust_schemata(req, command, cwd, runner, baselines, ctx)
        }
        TestPlan::VitestPersistent {
            config,
            fallback,
            unfiltered_fallback,
            cwd,
        } => dispatch_vitest_persistent(
            req,
            &VitestPlanInput {
                config,
                fallback,
                unfiltered_fallback,
                cwd,
            },
            runner,
            baselines,
            ctx,
        ),
    }
}

fn dispatch_python_persistent<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    command: &Command,
    cwd: &Path,
    runner: &R,
    baselines: &mut BaselineCache,
    ctx: &mut WorkerContext,
) -> PlanExecutionOutcome {
    if !runner.allows_persistent_sessions() || req.schemata_mode == SchemataMode::Disabled {
        return execute_subprocess_plan(req, runner, baselines, command, cwd, None);
    }
    let result = execute_python_schemata_plan_with_killers(
        req,
        runner,
        baselines,
        &mut ctx.reusable_python_pool,
        command,
        cwd,
    );
    match result.execution {
        PythonSchemataExecution::Done(outcome) => outcome,
        PythonSchemataExecution::Unavailable { reason } => {
            eprintln!(
                "[mutator] WARN: Python schemata unavailable ({reason}); falling back to subprocess."
            );
            execute_subprocess_plan(req, runner, baselines, command, cwd, None)
        }
    }
}

fn dispatch_rust_schemata<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    command: &Command,
    cwd: &Path,
    runner: &R,
    baselines: &mut BaselineCache,
    ctx: &mut WorkerContext,
) -> PlanExecutionOutcome {
    if !runner.allows_persistent_sessions() || req.schemata_mode == SchemataMode::Disabled {
        return execute_subprocess_plan(req, runner, baselines, command, cwd, None);
    }
    execute_rust_schemata_plan(
        req,
        runner,
        baselines,
        &mut ctx.reusable_rust_pool,
        command,
        cwd,
    )
    .plan_outcome
}

fn try_execute_vitest_schemata<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    plan: &VitestPlanInput<'_>,
    tiers: &[VitestConfig],
    batch_targets: &[BatchProbeTarget],
    runner: &R,
    baselines: &mut BaselineCache,
    ctx: &mut WorkerContext,
) -> Option<PlanExecutionOutcome> {
    if req.schemata_mode == SchemataMode::Disabled || !crate::schemata::supports_language(req.language)
    {
        return None;
    }
    let args = SchemataPlanArgs {
        req,
        config: plan.config,
        fallback: plan.fallback,
        unfiltered_fallback: plan.unfiltered_fallback,
        cwd: plan.cwd,
    };
    let mut resources = SchemataResources {
        pool: &mut ctx.reusable_schemata_pool,
        tiers,
        batch_targets,
    };
    match execute_vitest_schemata_plan(&args, &mut resources, runner, baselines) {
        SchemataExecution::Done(outcome) => Some(outcome),
        SchemataExecution::Unavailable {
            reason,
            record_cwd_disable,
        } => {
            eprintln!(
                "[mutator] WARN: Vitest schemata unavailable ({reason}); falling back to overlay worker."
            );
            if record_cwd_disable {
                ctx.disable_persistent(plan.cwd.to_path_buf());
            }
            None
        }
    }
}

fn dispatch_vitest_persistent<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    plan: &VitestPlanInput<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    ctx: &mut WorkerContext,
) -> PlanExecutionOutcome {
    if !runner.allows_persistent_sessions() || ctx.is_persistent_disabled(plan.cwd) {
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
    let tiers = build_execution_tiers(req.tiered_specs.as_ref(), plan.config, req.full_graph);
    let batch_targets = ctx.batch_probe_targets().to_vec();
    if let Some(outcome) =
        try_execute_vitest_schemata(req, plan, &tiers, &batch_targets, runner, baselines, ctx)
    {
        return outcome;
    }

    // If Schemata skipped eager ImportGraph and fell back, populate importers lazily for overlays/subprocess.
    let lazy_importers = (req.importers.is_empty() && has_js_extension(Path::new(&relative)))
        .then(|| ctx.importers_of(&root_resolved, &relative));
    let eff_importers = lazy_importers.as_ref().unwrap_or(req.importers);
    let fallback_req = FileExecutionRequest {
        importers: eff_importers,
        tiered_specs: req.tiered_specs.clone(),
        ..*req
    };
    if ctx.is_persistent_disabled(plan.cwd) {
        return execute_subprocess_plan(
            &fallback_req,
            runner,
            baselines,
            plan.fallback,
            plan.cwd,
            plan.config.config_file.as_deref(),
        );
    }

    let tier_overlays =
        compute_tier_overlays(ctx, &root_resolved, &relative, plan.cwd, &tiers, eff_importers);
    let mut persistent_disabled = false;
    let outcome = {
        let mut resources = SessionResources {
            pool: &mut ctx.reusable_pool,
            persistent_disabled: &mut persistent_disabled,
            tiers: &tiers,
            tier_overlays: &tier_overlays,
            batch_targets: &batch_targets,
        };
        execute_vitest_persistent_plan(&fallback_req, plan, &mut resources, runner, baselines)
    };
    if persistent_disabled {
        ctx.disable_persistent(plan.cwd.to_path_buf());
    }
    outcome
}

/// Mutate `sites` in parallel overlays of `root`, storing statuses in `outcomes`.
pub fn run_mutants<R: Runner + Sync>(
    source: &Path,
    sites: &[Site],
    max_workers: Option<usize>,
    runner: &R,
    cfg: &MutantRunConfig<'_>,
    outcomes: &mut HashMap<String, String>,
) -> std::io::Result<()> {
    if sites.is_empty() {
        return Ok(());
    }
    let mut ctx = WorkerContext::new();
    let root_resolved = resolve_path(cfg.root);
    let relative = relative_posix(source, &root_resolved)
        .ok_or_else(|| std::io::Error::other("source is outside project root"))?;
    let importers = ctx.importers_of(&root_resolved, &relative);
    let pool_args = SubprocessPoolArgs {
        source,
        sites,
        max_workers,
        cfg,
        importers: &importers,
        baseline_seconds: None,
        checkpoint: None,
        extra_config: None,
    };
    run_subprocess_pool(&pool_args, runner, outcomes)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::overlay::{
        ProgressTracker, SiteRunOutcome, WorkerOverlaySpec, create_workers_with_extras,
        execute_site_impl, outcome_from_command, read_configs, read_nested_configs,
        resolve_extra_config_rel, resolve_subprocess_baseline, tail_lines, worker_count_for,
        write_overlay_file,
    };
    use crate::routing::TieredSpecs;
    use crate::runner::{Command, CommandResult, TimeoutPolicy};
    use crate::vitest::{FilterSource, VitestLauncher};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mutator_workers_test_{name}_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_fake_vitest_pkg(root: &Path, pkg_name: &str, node_mjs: &str) {
        std::fs::create_dir_all(root.join("node_modules/vitest")).unwrap();
        std::fs::write(
            root.join("package.json"),
            format!(r#"{{"name":"{pkg_name}","type":"module"}}"#),
        )
        .unwrap();
        std::fs::write(
            root.join("node_modules/vitest/package.json"),
            r#"{"name":"vitest","type":"module","exports":{"./node":"./node.mjs"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("node_modules/vitest/node.mjs"), node_mjs).unwrap();
    }

    fn sample_vitest_config(filters: Vec<String>, source: FilterSource) -> VitestConfig {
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

    struct FakeRunner(std::sync::Arc<Mutex<Vec<Vec<u8>>>>, PathBuf);

    impl Runner for FakeRunner {
        fn is_verbose(&self) -> bool {
            false
        }
        fn run(&self, _command: &Command, _cwd: &Path, _timeout: Option<f64>) -> CommandResult {
            let observed = std::fs::read(&self.1).unwrap();
            self.0.lock().unwrap().push(observed);
            CommandResult {
                code: 1,
                timed_out: false,
                seconds: 0.01,
                output: String::new(),
            }
        }
    }

    #[test]
    fn execute_preserves_crlf_line_endings() {
        let tmp = temp_dir("crlf");
        let root = tmp.join("root");
        let worker = tmp.join("worker");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(worker.join("src")).unwrap();
        let original = b"def f():\r\n    return 1 + 2\r\n";
        let worker_file = worker.join("src").join("demo.py");
        std::fs::write(&worker_file, original).unwrap();
        let offset = original.iter().position(|&b| b == b'+').unwrap();
        let site = Site {
            file: "src/demo.py".into(),
            namespace: "demo".into(),
            form_id: "defn/f".into(),
            name: "f".into(),
            line: 2,
            start: offset,
            end: offset + 1,
            original: "+".into(),
            mutant: "-".into(),
            category: "arithmetic".into(),
            mutation_id: "m1".into(),
            anchor_line: 2,
        };
        let observed = std::sync::Arc::new(Mutex::new(Vec::new()));
        let runner = FakeRunner(observed.clone(), worker_file.clone());
        let cmd = Command::Argv(vec!["pytest".into()]);
        let cfg = MutantRunConfig {
            root: &root,
            original,
            command: &cmd,
            cwd: &root,
            timeout: 5.0,
            file_key: "src/demo.py",
        };
        let status = execute_site(&worker, &site, "src/demo.py", &runner, &cfg);
        assert_eq!(status, "killed");
        let seen = observed.lock().unwrap();
        assert_eq!(
            seen.as_slice(),
            &[b"def f():\r\n    return 1 - 2\r\n".to_vec()]
        );
        assert_eq!(std::fs::read(&worker_file).unwrap(), original);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn execute_site_impl_reports_killed_survived_and_timeout_labels() {
        struct StubOutcomeRunner {
            code: i32,
            timed_out: bool,
            seconds: f64,
        }
        impl Runner for StubOutcomeRunner {
            fn is_verbose(&self) -> bool {
                false
            }
            fn run(&self, _command: &Command, _cwd: &Path, _timeout: Option<f64>) -> CommandResult {
                CommandResult {
                    code: self.code,
                    timed_out: self.timed_out,
                    seconds: self.seconds,
                    output: String::new(),
                }
            }
        }

        let tmp = temp_dir("outcome_labels");
        let root = tmp.join("root");
        let worker = tmp.join("worker");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(worker.join("src")).unwrap();
        let original = b"def f():\n    return 1 + 2\n";
        let worker_file = worker.join("src").join("demo.py");
        std::fs::write(&worker_file, original).unwrap();
        let offset = original.iter().position(|&b| b == b'+').unwrap();
        let site = Site {
            file: "src/demo.py".into(),
            namespace: "demo".into(),
            form_id: "defn/f".into(),
            name: "f".into(),
            line: 2,
            start: offset,
            end: offset + 1,
            original: "+".into(),
            mutant: "-".into(),
            category: "arithmetic".into(),
            mutation_id: "m1".into(),
            anchor_line: 2,
        };
        let cmd = Command::Argv(vec!["pytest".into()]);
        let cfg = MutantRunConfig {
            root: &root,
            original,
            command: &cmd,
            cwd: &root,
            timeout: 5.0,
            file_key: "src/demo.py",
        };

        for (code, timed_out, seconds, expected_status, expected_label) in [
            (1, false, 1.25, "killed", "KILLED"),
            (0, false, 0.5, "survived", "SURVIVED"),
            (0, true, 2.0, "timeout", "TIMEOUT"),
        ] {
            let runner = StubOutcomeRunner {
                code,
                timed_out,
                seconds,
            };
            let outcome =
                execute_site_impl(&worker, &site, "src/demo.py", &runner, &cfg, &worker, true);
            assert_eq!(outcome.status, expected_status);
            assert_eq!(outcome.label, expected_label);
            assert!((outcome.seconds - seconds).abs() < f64::EPSILON);
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn delete_tree_unlinks_symlink_without_following() {
        let tmp = temp_dir("sym");
        let real = tmp.join("project");
        std::fs::create_dir_all(&real).unwrap();
        let kept = real.join("important.txt");
        std::fs::write(&kept, "keep").unwrap();

        let tree = tmp.join("worker");
        std::fs::create_dir_all(&tree).unwrap();
        symlink(&tree.join("src"), &real).unwrap();
        let link_root = tmp.join("worker-link");
        symlink(&link_root, &real).unwrap();

        delete_tree(&tree).unwrap();
        delete_tree(&link_root).unwrap();
        assert!(!tree.exists());
        assert!(!link_root.exists());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "keep");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn importers_and_workers_create_private_copies() {
        let root = temp_dir("importers");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        let find = root.join("src").join("find.mjs");
        std::fs::write(&find, "export const value = \"real\";\n").unwrap();
        std::fs::write(
            root.join("src").join("find.test.mjs"),
            "import { value } from \"./find.mjs\";\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src").join("notes.mjs"),
            "export const notes = 1;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("tests").join("use.mjs"),
            "import { value } from \"../src/find.mjs\";\n",
        )
        .unwrap();
        let base = new_run_dir(&root).unwrap();
        let workers = create_workers(
            &base,
            &root,
            "src/find.mjs",
            &std::fs::read(&find).unwrap(),
            1,
        )
        .unwrap();
        let w = &workers[0];
        assert!(w.join("src").join("find.mjs").is_file());
        assert!(
            !std::fs::symlink_metadata(w.join("src").join("find.mjs"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            !std::fs::symlink_metadata(w.join("src").join("find.test.mjs"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            !std::fs::symlink_metadata(w.join("tests").join("use.mjs"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            std::fs::symlink_metadata(w.join("src").join("notes.mjs"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        delete_tree(&base).unwrap();
        assert!(!base.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn import_graph_and_worker_context_handle_transitive_esm_index_escaping_and_reuse() {
        let root = temp_dir("import_graph");
        std::fs::create_dir_all(root.join("src").join("sub")).unwrap();
        std::fs::create_dir_all(root.join("outside_sibling")).unwrap();
        std::fs::write(root.join("index.ts"), "export const rootIdx = 1;\n").unwrap();
        std::fs::write(root.join("src").join("a.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(
            root.join("src").join("b.ts"),
            "import { a } from './a.js';\nexport const b = a + 1;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src").join("sub").join("index.ts"),
            "import { b } from '../b';\nexport const sub = b;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src").join("sub").join("leaf.ts"),
            "import { sub } from '.';\nimport { rootIdx } from '../..';\nimport { gone } from '../../../outside.ts';\nexport const leaf = [sub, rootIdx, gone];\n",
        )
        .unwrap();
        std::fs::write(root.join("src").join("app.py"), "def f(x):\n    return x\n").unwrap();

        let graph = ImportGraph::build(&root);
        let a_importers = graph.importers_of("src/a.ts");
        assert_eq!(
            a_importers,
            HashSet::from([
                "src/b.ts".to_string(),
                "src/sub/index.ts".to_string(),
                "src/sub/leaf.ts".to_string(),
            ])
        );
        assert_eq!(
            graph.importers_of("index.ts"),
            HashSet::from(["src/sub/leaf.ts".to_string()])
        );
        assert!(graph.importers_of("src/app.py").is_empty());

        let mut ctx = WorkerContext::new();
        assert!(ctx.importers_of(&root, "src/app.py").is_empty());
        assert!(ctx.cached.is_none());

        assert_eq!(ctx.importers_of(&root, "src/a.ts"), a_importers);
        assert!(ctx.cached.is_some());

        std::fs::remove_file(root.join("src").join("sub").join("leaf.ts")).unwrap();
        assert_eq!(ctx.importers_of(&root, "src/a.ts"), a_importers);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn import_graph_cache_skips_reading_unchanged_sources_and_reacts_to_live_tree() {
        let tmp = temp_dir("import_graph_disk_cache");
        let root = tmp.join("repo");
        let cache_file = tmp.join("imports.cache");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let a = root.join("src/a.ts");
        let b = root.join("src/b.ts");
        let a_src = "export const a = 1;\n";
        let b_src = "import { a } from './a';\nexport const b = a;\n";
        std::fs::write(&a, a_src).unwrap();
        std::fs::write(&b, b_src).unwrap();

        let uncached = ImportGraph::build(&root);
        let cold = ImportGraph::build_with_cache_path(&root, Some(&cache_file));
        assert_eq!(
            cold.importers_of("src/a.ts"),
            uncached.importers_of("src/a.ts")
        );
        assert!(cache_file.is_file());
        let cache_bytes = std::fs::read(&cache_file).unwrap();

        let b_mtime = std::fs::metadata(&b).unwrap().modified().unwrap();
        let invalid = vec![0xFFu8; b_src.len()];
        std::fs::write(&b, &invalid).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&b)
            .unwrap()
            .set_modified(b_mtime)
            .unwrap();

        let warm = ImportGraph::build_with_cache_path(&root, Some(&cache_file));
        assert_eq!(
            warm.importers_of("src/a.ts"),
            HashSet::from(["src/b.ts".to_string()])
        );
        assert_eq!(std::fs::read(&cache_file).unwrap(), cache_bytes);

        std::fs::write(&b, b_src).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&b)
            .unwrap()
            .set_modified(b_mtime)
            .unwrap();
        std::fs::remove_file(&a).unwrap();
        let after_delete = ImportGraph::build_with_cache_path(&root, Some(&cache_file));
        assert!(after_delete.importers_of("src/a.ts").is_empty());

        std::fs::write(&a, a_src).unwrap();
        std::fs::write(&b, "export const b = 2;\n").unwrap();
        let after_edit = ImportGraph::build_with_cache_path(&root, Some(&cache_file));
        assert!(after_edit.importers_of("src/a.ts").is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parallel_create_workers_creates_four_isolated_overlays_and_cleans_up() {
        let root = temp_dir("parallel_workers");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("package.json"), "{\"name\":\"demo\"}\n").unwrap();
        std::fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        let target = root.join("src").join("calc.ts");
        std::fs::write(&target, "export const v = 1;\n").unwrap();
        std::fs::write(
            root.join("src").join("calc.test.ts"),
            "import { v } from './calc';\nexport const t = v;\n",
        )
        .unwrap();
        std::fs::write(root.join("src").join("other.ts"), "export const o = 2;\n").unwrap();

        let base = new_run_dir(&root).unwrap();
        let original = std::fs::read(&target).unwrap();
        let workers = create_workers(&base, &root, "src/calc.ts", &original, 4).unwrap();
        assert_eq!(workers.len(), 4);
        for (idx, w) in workers.iter().enumerate() {
            assert!(w.ends_with(format!("worker-{idx}")));
            assert!(w.join("package.json").is_file());
            assert!(
                !std::fs::symlink_metadata(w.join("package.json"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(
                std::fs::symlink_metadata(w.join("pnpm-lock.yaml"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(
                !std::fs::symlink_metadata(w.join("src").join("calc.ts"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(
                !std::fs::symlink_metadata(w.join("src").join("calc.test.ts"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert!(
                std::fs::symlink_metadata(w.join("src").join("other.ts"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }

        delete_tree(&base).unwrap();
        assert!(!base.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_mutants_reuses_stable_run_active_and_isolates_sequential_sites() {
        type RecordedRuns = std::sync::Arc<Mutex<Vec<(PathBuf, Vec<u8>)>>>;
        struct CaptureRunner {
            seen_run_dirs: RecordedRuns,
            relative: String,
        }
        impl Runner for CaptureRunner {
            fn is_verbose(&self) -> bool {
                false
            }
            fn run(&self, _command: &Command, cwd: &Path, _timeout: Option<f64>) -> CommandResult {
                let bytes = std::fs::read(cwd.join(&self.relative)).unwrap();
                self.seen_run_dirs
                    .lock()
                    .unwrap()
                    .push((cwd.to_path_buf(), bytes));
                CommandResult {
                    code: 1,
                    timed_out: false,
                    seconds: 0.01,
                    output: String::new(),
                }
            }
        }

        let root = temp_dir("stable_run_active");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let src_path = root.join("src").join("ops.py");
        let original = b"def ops(a, b):\n    x = a + b\n    return x * 2\n";
        std::fs::write(&src_path, original).unwrap();

        let stale = root
            .join("target")
            .join("mutation-workers")
            .join("run-active");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("stale.txt"), "old").unwrap();

        let plus_pos = original.iter().position(|&b| b == b'+').unwrap();
        let mul_pos = original.iter().position(|&b| b == b'*').unwrap();
        let sites = vec![
            Site {
                file: "src/ops.py".into(),
                namespace: "ops".into(),
                form_id: "defn/ops".into(),
                name: "ops".into(),
                line: 2,
                start: plus_pos,
                end: plus_pos + 1,
                original: "+".into(),
                mutant: "-".into(),
                category: "arithmetic".into(),
                mutation_id: "m1".into(),
                anchor_line: 2,
            },
            Site {
                file: "src/ops.py".into(),
                namespace: "ops".into(),
                form_id: "defn/ops".into(),
                name: "ops".into(),
                line: 3,
                start: mul_pos,
                end: mul_pos + 1,
                original: "*".into(),
                mutant: "/".into(),
                category: "arithmetic".into(),
                mutation_id: "m2".into(),
                anchor_line: 3,
            },
        ];

        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let runner = CaptureRunner {
            seen_run_dirs: seen.clone(),
            relative: "src/ops.py".into(),
        };
        let cmd = Command::Argv(vec!["pytest".into()]);
        let cfg = MutantRunConfig {
            root: &root,
            original,
            command: &cmd,
            cwd: &root,
            timeout: 5.0,
            file_key: "src/ops.py",
        };
        let mut outcomes = HashMap::new();
        run_mutants(&src_path, &sites, Some(1), &runner, &cfg, &mut outcomes).unwrap();

        assert_eq!(outcomes.get("m1").map(String::as_str), Some("killed"));
        assert_eq!(outcomes.get("m2").map(String::as_str), Some("killed"));

        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        for (cwd, bytes) in recorded.iter() {
            assert_eq!(
                cwd.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str()),
                Some("run-active")
            );
            assert!(!cwd.join("stale.txt").exists());
            let text = std::str::from_utf8(bytes).unwrap();
            assert_ne!(bytes.as_slice(), original);
            assert!(!(text.contains("a - b") && text.contains("x / 2")));
        }

        assert!(!stale.exists());
        assert!(!root.join("target").exists());
        assert_eq!(std::fs::read(&src_path).unwrap(), original);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn worker_count_caps_default_and_preserves_explicit_limit() {
        let processors = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let default_limit = ub_runtime::default_mutator_workers(processors);
        assert_eq!(
            worker_count(1000, None),
            1.max(processors.min(default_limit))
        );
        assert_eq!(worker_count(1, None), 1);
        assert_eq!(worker_count(0, None), 1);
        assert_eq!(worker_count(1000, Some(processors)), processors);
        assert_eq!(worker_count(1000, Some(processors + 8)), processors);
        assert_eq!(worker_count(1000, Some(2)), 1.max(processors.min(2)));
        assert_eq!(worker_count(1000, Some(0)), 1);
    }

    #[test]
    fn worker_count_for_caps_16_cores_and_honors_env_override_in_subprocess() {
        const SUBPROC_ENV: &str = "MUTATOR_WORKERS_TEST_SUBPROC";
        const MODE_ENV: &str = "MUTATOR_WORKERS_TEST_MODE";

        if std::env::var_os(SUBPROC_ENV).is_some() {
            match std::env::var(MODE_ENV).as_deref() {
                Ok("default") => {
                    let expected = if cfg!(windows) { 2 } else { 4 };
                    assert_eq!(ub_runtime::default_mutator_workers(16), expected);
                    assert_eq!(worker_count_for(100, 16, None), expected);
                    assert_eq!(worker_count_for(2, 16, None), 2);
                    assert_eq!(worker_count_for(0, 16, None), 1);
                    assert_eq!(worker_count_for(100, 16, Some(12)), 12);
                    assert_eq!(worker_count_for(100, 16, Some(32)), 16);
                }
                Ok("override") => {
                    assert_eq!(worker_count_for(100, 16, None), 6);
                    assert_eq!(worker_count_for(100, 16, Some(2)), 2);
                    assert_eq!(worker_count_for(100, 16, Some(12)), 12);
                }
                other => panic!("unexpected mode: {other:?}"),
            }
            return;
        }

        let exe = std::env::current_exe().expect("current test exe");
        for (mode, workers_env) in [("default", None), ("override", Some("6"))] {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args([
                "--exact",
                "workers::tests::worker_count_for_caps_16_cores_and_honors_env_override_in_subprocess",
                "--nocapture",
            ])
            .env(SUBPROC_ENV, "1")
            .env(MODE_ENV, mode);
            match workers_env {
                Some(v) => {
                    cmd.env("UB_TOOLS_MUTATOR_WORKERS", v);
                }
                None => {
                    cmd.env_remove("UB_TOOLS_MUTATOR_WORKERS");
                }
            }
            let out = cmd.output().expect("spawn worker_count subprocess");
            assert!(
                out.status.success(),
                "subprocess mode {mode} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn create_workers_copies_vite_and_vitest_configs_privately_including_monorepo_cwd() {
        let root = temp_dir("vite_configs_private");
        let pkg = root.join("packages").join("web");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(
            root.join("vite.config.ts"),
            "export default { root: import.meta.dirname };\n",
        )
        .unwrap();
        std::fs::write(root.join("vitest.config.mts"), "export default {};\n").unwrap();
        std::fs::write(pkg.join("package.json"), "{\"name\":\"web\"}\n").unwrap();
        std::fs::write(pkg.join("vite.config.ts"), "export default { test: {} };\n").unwrap();
        std::fs::write(pkg.join("vitest.custom.mjs"), "export default {};\n").unwrap();
        let target = pkg.join("src").join("logic.ts");
        std::fs::write(&target, "export const x = 1;\n").unwrap();
        let original = std::fs::read(&target).unwrap();

        let base = new_run_dir(&root).unwrap();
        let workers = create_workers_with_extras(&WorkerOverlaySpec {
            base: &base,
            root_resolved: &resolve_path(&root),
            relative: "packages/web/src/logic.ts",
            original: &original,
            count: 2,
            importers: &HashSet::new(),
            cwd: &pkg,
            extra_config: Some("vitest.custom.mjs"),
        })
        .unwrap();
        for w in &workers {
            for rel in [
                PathBuf::from("vite.config.ts"),
                PathBuf::from("vitest.config.mts"),
                PathBuf::from("packages/web/package.json"),
                PathBuf::from("packages/web/vite.config.ts"),
                PathBuf::from("packages/web/vitest.custom.mjs"),
            ] {
                let path = w.join(&rel);
                assert!(path.is_file(), "missing {}", path.display());
                assert!(
                    !std::fs::symlink_metadata(&path)
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    "expected real private copy, got symlink at {}",
                    path.display()
                );
            }
        }
        delete_tree(&base).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn execute_file_plan_invokes_checkpoint_sink_for_each_site() {
        struct BaselinePassKillMutants {
            calls: AtomicUsize,
        }
        impl Runner for BaselinePassKillMutants {
            fn is_verbose(&self) -> bool {
                false
            }
            fn run(&self, _command: &Command, _cwd: &Path, _timeout: Option<f64>) -> CommandResult {
                let idx = self.calls.fetch_add(1, Ordering::AcqRel);
                CommandResult {
                    code: i32::from(idx > 0),
                    timed_out: false,
                    seconds: 0.01,
                    output: String::new(),
                }
            }
        }
        struct RecordingSink(Mutex<Vec<(String, String)>>);
        impl CheckpointSink for RecordingSink {
            fn record_outcome(&self, mutation_id: &str, status: &str) {
                self.0
                    .lock()
                    .unwrap()
                    .push((mutation_id.to_string(), status.to_string()));
            }
        }

        let root = temp_dir("checkpoint_sink");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let src_path = root.join("src").join("ops.py");
        let original = b"def ops(a, b):\n    return a + b\n";
        std::fs::write(&src_path, original).unwrap();
        let plus_pos = original.iter().position(|&b| b == b'+').unwrap();
        let sites = vec![Site {
            file: "src/ops.py".into(),
            namespace: "ops".into(),
            form_id: "defn/ops".into(),
            name: "ops".into(),
            line: 2,
            start: plus_pos,
            end: plus_pos + 1,
            original: "+".into(),
            mutant: "-".into(),
            category: "arithmetic".into(),
            mutation_id: "m1".into(),
            anchor_line: 2,
        }];
        let plan = TestPlan::subprocess(Command::Argv(vec!["pytest".into()]), root.clone());
        let importers = HashSet::new();
        let sink = RecordingSink(Mutex::new(Vec::new()));
        let req = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/ops.py",
            language: "python",
            original,
            selected: &sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Disabled,
            checkpoint: Some(&sink),
        };
        let runner = BaselinePassKillMutants {
            calls: AtomicUsize::new(0),
        };
        let mut baselines = BaselineCache::new();
        let mut ctx = WorkerContext::new();
        match execute_file_plan(&req, &runner, &mut baselines, &mut ctx) {
            PlanExecutionOutcome::Completed { outcomes, .. } => {
                assert_eq!(outcomes.get("m1").map(String::as_str), Some("killed"));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert_eq!(
            sink.0.lock().unwrap().as_slice(),
            &[("m1".to_string(), "killed".to_string())]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn execute_file_plan_runs_vitest_persistent_session_and_fallbacks() {
        struct FallbackRunner;
        impl Runner for FallbackRunner {
            fn is_verbose(&self) -> bool {
                false
            }
            fn allows_persistent_sessions(&self) -> bool {
                true
            }
            fn run(&self, _command: &Command, _cwd: &Path, _timeout: Option<f64>) -> CommandResult {
                CommandResult {
                    code: 1,
                    timed_out: false,
                    seconds: 0.01,
                    output: "fallback killed".into(),
                }
            }
        }

        let root = temp_dir("vitest_persistent_plan");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let src_path = root.join("src").join("calc.ts");
        let original = b"export function calc(a: number, b: number) { return a + b; }\n";
        std::fs::write(&src_path, original).unwrap();

        let state_file = root.join("init_seen.txt").to_string_lossy().replace('\\', "/");
        let boot_log = root.join("boot_log.txt").to_string_lossy().replace('\\', "/");
        let fake_vitest = format!(
            r#"import fs from 'node:fs';
import path from 'node:path';

export async function createVitest(_mode, _cli, overrides) {{
  const root = process.cwd();
  const statePath = {state_path:?};
  fs.appendFileSync({boot_log:?}, 'boot\n');
  const moduleObj = {{
    moduleId: 'calc.spec.ts',
    _failed: false,
    ok() {{ return !this._failed; }},
    errors() {{ return []; }},
    children: {{
      allTests() {{
        return [{{
          name: 'calc',
          fullName: 'calc adds numbers',
          result: () => ({{
            state: moduleObj._failed ? 'failed' : 'passed',
            errors: moduleObj._failed ? [{{ message: 'mismatch' }}] : [],
          }}),
        }}];
      }},
    }},
  }};
  return {{
    config: {{ root, related: undefined, changed: false, cacheDir: overrides?.cacheDir }},
    projects: [{{ vite: {{ moduleGraph: {{ getModulesByFile: () => [], invalidateModule() {{}}, fileToModulesMap: new Map() }} }} }}],
    watcher: {{ changedTests: new Set(), invalidates: new Set(), handleFileChanged() {{}} }},
    state: {{
      filesMap: new Map(),
      idMap: new Map(),
      errorsSet: new Set(),
      pathsSet: new Set(),
      getTestModules: () => [moduleObj],
    }},
    invalidateFile() {{}},
    async getRelevantTestSpecifications() {{
      if (!fs.existsSync(statePath)) {{
        fs.writeFileSync(statePath, '1');
        return [];
      }}
      return [{{ moduleId: 'calc.spec.ts' }}];
    }},
    async globTestSpecifications() {{
      return [{{ moduleId: 'calc.spec.ts' }}];
    }},
    async runTestSpecifications() {{
      const body = fs.readFileSync(path.join(root, 'src', 'calc.ts'), 'utf8');
      if (body.includes('a / b')) throw new Error('dirty crash');
      if (body.includes('a % b')) process.exit(2);
      moduleObj._failed = body.includes('a - b');
      return {{ testModules: [moduleObj], unhandledErrors: [] }};
    }},
    async close() {{}},
  }};
}}
"#,
            state_path = state_file,
            boot_log = boot_log,
        );
        write_fake_vitest_pkg(&root, "fake-vitest-app", &fake_vitest);

        let plus_pos = original.iter().position(|&b| b == b'+').unwrap();
        let make_site = |id: &str, mutant: &str| Site {
            file: "src/calc.ts".into(),
            namespace: "calc".into(),
            form_id: "fn/calc".into(),
            name: "calc".into(),
            line: 1,
            start: plus_pos,
            end: plus_pos + 1,
            original: "+".into(),
            mutant: mutant.into(),
            category: "arithmetic".into(),
            mutation_id: id.into(),
            anchor_line: 1,
        };
        let mut cfg = sample_vitest_config(vec!["src/calc.spec.ts".into()], FilterSource::ImportGraph);
        cfg.related_source = Some("src/calc.ts".into());
        cfg.launcher = VitestLauncher::VitePlus;
        let plan = TestPlan::VitestPersistent {
            config: Box::new(cfg),
            fallback: Command::Argv(vec!["vp".into(), "test".into(), "src/calc.spec.ts".into()]),
            unfiltered_fallback: Command::Argv(vec!["vp".into(), "test".into()]),
            cwd: root.clone(),
        };
        let importers = HashSet::new();

        let clean_sites = vec![make_site("m-pre-kill", "-"), make_site("m-pre-survive", "*")];
        let pre_req = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/calc.ts",
            language: "typescript",
            original,
            selected: &clean_sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Disabled,
            checkpoint: None,
        };
        let mut pre_baselines = BaselineCache::new();
        let mut pre_ctx = WorkerContext::new();
        match execute_file_plan(&pre_req, &FallbackRunner, &mut pre_baselines, &mut pre_ctx) {
            PlanExecutionOutcome::Completed { outcomes, .. } => {
                assert_eq!(outcomes.get("m-pre-kill").map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get("m-pre-survive").map(String::as_str), Some("survived"));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(root.join("boot_log.txt"))
                .unwrap()
                .lines()
                .count(),
            1,
            "slot 0 should reuse prebooted worker instead of spawning a duplicate session"
        );

        let sites = vec![
            make_site("m-kill", "-"),
            make_site("m-survive", "*"),
            make_site("m-dirty", "/"),
            make_site("m-crash", "%"),
        ];
        let req = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/calc.ts",
            language: "typescript",
            original,
            selected: &sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Disabled,
            checkpoint: None,
        };
        let mut baselines = BaselineCache::new();
        let mut ctx = WorkerContext::new();
        match execute_file_plan(&req, &FallbackRunner, &mut baselines, &mut ctx) {
            PlanExecutionOutcome::Completed { outcomes, .. } => {
                assert_eq!(outcomes.get("m-kill").map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get("m-survive").map(String::as_str), Some("survived"));
                assert_eq!(outcomes.get("m-dirty").map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get("m-crash").map(String::as_str), Some("killed"));
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        struct SubprocessSurvivesRunner;
        impl Runner for SubprocessSurvivesRunner {
            fn is_verbose(&self) -> bool {
                false
            }
            fn allows_persistent_sessions(&self) -> bool {
                true
            }
            fn run(&self, _: &Command, _: &Path, _: Option<f64>) -> CommandResult {
                CommandResult {
                    code: 0,
                    timed_out: false,
                    seconds: 0.01,
                    output: String::new(),
                }
            }
        }
        let two_crash_sites = vec![
            make_site("m-c1", "%"),
            make_site("m-c2", "%"),
            make_site("m-still-persistent", "-"),
        ];
        let crash_req = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/calc.ts",
            language: "typescript",
            original,
            selected: &two_crash_sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Disabled,
            checkpoint: None,
        };
        match execute_file_plan(
            &crash_req,
            &SubprocessSurvivesRunner,
            &mut BaselineCache::new(),
            &mut WorkerContext::new(),
        ) {
            PlanExecutionOutcome::Completed { outcomes, .. } => {
                assert_eq!(
                    outcomes.get("m-still-persistent").map(String::as_str),
                    Some("killed"),
                    "slot restarts must start at 0 so 2 crashes stay within MAX_CRASH_RESTARTS (2)"
                );
            }
            other => panic!("expected Completed after 2 crashes, got {other:?}"),
        }
        pre_ctx.disable_persistent(root.clone());
        let disabled_sites = vec![make_site("m-disabled-cwd", "-")];
        let disabled_req = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/calc.ts",
            language: "typescript",
            original,
            selected: &disabled_sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Disabled,
            checkpoint: None,
        };
        match execute_file_plan(
            &disabled_req,
            &SubprocessSurvivesRunner,
            &mut BaselineCache::new(),
            &mut pre_ctx,
        ) {
            PlanExecutionOutcome::Completed { outcomes, .. } => {
                assert_eq!(
                    outcomes.get("m-disabled-cwd").map(String::as_str),
                    Some("survived"),
                    "disabled persistent cwd should use subprocess fallback"
                );
            }
            other => panic!("expected subprocess fallback Completed, got {other:?}"),
        }

        let _ = std::fs::remove_file(root.join("init_seen.txt"));
        let cached_sites = vec![make_site("m-survive-2", "*")];
        let req2 = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/calc.ts",
            language: "typescript",
            original,
            selected: &cached_sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Disabled,
            checkpoint: None,
        };
        match execute_file_plan(&req2, &FallbackRunner, &mut baselines, &mut ctx) {
            PlanExecutionOutcome::Completed { outcomes, .. } => {
                assert_eq!(outcomes.get("m-survive-2").map(String::as_str), Some("survived"));
            }
            other => panic!("expected cached Completed, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn progress_tracker_read_configs_extra_config_and_baseline_cache_work() {
        let tmp = temp_dir("configs_progress_baseline");
        let root = tmp.join("root");
        let base = tmp.join("run");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("package-lock.json"), "{}").unwrap();
        std::fs::write(root.join("vitest.config.ts"), "export default {}").unwrap();
        std::fs::write(root.join("vitest.custom.mts"), "export default { custom: true }").unwrap();
        std::fs::write(root.join("pkg/package.json"), r#"{"name":"sub"}"#).unwrap();
        std::fs::write(root.join("pkg/vitest.nested.mjs"), "export default {}").unwrap();
        std::fs::write(root.join("src/app.ts"), "export const x = 1;").unwrap();
        std::fs::write(root.join("src/app.spec.ts"), "import { x } from './app';\n").unwrap();

        let cfg_names: Vec<String> = read_configs(&root, "vitest.config.ts")
            .unwrap()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(cfg_names, vec!["package.json".to_string()]);

        let extra_rel = resolve_extra_config_rel(&root, &root, "src/app.ts", "vitest.custom.mts");
        assert_eq!(extra_rel.as_ref().map(|(r, _)| r.as_str()), Some("vitest.custom.mts"));
        assert!(resolve_extra_config_rel(&root, &root, "vitest.custom.mts", "vitest.custom.mts").is_none());
        assert!(resolve_extra_config_rel(&root, &root, "src/app.ts", "missing.mjs").is_none());

        let nested = read_nested_configs(
            &resolve_path(&root),
            "src/app.ts",
            &root.join("pkg"),
            Some("vitest.nested.mjs"),
        )
        .unwrap();
        let nested_names: Vec<&str> = nested.iter().map(|(n, _)| n.as_str()).collect();
        assert!(nested_names.contains(&"pkg/package.json"));
        assert!(nested_names.contains(&"pkg/vitest.nested.mjs"));

        let importers = HashSet::new();
        let workers = create_workers_with_extras(&WorkerOverlaySpec {
            base: &base,
            root_resolved: &root,
            relative: "src/app.ts",
            original: b"export const x = 1;",
            count: 1,
            importers: &importers,
            cwd: &root,
            extra_config: Some("vitest.custom.mts"),
        })
        .unwrap();
        let custom_copy = workers[0].join("vitest.custom.mts");
        let custom_meta = std::fs::symlink_metadata(&custom_copy).unwrap();
        assert!(custom_meta.is_file() && !custom_meta.file_type().is_symlink());
        assert_eq!(
            std::fs::read_to_string(&custom_copy).unwrap(),
            "export default { custom: true }"
        );

        // write_overlay_file(..., false) preserves existing non-symlink file; true overwrites it.
        write_overlay_file(&workers[0], "src/app.ts", b"ignored", &root, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(workers[0].join("src/app.ts")).unwrap(),
            "export const x = 1;"
        );
        write_overlay_file(&workers[0], "src/app.ts", b"export const x = 2;", &root, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(workers[0].join("src/app.ts")).unwrap(),
            "export const x = 2;"
        );

        let mut ctx = WorkerContext::new();
        let minimal = ctx.overlay_importers_for_specs(
            &root,
            "src/app.ts",
            &root,
            &["src/app.spec.ts".into()],
        );
        assert_eq!(minimal, HashSet::from(["src/app.spec.ts".to_string()]));
        assert!(ctx.overlay_importers_for_specs(&root, "src/app.py", &root, &[]).is_empty());

        assert_eq!(tail_lines("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail_lines("only", 5), "only");

        let to_out = outcome_from_command(2.5, true, 1);
        assert_eq!(to_out.status, "timeout");
        assert_eq!(to_out.label, "TIMEOUT");
        assert_eq!(outcome_from_command(0.4, false, 1).status, "killed");
        assert_eq!(outcome_from_command(0.4, false, 0).status, "survived");

        assert_eq!(
            ProgressTracker::format_start("a.ts", 1, 1, Some(1.2), Some("p")),
            "[mutator] START a.ts (1 site, 1 worker, baseline 1.2s, p)"
        );
        assert_eq!(
            ProgressTracker::format_start("a.ts", 2, 2, Some(1.2), None),
            "[mutator] START a.ts (2 sites, 2 workers, baseline 1.2s)"
        );
        assert_eq!(
            ProgressTracker::format_start("a.ts", 2, 1, None, Some("p")),
            "[mutator] START a.ts (2 sites, 1 worker, p)"
        );
        assert_eq!(
            ProgressTracker::format_start("a.ts", 2, 2, None, None),
            "[mutator] START a.ts (2 sites, 2 workers)"
        );

        let tracker = ProgressTracker::new("a.ts", 3, 1, None, None, None);
        assert_eq!(tracker.completed.load(Ordering::Relaxed), 0);
        assert_eq!(tracker.killed.load(Ordering::Relaxed), 0);
        assert_eq!(tracker.survived.load(Ordering::Relaxed), 0);
        assert_eq!(tracker.timeout.load(Ordering::Relaxed), 0);

        let mk_site = |id: &str, line: usize| Site {
            file: "a.ts".into(),
            namespace: "a".into(),
            form_id: "f".into(),
            name: "f".into(),
            line,
            start: 0,
            end: 1,
            original: "1".into(),
            mutant: "0".into(),
            category: "literal".into(),
            mutation_id: id.into(),
            anchor_line: line,
        };
        assert!(
            tracker
                .record_line(
                    &mk_site("m1", 1),
                    SiteRunOutcome {
                        status: "killed".into(),
                        label: "KILLED",
                        seconds: 0.1
                    }
                )
                .starts_with("[mutator] [1/3] KILLED")
        );
        assert!(
            tracker
                .record_line(
                    &mk_site("m2", 2),
                    SiteRunOutcome {
                        status: "timeout".into(),
                        label: "TIMEOUT",
                        seconds: 0.2
                    }
                )
                .starts_with("[mutator] [2/3] TIMEOUT")
        );
        assert!(
            tracker
                .record_line(
                    &mk_site("m3", 3),
                    SiteRunOutcome {
                        status: "survived".into(),
                        label: "SURVIVED",
                        seconds: 0.3
                    }
                )
                .starts_with("[mutator] [3/3] SURVIVED")
        );
        assert_eq!(tracker.completed.load(Ordering::Relaxed), 3);
        assert_eq!(tracker.killed.load(Ordering::Relaxed), 1);
        assert_eq!(tracker.timeout.load(Ordering::Relaxed), 1);
        assert_eq!(tracker.survived.load(Ordering::Relaxed), 1);
        assert_eq!(
            tracker.finish_summary(0.5),
            "[mutator] DONE  a.ts (killed=1, survived=1, timeout=1, elapsed=0.5s)"
        );
        let mut recorded = HashMap::new();
        tracker.finish(&mut recorded);
        assert_eq!(recorded.get("m1").map(String::as_str), Some("killed"));
        assert_eq!(recorded.get("m2").map(String::as_str), Some("timeout"));
        assert_eq!(recorded.get("m3").map(String::as_str), Some("survived"));

        struct FailingBaselineRunner(AtomicUsize);
        impl Runner for FailingBaselineRunner {
            fn is_verbose(&self) -> bool {
                false
            }
            fn run(&self, _: &Command, _: &Path, _: Option<f64>) -> CommandResult {
                self.0.fetch_add(1, Ordering::AcqRel);
                CommandResult {
                    code: 1,
                    timed_out: false,
                    seconds: 0.25,
                    output: "fail line".into(),
                }
            }
        }
        let runner = FailingBaselineRunner(AtomicUsize::new(0));
        let cmd = Command::Argv(vec!["pytest".into()]);
        let key = (
            crate::runner::command_key(&cmd),
            root.to_string_lossy().into_owned(),
        );
        let mut baselines = BaselineCache::new();
        let (ok1, _, tail1) =
            resolve_subprocess_baseline(&mut baselines, key.clone(), &runner, &cmd, &root);
        let (ok2, _, tail2) =
            resolve_subprocess_baseline(&mut baselines, key, &runner, &cmd, &root);
        assert!(!ok1 && !ok2);
        assert_eq!(tail1, "fail line");
        assert_eq!(tail2, "fail line");
        assert_eq!(runner.0.load(Ordering::Acquire), 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn timeout_guard_refuses_false_pass_on_slow_baseline() {
        struct SlowBaselineRunner;
        impl Runner for SlowBaselineRunner {
            fn is_verbose(&self) -> bool {
                false
            }
            fn allows_persistent_sessions(&self) -> bool {
                false
            }
            fn run(&self, _command: &Command, _cwd: &Path, _timeout: Option<f64>) -> CommandResult {
                CommandResult {
                    code: 0,
                    timed_out: false,
                    seconds: 231.6,
                    output: String::new(),
                }
            }
        }

        let root = temp_dir("timeout_guard");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let src_path = root.join("src/slow.ts");
        let original = b"export const add = (a: number, b: number) => a + b;\n";
        std::fs::write(&src_path, original).unwrap();
        let plus = original.iter().position(|&b| b == b'+').unwrap();
        let sites = vec![Site {
            file: "src/slow.ts".into(),
            namespace: "slow".into(),
            form_id: "defn/add".into(),
            name: "add".into(),
            line: 1,
            start: plus,
            end: plus + 1,
            original: "+".into(),
            mutant: "-".into(),
            category: "arithmetic".into(),
            mutation_id: "m1".into(),
            anchor_line: 1,
        }];
        let plan =
            TestPlan::subprocess(Command::Argv(vec!["vp".into(), "test".into()]), root.clone());
        let importers = HashSet::new();
        let req = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/slow.ts",
            language: "typescript",
            original,
            selected: &sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy {
                factor: 10.0,
                max_seconds: Some(30.0),
            },
            max_workers: Some(1),
            schemata_mode: SchemataMode::Disabled,
            checkpoint: None,
        };
        let mut baselines = BaselineCache::new();
        let mut ctx = WorkerContext::new();
        match execute_file_plan(&req, &SlowBaselineRunner, &mut baselines, &mut ctx) {
            PlanExecutionOutcome::TimeoutCapTooLow { message } => {
                assert!(message.contains("false PASS"));
                assert!(message.contains("231.6"));
            }
            other => panic!("expected TimeoutCapTooLow, got {other:?}"),
        }

        let to = outcome_from_command(30.0, true, 124);
        assert_eq!(to.status, "timeout");
        assert_eq!(to.label, "TIMEOUT");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tiered_escalation_coverage_routing_adaptive_skip_and_cross_file_reuse_e2e() {
        let root = temp_dir("e2e_reuse");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file_a = root.join("src/a.ts");
        let file_b = root.join("src/b.ts");
        let orig_a = b"export function f(x: number) {\n  if (x > 0) return x + 1\n  return 0\n}\n";
        let orig_b = b"export function g(x: number) {\n  return x + 1\n}\n";
        std::fs::write(&file_a, orig_a).unwrap();
        std::fs::write(&file_b, orig_b).unwrap();

        let boot_log = root.join("boot_log.txt");
        let fake_vitest = format!(
            r#"
            import fs from 'node:fs';
            import path from 'node:path';
            const BOOT_LOG = {boot_log};
            export async function createVitest(mode, cli) {{
              fs.appendFileSync(BOOT_LOG, 'boot\n');
              await new Promise((r) => setTimeout(r, 120));
              const proj = {{
                config: {{ setupFiles: [] }},
                createSpecification(moduleId, opts) {{
                  return {{ moduleId, project: proj, testIds: opts?.testIds || [] }};
                }},
                vite: {{ moduleGraph: {{ getModulesByFile: () => null, invalidateModule: () => {{}} }} }},
              }};
              return {{
                config: {{ root: process.cwd(), related: cli.related, changed: false }},
                projects: [proj],
                sequencer: null,
                state: {{ filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() }},
                watcher: {{ changedTests: new Set(), invalidates: new Set(), handleFileChanged() {{}} }},
                invalidateFile() {{}},
                clearSpecificationsCache() {{}},
                async getRelevantTestSpecifications(filters) {{
                  return (filters || []).map((f) => ({{ moduleId: path.posix.join(process.cwd().replace(/\\/g, '/'), f), project: proj }}));
                }},
                async runTestSpecifications(specList) {{
                  const aText = fs.readFileSync(path.join(process.cwd(), 'src/a.ts'), 'utf8');
                  const bText = fs.readFileSync(path.join(process.cwd(), 'src/b.ts'), 'utf8');
                  const names = specList.map((s) => path.basename(s.moduleId));
                  if (names.includes('b.spec.ts') && (aText.includes('x >= 0') || aText.includes('x - 1'))) {{
                    throw new Error('stale file A mutation leaked into file B!');
                  }}
                  const isProbe = aText.includes('__MUTATOR_HIT__') || bText.includes('__MUTATOR_HIT__');
                  const failed = !isProbe && (
                    (names.includes('a.spec.ts') && aText.includes('x >= 0')) ||
                    (names.includes('other.spec.ts') && aText.includes('x - 1')) ||
                    (names.includes('b.spec.ts') && bText.includes('x - 1'))
                  );
                  return {{
                    testModules: specList.map((s) => ({{
                      moduleId: s.moduleId,
                      ok: () => !failed,
                      errors: () => [],
                      diagnostic: () => ({{ duration: 10, collectDuration: 2, setupDuration: 2 }}),
                      children: {{
                        allTests: () => [{{
                          id: path.basename(s.moduleId) + '_0',
                          fullName: path.basename(s.moduleId) + ' > t0',
                          options: {{ concurrent: false }},
                          diagnostic: () => ({{ duration: 5 }}),
                          meta: () => ({{ __mutHits: [0], __mutModuleHits: [] }}),
                          result: () => ({{ state: failed ? 'failed' : 'passed' }}),
                        }}],
                      }},
                    }})),
                    unhandledErrors: [],
                  }};
                }},
                async close() {{}},
              }};
            }}
            "#,
            boot_log = serde_json::to_string(&boot_log.to_string_lossy().replace('\\', "/")).unwrap(),
        );
        write_fake_vitest_pkg(&root, "e2e-reuse", &fake_vitest);

        struct PersistentAllowedRunner;
        impl Runner for PersistentAllowedRunner {
            fn is_verbose(&self) -> bool {
                false
            }
            fn allows_persistent_sessions(&self) -> bool {
                true
            }
            fn run(&self, _: &Command, _: &Path, _: Option<f64>) -> CommandResult {
                panic!("subprocess fallback must not be invoked")
            }
        }

        let gt = orig_a.iter().position(|&b| b == b'>').unwrap();
        let plus_a = orig_a.iter().position(|&b| b == b'+').unwrap();
        let sites_a = vec![
            Site {
                file: "src/a.ts".into(),
                namespace: "a".into(),
                form_id: "defn/f".into(),
                name: "f".into(),
                line: 2,
                start: gt,
                end: gt + 1,
                original: ">".into(),
                mutant: ">=".into(),
                category: "comparison".into(),
                mutation_id: "a1".into(),
                anchor_line: 2,
            },
            Site {
                file: "src/a.ts".into(),
                namespace: "a".into(),
                form_id: "defn/f".into(),
                name: "f".into(),
                line: 2,
                start: plus_a,
                end: plus_a + 1,
                original: "+".into(),
                mutant: "-".into(),
                category: "arithmetic".into(),
                mutation_id: "a2".into(),
                anchor_line: 2,
            },
        ];
        let plus_b = orig_b.iter().position(|&b| b == b'+').unwrap();
        let sites_b = vec![Site {
            file: "src/b.ts".into(),
            namespace: "b".into(),
            form_id: "defn/g".into(),
            name: "g".into(),
            line: 2,
            start: plus_b,
            end: plus_b + 1,
            original: "+".into(),
            mutant: "-".into(),
            category: "arithmetic".into(),
            mutation_id: "b1".into(),
            anchor_line: 2,
        }];

        let make_plan = |filters: Vec<String>| TestPlan::VitestPersistent {
            config: Box::new(sample_vitest_config(filters, FilterSource::ImportGraph)),
            fallback: Command::Argv(vec!["vitest".into()]),
            unfiltered_fallback: Command::Argv(vec!["vitest".into()]),
            cwd: root.clone(),
        };
        let plan_a = make_plan(vec!["a.spec.ts".into(), "other.spec.ts".into()]);
        let plan_b = make_plan(vec!["b.spec.ts".into()]);
        let importers = HashSet::new();
        let mut baselines = BaselineCache::new();
        {
            let mut ctx = WorkerContext::new();
            ctx.set_batch_files(&root, &[file_a.clone(), file_b.clone()]);
            let req_a = FileExecutionRequest {
                root: &root,
                source: &file_a,
                file_key: "src/a.ts",
                language: "typescript",
                original: orig_a,
                selected: &sites_a,
                plan: &plan_a,
                importers: &importers,
                tiered_specs: Some(TieredSpecs {
                    tier0_colocated: vec!["a.spec.ts".into()],
                    tier1_direct: vec!["other.spec.ts".into()],
                    tier2_depth2: vec![],
                    tier3_deep: vec![],
                }),
                full_graph: false,
                timeout_policy: TimeoutPolicy::default(),
                max_workers: Some(2),
                schemata_mode: SchemataMode::Disabled,
                checkpoint: None,
            };
            match execute_file_plan(&req_a, &PersistentAllowedRunner, &mut baselines, &mut ctx) {
                PlanExecutionOutcome::Completed { outcomes, .. } => {
                    assert_eq!(outcomes.get("a1").map(String::as_str), Some("killed"));
                    assert_eq!(outcomes.get("a2").map(String::as_str), Some("killed"));
                }
                other => panic!("file A failed: {other:?}"),
            }

            let req_b = FileExecutionRequest {
                root: &root,
                source: &file_b,
                file_key: "src/b.ts",
                language: "typescript",
                original: orig_b,
                selected: &sites_b,
                plan: &plan_b,
                importers: &importers,
                tiered_specs: Some(TieredSpecs {
                    tier0_colocated: vec!["b.spec.ts".into()],
                    tier1_direct: vec![],
                    tier2_depth2: vec![],
                    tier3_deep: vec![],
                }),
                full_graph: false,
                timeout_policy: TimeoutPolicy::default(),
                max_workers: Some(2),
                schemata_mode: SchemataMode::Disabled,
                checkpoint: None,
            };
            match execute_file_plan(&req_b, &PersistentAllowedRunner, &mut baselines, &mut ctx) {
                PlanExecutionOutcome::Completed { outcomes, .. } => {
                    assert_eq!(outcomes.get("b1").map(String::as_str), Some("killed"));
                }
                other => panic!("file B failed: {other:?}"),
            }
        }

        let boots = std::fs::read_to_string(&boot_log).unwrap();
        assert_eq!(
            boots.lines().count(),
            1,
            "expected 1 Vitest boot across 2 files + tier escalation:\n{boots}"
        );
        assert!(!root.join("target").join("mutation-workers").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_batch_baseline_probe_runs_baseline_once_across_explicit_multi_file_batch() {
        let root = temp_dir("shared_batch_probe");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file_a = root.join("src/a.ts");
        let file_b = root.join("src/b.ts");
        let orig_a = b"export function f(x: number) {\n  return x > 0\n}\n";
        let orig_b = b"export function g(x: number) {\n  return x + 1\n}\n";
        std::fs::write(&file_a, orig_a).unwrap();
        std::fs::write(&file_b, orig_b).unwrap();

        let baseline_log = root.join("baseline_log.txt");
        let fake_vitest = format!(
            r#"
            import fs from 'node:fs';
            import path from 'node:path';
            const BASELINE_LOG = {baseline_log};
            export async function createVitest(mode, cli) {{
              const proj = {{
                config: {{ setupFiles: [] }},
                createSpecification(moduleId, opts) {{
                  return {{ moduleId, project: proj, testIds: opts?.testIds || [] }};
                }},
                vite: {{ moduleGraph: {{ getModulesByFile: () => null, invalidateModule: () => {{}} }} }},
              }};
              return {{
                config: {{ root: process.cwd(), related: cli.related, changed: false }},
                projects: [proj],
                sequencer: null,
                state: {{ filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() }},
                watcher: {{ changedTests: new Set(), invalidates: new Set(), handleFileChanged() {{}} }},
                invalidateFile() {{}},
                clearSpecificationsCache() {{}},
                async getRelevantTestSpecifications(filters) {{
                  return (filters || []).map((f) => ({{ moduleId: path.posix.join(process.cwd().replace(/\\/g, '/'), f), project: proj }}));
                }},
                async runTestSpecifications(specList) {{
                  const aText = fs.readFileSync(path.join(process.cwd(), 'src/a.ts'), 'utf8');
                  const bText = fs.readFileSync(path.join(process.cwd(), 'src/b.ts'), 'utf8');
                  const isProbe = aText.includes('__MUTATOR_HIT__') || bText.includes('__MUTATOR_HIT__');
                  if (isProbe) {{
                    fs.appendFileSync(BASELINE_LOG, 'probe\n');
                  }}
                  const failed = !isProbe && (aText.includes('x >= 0') || bText.includes('x - 1'));
                  return {{
                    testModules: specList.map((s) => ({{
                      moduleId: s.moduleId,
                      ok: () => !failed,
                      errors: () => [],
                      diagnostic: () => ({{ duration: 10, collectDuration: 2, setupDuration: 2 }}),
                      children: {{
                        allTests: () => [{{
                          id: 't0',
                          fullName: 'all > t0',
                          options: {{ concurrent: false }},
                          diagnostic: () => ({{ duration: 5 }}),
                          meta: () => ({{ __mutHits: [0, 1], __mutModuleHits: [] }}),
                          result: () => ({{ state: failed ? 'failed' : 'passed' }}),
                        }}],
                      }},
                    }})),
                    unhandledErrors: [],
                  }};
                }},
                async close() {{}},
              }};
            }}
            "#,
            baseline_log = serde_json::to_string(&baseline_log.to_string_lossy().replace('\\', "/")).unwrap(),
        );
        write_fake_vitest_pkg(&root, "batch-probe", &fake_vitest);

        struct NoSubprocess;
        impl Runner for NoSubprocess {
            fn is_verbose(&self) -> bool {
                false
            }
            fn allows_persistent_sessions(&self) -> bool {
                true
            }
            fn run(&self, _: &Command, _: &Path, _: Option<f64>) -> CommandResult {
                panic!("subprocess must not run")
            }
        }

        let gt = orig_a.iter().position(|&b| b == b'>').unwrap();
        let plus = orig_b.iter().position(|&b| b == b'+').unwrap();
        let sites_a = vec![Site {
            file: "src/a.ts".into(),
            namespace: "a".into(),
            form_id: "defn/f".into(),
            name: "f".into(),
            line: 2,
            start: gt,
            end: gt + 1,
            original: ">".into(),
            mutant: ">=".into(),
            category: "comparison".into(),
            mutation_id: "a1".into(),
            anchor_line: 2,
        }];
        let sites_b = vec![Site {
            file: "src/b.ts".into(),
            namespace: "b".into(),
            form_id: "defn/g".into(),
            name: "g".into(),
            line: 2,
            start: plus,
            end: plus + 1,
            original: "+".into(),
            mutant: "-".into(),
            category: "arithmetic".into(),
            mutation_id: "b1".into(),
            anchor_line: 2,
        }];
        let plan = TestPlan::VitestPersistent {
            config: Box::new(sample_vitest_config(
                vec!["all.spec.ts".into()],
                FilterSource::Explicit,
            )),
            fallback: Command::Argv(vec!["vitest".into()]),
            unfiltered_fallback: Command::Argv(vec!["vitest".into()]),
            cwd: root.clone(),
        };
        let importers = HashSet::new();
        let mut baselines = BaselineCache::new();
        {
            let mut ctx = WorkerContext::new();
            ctx.set_batch_files(&root, &[file_a.clone(), file_b.clone()]);
            ctx.set_batch_probe_targets(vec![
                BatchProbeTarget {
                    rel: "src/a.ts".into(),
                    original: orig_a.to_vec(),
                    language: "typescript",
                    selected: sites_a.clone(),
                },
                BatchProbeTarget {
                    rel: "src/b.ts".into(),
                    original: orig_b.to_vec(),
                    language: "typescript",
                    selected: sites_b.clone(),
                },
            ]);
            for (src, key, orig, sites) in [
                (&file_a, "src/a.ts", orig_a.as_slice(), sites_a.as_slice()),
                (&file_b, "src/b.ts", orig_b.as_slice(), sites_b.as_slice()),
            ] {
                let req = FileExecutionRequest {
                    root: &root,
                    source: src,
                    file_key: key,
                    language: "typescript",
                    original: orig,
                    selected: sites,
                    plan: &plan,
                    importers: &importers,
                    tiered_specs: None,
                    full_graph: false,
                    timeout_policy: TimeoutPolicy::default(),
                    max_workers: Some(1),
                    schemata_mode: SchemataMode::Disabled,
                    checkpoint: None,
                };
                match execute_file_plan(&req, &NoSubprocess, &mut baselines, &mut ctx) {
                    PlanExecutionOutcome::Completed { outcomes, .. } => {
                        assert_eq!(outcomes.values().next().map(String::as_str), Some("killed"));
                    }
                    other => panic!("batch file {key} failed: {other:?}"),
                }
            }
        }
        let probes = std::fs::read_to_string(&baseline_log).unwrap();
        assert_eq!(
            probes.lines().count(),
            1,
            "shared batch baseline probe must run ONLY once across both files"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_python_and_rust_fall_back_when_disabled_or_unavailable() {
        struct PersistentStub;
        impl Runner for PersistentStub {
            fn is_verbose(&self) -> bool {
                false
            }
            fn allows_persistent_sessions(&self) -> bool {
                true
            }
            fn run(&self, _cmd: &Command, _cwd: &Path, _timeout: Option<f64>) -> crate::runner::CommandResult {
                crate::runner::CommandResult {
                    code: 0,
                    timed_out: false,
                    seconds: 0.01,
                    output: String::new(),
                }
            }
        }
        struct NonPersistentStub;
        impl Runner for NonPersistentStub {
            fn is_verbose(&self) -> bool {
                false
            }
            fn run(&self, _cmd: &Command, _cwd: &Path, _timeout: Option<f64>) -> crate::runner::CommandResult {
                crate::runner::CommandResult {
                    code: 0,
                    timed_out: false,
                    seconds: 0.01,
                    output: String::new(),
                }
            }
        }

        let root = std::env::temp_dir().join(format!("mutator_dispatch_fb_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let py_src = root.join("demo.py");
        let py_orig = b"def f(x):\n    return x + 1\n";
        std::fs::write(&py_src, py_orig).unwrap();
        let rs_src = root.join("lib.rs");
        let rs_orig = b"pub fn f(x: i32) -> i32 { x + 1 }\n";
        std::fs::write(&rs_src, rs_orig).unwrap();
        let py_site = Site {
            file: "demo.py".into(),
            namespace: "demo".into(),
            form_id: "defn/f".into(),
            name: "f".into(),
            line: 2,
            start: 23,
            end: 24,
            original: "+".into(),
            mutant: "-".into(),
            category: "arithmetic".into(),
            mutation_id: "py_m1".into(),
            anchor_line: 2,
        };
        let rs_site = Site {
            file: "lib.rs".into(),
            namespace: "lib".into(),
            form_id: "defn/f".into(),
            name: "f".into(),
            line: 1,
            start: 28,
            end: 29,
            original: "+".into(),
            mutant: "-".into(),
            category: "arithmetic".into(),
            mutation_id: "rs_m1".into(),
            anchor_line: 1,
        };
        let importers = HashSet::new();
        let mut baselines = BaselineCache::new();
        let mut ctx = WorkerContext::new();
        let shell_cmd = Command::Shell("true".into());

        for (plan, source, key, lang, orig, site, runner_is_persistent, mode) in [
            (
                TestPlan::PythonPersistent { command: shell_cmd.clone(), cwd: root.clone() },
                &py_src, "demo.py", "python", py_orig.as_slice(), std::slice::from_ref(&py_site), false, SchemataMode::Auto,
            ),
            (
                TestPlan::PythonPersistent { command: shell_cmd.clone(), cwd: root.clone() },
                &py_src, "demo.py", "python", py_orig.as_slice(), std::slice::from_ref(&py_site), true, SchemataMode::Disabled,
            ),
            (
                TestPlan::PythonPersistent { command: shell_cmd.clone(), cwd: root.clone() },
                &py_src, "demo.py", "python", py_orig.as_slice(), std::slice::from_ref(&py_site), true, SchemataMode::Auto,
            ),
            (
                TestPlan::RustSchemata { command: shell_cmd.clone(), cwd: root.clone() },
                &rs_src, "lib.rs", "rust", rs_orig.as_slice(), std::slice::from_ref(&rs_site), false, SchemataMode::Auto,
            ),
            (
                TestPlan::RustSchemata { command: shell_cmd, cwd: root.clone() },
                &rs_src, "lib.rs", "rust", rs_orig.as_slice(), std::slice::from_ref(&rs_site), true, SchemataMode::Disabled,
            ),
        ] {
            let req = FileExecutionRequest {
                root: &root,
                source,
                file_key: key,
                language: lang,
                original: orig,
                selected: site,
                plan: &plan,
                importers: &importers,
                tiered_specs: None,
                full_graph: false,
                timeout_policy: TimeoutPolicy::default(),
                max_workers: Some(1),
                schemata_mode: mode,
                checkpoint: None,
            };
            let out = if runner_is_persistent {
                execute_file_plan(&req, &PersistentStub, &mut baselines, &mut ctx)
            } else {
                execute_file_plan(&req, &NonPersistentStub, &mut baselines, &mut ctx)
            };
            assert!(
                matches!(out, PlanExecutionOutcome::Completed { ref outcomes, .. } if outcomes.values().next().map(String::as_str) == Some("survived")),
                "expected clean subprocess fallback for {key}/{mode:?}/{runner_is_persistent}, got {out:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
