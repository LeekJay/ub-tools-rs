//! Single-process persistent in-memory pytest Mutant Schemata runner.
//!
//! Spawns ONE persistent Python process running `pytest_driver.py` (keeping CPU
//! usage to 1 core), serves schematized source in memory through `sys.meta_path`
//! (zero disk overlays), short-circuits non-infected sites in 0ms, packs
//! non-overlapping sites into disjoint batches, runs a post-batch baseline canary
//! check, and falls back to isolated subprocess execution on canary failure or
//! unsupported environments.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as ProcessCommand, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::model::Site;
use crate::overlay::{
    FileExecutionRequest, PlanExecutionOutcome, ProgressTracker, SiteRunOutcome, delete_tree,
    execute_subprocess_plan,
};
use crate::path_util::{relative_posix, resolve_path};
use crate::python_schemata::{
    PythonSchemataPlan, PythonSchemataSiteMode, compile_python_schemata,
};
use crate::runner::{
    BaselineCache, Command, Runner, apply_process_group, display_command, reap_bounded,
    terminate_process_tree,
};

const PYTEST_DRIVER_SCRIPT: &str = include_str!("pytest_driver.py");
const DRIVER_FILENAME: &str = ".mutator-pytest-driver.py";
const IPC_SENTINEL: &str = "__MUTATOR_PY_IPC__ ";
const MAX_PACK_BATCH: usize = 16;
const MAX_WORKER_RESTARTS: usize = 2;
const BOOT_TIMEOUT_SECS: f64 = 30.0;
const CLOSE_GRACE: Duration = Duration::from_millis(800);
const POST_KILL_REAP: Duration = Duration::from_millis(500);
const TAIL_LINE_LIMIT: usize = 64;

/// Result of running a Python Mutant Schemata plan without killer metadata.
pub(crate) enum PythonSchemataExecution {
    Done(PlanExecutionOutcome),
    Unavailable { reason: String },
}

/// Result of running a Python Mutant Schemata plan plus killing test file paths per site.
pub(crate) struct PythonSchemataRunResult {
    pub execution: PythonSchemataExecution,
    #[cfg_attr(not(test), allow(dead_code))]
    pub killers: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PythonPoolKey {
    python_bin: String,
    runner_mode: String,
    cwd_resolved: PathBuf,
}

/// Reusable single-process persistent pytest worker pool (lives across files).
pub(crate) struct ReusablePythonPool {
    key: PythonPoolKey,
    scratch_dir: PathBuf,
    driver_path: PathBuf,
    worker: Option<PythonWorker>,
    loaded_files_sig: Vec<String>,
}

impl std::fmt::Debug for ReusablePythonPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReusablePythonPool")
            .field("scratch_dir", &self.scratch_dir)
            .field("has_worker", &self.worker.is_some())
            .finish()
    }
}

impl Drop for ReusablePythonPool {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.close();
        }
        let _ = delete_tree(&self.scratch_dir);
    }
}

impl ReusablePythonPool {
    fn create(key: PythonPoolKey) -> std::io::Result<Self> {
        let scratch_dir = std::env::temp_dir().join(format!(
            "mutator-py-schemata-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&scratch_dir)?;
        let driver_path = scratch_dir.join(DRIVER_FILENAME);
        if let Err(err) = std::fs::write(&driver_path, PYTEST_DRIVER_SCRIPT) {
            let _ = delete_tree(&scratch_dir);
            return Err(err);
        }
        Ok(Self {
            key,
            scratch_dir,
            driver_path,
            worker: None,
            loaded_files_sig: Vec::new(),
        })
    }

    fn discard_worker(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.close();
        }
        self.loaded_files_sig.clear();
    }
}

#[derive(Clone, Default)]
struct TailBuffer(Arc<Mutex<VecDeque<String>>>);

impl TailBuffer {
    fn push_line(&self, line: &str) {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= TAIL_LINE_LIMIT {
            guard.pop_front();
        }
        guard.push_back(line.to_string());
    }

    fn snapshot(&self) -> String {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

#[derive(Serialize)]
struct FilePayload<'a> {
    rel: &'a str,
    abs: &'a str,
    source: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InitReq<'a> {
    v: u8,
    id: u64,
    op: &'static str,
    cwd: &'a str,
    runner: &'a str,
    files: &'a [FilePayload<'a>],
    pytest_args: &'a [String],
}

#[derive(Serialize)]
struct SetFilesReq<'a> {
    v: u8,
    id: u64,
    op: &'static str,
    files: &'a [FilePayload<'a>],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BaselineReq<'a> {
    v: u8,
    id: u64,
    op: &'static str,
    pytest_args: &'a [String],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RunMutantReq<'a> {
    v: u8,
    id: u64,
    op: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_id: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_ids: Option<&'a [usize]>,
    item_nodeids: &'a [String],
    timeout_s: f64,
    disable_failfast: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CanaryReq<'a> {
    v: u8,
    id: u64,
    op: &'static str,
    item_nodeids: &'a [String],
    timeout_s: f64,
}

#[derive(Serialize)]
struct SimpleReq {
    v: u8,
    id: u64,
    op: &'static str,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BaselineItemDiag {
    nodeid: String,
    #[serde(default)]
    file_rel: String,
    #[serde(default)]
    duration_ms: f64,
    #[serde(default)]
    hits: Vec<usize>,
    #[serde(default)]
    infects: Vec<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriverReply {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    duration_ms: f64,
    #[serde(default)]
    baseline_failed: bool,
    #[serde(default)]
    failure_tail: String,
    #[serde(default)]
    items: Vec<BaselineItemDiag>,
    #[serde(default)]
    module_hits: Vec<usize>,
    #[serde(default)]
    module_infects: Vec<usize>,
    #[serde(default)]
    total_tests: usize,
    #[serde(default)]
    outcome: String,
    #[serde(default)]
    failing_file_rel: Option<String>,
    #[serde(default)]
    failing_nodeids: Vec<String>,
    #[serde(default)]
    failing_files_rel: Vec<String>,
    #[serde(default)]
    passed: bool,
}

struct PythonWorker {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    events_rx: mpsc::Receiver<DriverReply>,
    tail: TailBuffer,
    next_id: u64,
    alive: bool,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl PythonWorker {
    fn spawn(
        python_bin: &str,
        driver_path: &Path,
        cwd: &Path,
        verbose: bool,
    ) -> Result<Self, String> {
        let mut cmd = ProcessCommand::new(python_bin);
        cmd.arg("-u")
            .arg(driver_path)
            .current_dir(cwd)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONUNBUFFERED", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_process_group(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn python driver '{python_bin}': {e}"))?;
        let stdin = child.stdin.take().map(BufWriter::new);
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "missing python driver stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "missing python driver stderr".to_string())?;

        let tail = TailBuffer::default();
        let (events_tx, events_rx) = mpsc::channel();
        let stdout_thread = Some(spawn_ipc_reader(stdout, events_tx, tail.clone()));
        let stderr_thread = Some(spawn_stderr_drain(stderr, tail.clone(), verbose));

        Ok(Self {
            child,
            stdin,
            events_rx,
            tail,
            next_id: 1,
            alive: true,
            stdout_thread,
            stderr_thread,
        })
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send_and_recv<T: Serialize>(
        &mut self,
        id: u64,
        payload: &T,
        timeout_s: f64,
    ) -> Result<Option<DriverReply>, String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(format!("python worker stdin closed\n{}", self.tail.snapshot()));
        };
        let encoded = serde_json::to_string(payload).map_err(|e| e.to_string())?;
        if let Err(err) = writeln!(stdin, "{encoded}").and_then(|()| stdin.flush()) {
            self.kill_and_reap();
            return Err(format!(
                "python worker write failed: {err}\n{}",
                self.tail.snapshot()
            ));
        }
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.05));
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.kill_and_reap();
                return Ok(None);
            }
            match self.events_rx.recv_timeout(remaining) {
                Ok(reply) if reply.id == id as i64 || reply.id < 0 => return Ok(Some(reply)),
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.kill_and_reap();
                    return Ok(None);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.kill_and_reap();
                    return Err(format!(
                        "python worker exited unexpectedly\n{}",
                        self.tail.snapshot()
                    ));
                }
            }
        }
    }

    fn init(
        &mut self,
        cwd: &Path,
        runner_mode: &str,
        files: &[FilePayload<'_>],
        pytest_args: &[String],
    ) -> Result<DriverReply, String> {
        let id = self.alloc_id();
        let req = InitReq {
            v: 1,
            id,
            op: "init",
            cwd: &cwd.to_string_lossy(),
            runner: runner_mode,
            files,
            pytest_args,
        };
        self.send_and_recv(id, &req, BOOT_TIMEOUT_SECS)?
            .ok_or_else(|| "python worker init timed out".to_string())
    }

    fn set_files(&mut self, files: &[FilePayload<'_>]) -> Result<DriverReply, String> {
        let id = self.alloc_id();
        let req = SetFilesReq {
            v: 1,
            id,
            op: "set_files",
            files,
        };
        self.send_and_recv(id, &req, BOOT_TIMEOUT_SECS)?
            .ok_or_else(|| "python worker set_files timed out".to_string())
    }

    fn baseline(&mut self, pytest_args: &[String]) -> Result<DriverReply, String> {
        let id = self.alloc_id();
        let req = BaselineReq {
            v: 1,
            id,
            op: "baseline",
            pytest_args,
        };
        self.send_and_recv(id, &req, BOOT_TIMEOUT_SECS)?
            .ok_or_else(|| "python worker baseline timed out".to_string())
    }

    fn run_mutant(
        &mut self,
        active_id: Option<usize>,
        active_ids: Option<&[usize]>,
        item_nodeids: &[String],
        timeout_s: f64,
        disable_failfast: bool,
    ) -> Result<Option<DriverReply>, String> {
        let id = self.alloc_id();
        let req = RunMutantReq {
            v: 1,
            id,
            op: "run_mutant",
            active_id,
            active_ids,
            item_nodeids,
            timeout_s,
            disable_failfast,
        };
        self.send_and_recv(id, &req, timeout_s)
    }

    fn canary(&mut self, item_nodeids: &[String], timeout_s: f64) -> Result<DriverReply, String> {
        let id = self.alloc_id();
        let req = CanaryReq {
            v: 1,
            id,
            op: "canary",
            item_nodeids,
            timeout_s,
        };
        self.send_and_recv(id, &req, timeout_s)?
            .ok_or_else(|| "python canary timed out".to_string())
    }

    fn kill_and_reap(&mut self) {
        self.alive = false;
        let _ = self.stdin.take();
        terminate_process_tree(&mut self.child);
        reap_bounded(&mut self.child, POST_KILL_REAP);
        let _ = self.stdout_thread.take();
        let _ = self.stderr_thread.take();
    }

    fn shutdown_gracefully(&mut self) {
        if !self.alive {
            return;
        }
        self.alive = false;
        let id = self.alloc_id();
        let req = SimpleReq {
            v: 1,
            id,
            op: "close",
        };
        if let Some(stdin) = self.stdin.as_mut()
            && let Ok(encoded) = serde_json::to_string(&req)
        {
            let _ = writeln!(stdin, "{encoded}").and_then(|()| stdin.flush());
        }
        let _ = self.stdin.take();
        reap_bounded(&mut self.child, CLOSE_GRACE);
        if matches!(self.child.try_wait(), Ok(None)) {
            terminate_process_tree(&mut self.child);
            reap_bounded(&mut self.child, POST_KILL_REAP);
        }
        let _ = self.stdout_thread.take();
        let _ = self.stderr_thread.take();
    }

    fn close(mut self) {
        self.shutdown_gracefully();
    }
}

impl Drop for PythonWorker {
    fn drop(&mut self) {
        self.shutdown_gracefully();
    }
}

fn spawn_ipc_reader<R: Read + Send + 'static>(
    stdout: R,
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
                    if let Some(json_str) = trimmed.strip_prefix(IPC_SENTINEL) {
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

fn spawn_stderr_drain<R: Read + Send + 'static>(
    stderr: R,
    tail: TailBuffer,
    verbose: bool,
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
                            eprintln!("[python-worker] {trimmed}");
                        }
                        tail.push_line(trimmed);
                    }
                }
            }
        }
    })
}

struct PythonTestCommand {
    python_bin: String,
    runner_mode: &'static str,
    extra_args: Vec<String>,
}

fn extract_python_test_command(command: &Command) -> Option<PythonTestCommand> {
    let Command::Argv(args) = command else {
        return None;
    };
    if args.len() < 3 || args[1] != "-m" {
        return None;
    }
    let runner_mode = match args[2].as_str() {
        "pytest" => "auto",
        "unittest" => "unittest",
        _ => return None,
    };
    Some(PythonTestCommand {
        python_bin: args[0].clone(),
        runner_mode,
        extra_args: args[3..].to_vec(),
    })
}

struct SiteRouteEntry {
    site_idx: usize,
    site_id: usize,
    mutation_id: String,
    nodeids: Vec<String>,
    file_rels: HashMap<String, String>,
    reachable_nodeids: HashSet<String>,
    module_hit: bool,
}

struct ImmediateSkip {
    site_idx: usize,
    label: &'static str,
}

struct RoutingBuild {
    skips: Vec<ImmediateSkip>,
    routes: Vec<SiteRouteEntry>,
    fallbacks: Vec<usize>,
}

fn sorted_item_indices(items: &[BaselineItemDiag]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        items[a]
            .duration_ms
            .partial_cmp(&items[b].duration_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| items[a].nodeid.cmp(&items[b].nodeid))
    });
    order
}

fn build_site_routes(
    selected: &[Site],
    plan: &PythonSchemataPlan,
    baseline: &DriverReply,
) -> RoutingBuild {
    let item_order = sorted_item_indices(&baseline.items);
    let mod_hits: HashSet<usize> = baseline.module_hits.iter().copied().collect();
    let mod_infects: HashSet<usize> = baseline.module_infects.iter().copied().collect();
    let file_rels: HashMap<String, String> = baseline
        .items
        .iter()
        .map(|it| (it.nodeid.clone(), it.file_rel.clone()))
        .collect();

    let mut skips = Vec::new();
    let mut routes = Vec::new();
    let mut fallbacks = Vec::new();

    for (site_idx, site_plan) in plan.site_plans.iter().enumerate() {
        if site_plan.mode != PythonSchemataSiteMode::Schematized {
            fallbacks.push(site_idx);
            continue;
        }
        let sid = site_plan.site_index;
        let module_hit = mod_hits.contains(&sid);
        let module_infected = mod_infects.contains(&sid);
        let reachable_nodeids: HashSet<String> = baseline
            .items
            .iter()
            .filter(|it| it.hits.contains(&sid))
            .map(|it| it.nodeid.clone())
            .collect();

        let (skip_label, active_items) = if site_plan.infection_sound {
            let infected: Vec<String> = item_order
                .iter()
                .map(|&idx| &baseline.items[idx])
                .filter(|it| module_infected || it.infects.contains(&sid))
                .map(|it| it.nodeid.clone())
                .collect();
            ("SURVIVED (no-infection)", infected)
        } else {
            let hit: Vec<String> = item_order
                .iter()
                .map(|&idx| &baseline.items[idx])
                .filter(|it| module_hit || it.hits.contains(&sid))
                .map(|it| it.nodeid.clone())
                .collect();
            ("SURVIVED (unhit)", hit)
        };

        if active_items.is_empty() {
            skips.push(ImmediateSkip {
                site_idx,
                label: skip_label,
            });
            continue;
        }
        routes.push(SiteRouteEntry {
            site_idx,
            site_id: sid,
            mutation_id: selected[site_idx].mutation_id.clone(),
            nodeids: active_items,
            file_rels: file_rels.clone(),
            reachable_nodeids,
            module_hit,
        });
    }

    RoutingBuild {
        skips,
        routes,
        fallbacks,
    }
}

fn routes_conflict(a: &SiteRouteEntry, b: &SiteRouteEntry) -> bool {
    if a.module_hit || b.module_hit {
        return true;
    }
    let a_hits_b = a.nodeids.iter().any(|n| b.reachable_nodeids.contains(n));
    let b_hits_a = b.nodeids.iter().any(|n| a.reachable_nodeids.contains(n));
    a_hits_b || b_hits_a
}

fn pack_disjoint_routes(routes: &[SiteRouteEntry]) -> Vec<Vec<usize>> {
    let mut batches: Vec<Vec<usize>> = Vec::new();
    for (idx, route) in routes.iter().enumerate() {
        if route.module_hit {
            batches.push(vec![idx]);
            continue;
        }
        let placed = batches.iter_mut().find(|batch| {
            batch.len() < MAX_PACK_BATCH
                && batch
                    .iter()
                    .all(|&other_idx| !routes_conflict(route, &routes[other_idx]))
        });
        if let Some(batch) = placed {
            batch.push(idx);
        } else {
            batches.push(vec![idx]);
        }
    }
    batches
}

fn reorder_with_last_killer(
    nodeids: &[String],
    file_rels: &HashMap<String, String>,
    last_killer: Option<&str>,
) -> Vec<String> {
    let Some(killer) = last_killer else {
        return nodeids.to_vec();
    };
    let mut ordered = Vec::with_capacity(nodeids.len());
    for nid in nodeids {
        if file_rels.get(nid).map(String::as_str) == Some(killer) {
            ordered.push(nid.clone());
        }
    }
    for nid in nodeids {
        if file_rels.get(nid).map(String::as_str) != Some(killer) {
            ordered.push(nid.clone());
        }
    }
    ordered
}

fn ensure_pool(
    pool: &mut Option<ReusablePythonPool>,
    key: PythonPoolKey,
) -> std::io::Result<&mut ReusablePythonPool> {
    let needs_new = pool.as_ref().is_none_or(|existing| existing.key != key);
    if needs_new {
        *pool = Some(ReusablePythonPool::create(key)?);
    }
    Ok(pool.as_mut().expect("pool initialized"))
}

enum BootOutcome {
    Ready(Box<DriverReply>),
    Unsupported(String),
    BaselineFailed(String),
}

fn boot_and_baseline(
    pool: &mut ReusablePythonPool,
    file_spec: &FilePayload<'_>,
    file_sig: Vec<String>,
    pytest_args: &[String],
    verbose: bool,
) -> Result<BootOutcome, String> {
    let files = [FilePayload {
        rel: file_spec.rel,
        abs: file_spec.abs,
        source: file_spec.source,
    }];
    let reply = if let Some(worker) = pool.worker.as_mut() {
        worker.set_files(&files)?
    } else {
        let mut worker = PythonWorker::spawn(
            &pool.key.python_bin,
            &pool.driver_path,
            &pool.key.cwd_resolved,
            verbose,
        )?;
        let init_reply = worker.init(
            &pool.key.cwd_resolved,
            &pool.key.runner_mode,
            &files,
            pytest_args,
        )?;
        pool.worker = Some(worker);
        init_reply
    };
    if reply.kind == "unsupported" {
        pool.discard_worker();
        return Ok(BootOutcome::Unsupported(reply.reason));
    }
    if !reply.ok {
        pool.discard_worker();
        return Err(reply.reason);
    }
    pool.loaded_files_sig = file_sig;
    let baseline = pool
        .worker
        .as_mut()
        .expect("worker present")
        .baseline(pytest_args)?;
    if baseline.kind == "unsupported" {
        pool.discard_worker();
        return Ok(BootOutcome::Unsupported(baseline.reason));
    }
    if !baseline.ok {
        pool.discard_worker();
        return Err(baseline.reason);
    }
    if baseline.baseline_failed {
        return Ok(BootOutcome::BaselineFailed(baseline.failure_tail));
    }
    Ok(BootOutcome::Ready(Box::new(baseline)))
}

struct ExecCtx<'a> {
    selected: &'a [Site],
    timeout_s: f64,
    pytest_args: &'a [String],
    file_spec: &'a FilePayload<'a>,
    file_sig: &'a [String],
    verbose: bool,
    tracker: &'a ProgressTracker<'a>,
    killers: &'a mut HashMap<String, String>,
    executed_items: &'a mut BTreeSet<String>,
    in_process_killed: &'a mut HashSet<usize>,
    last_killer: &'a mut Option<String>,
    restarts: usize,
}

fn ensure_worker_ready(
    pool: &mut ReusablePythonPool,
    ctx: &mut ExecCtx<'_>,
) -> Result<(), String> {
    if pool.worker.is_some() {
        return Ok(());
    }
    if ctx.restarts >= MAX_WORKER_RESTARTS {
        return Err("max python worker restarts reached".to_string());
    }
    ctx.restarts += 1;
    match boot_and_baseline(
        pool,
        ctx.file_spec,
        ctx.file_sig.to_vec(),
        ctx.pytest_args,
        ctx.verbose,
    )? {
        BootOutcome::Ready(_) => Ok(()),
        BootOutcome::Unsupported(reason) => Err(reason),
        BootOutcome::BaselineFailed(tail) => Err(format!("baseline failed on restart: {tail}")),
    }
}

fn run_single_route(
    pool: &mut ReusablePythonPool,
    route: &SiteRouteEntry,
    ctx: &mut ExecCtx<'_>,
) -> Result<(), String> {
    ensure_worker_ready(pool, ctx)?;
    let ordered = reorder_with_last_killer(
        &route.nodeids,
        &route.file_rels,
        ctx.last_killer.as_deref(),
    );
    for nid in &ordered {
        ctx.executed_items.insert(nid.clone());
    }
    let worker = pool.worker.as_mut().expect("worker present");
    let reply = worker.run_mutant(Some(route.site_id), None, &ordered, ctx.timeout_s, false);
    match reply {
        Ok(Some(rep)) if rep.ok && rep.outcome == "killed" => {
            let frel = rep
                .failing_file_rel
                .or_else(|| rep.failing_files_rel.first().cloned());
            if let Some(ref rel) = frel
                && !rel.is_empty()
            {
                *ctx.last_killer = Some(rel.clone());
                ctx.killers.insert(route.mutation_id.clone(), rel.clone());
            }
            ctx.in_process_killed.insert(route.site_idx);
            ctx.tracker.record(
                &ctx.selected[route.site_idx],
                SiteRunOutcome {
                    status: "killed".to_string(),
                    label: "KILLED",
                    seconds: rep.duration_ms / 1000.0,
                },
            );
            Ok(())
        }
        Ok(Some(rep)) if rep.ok && rep.outcome == "survived" => {
            ctx.tracker.record(
                &ctx.selected[route.site_idx],
                SiteRunOutcome {
                    status: "survived".to_string(),
                    label: "SURVIVED",
                    seconds: rep.duration_ms / 1000.0,
                },
            );
            Ok(())
        }
        Ok(Some(rep)) if rep.ok && rep.outcome == "timeout" => {
            ctx.tracker.record(
                &ctx.selected[route.site_idx],
                SiteRunOutcome {
                    status: "timeout".to_string(),
                    label: "TIMEOUT",
                    seconds: rep.duration_ms / 1000.0,
                },
            );
            Ok(())
        }
        Ok(None) => {
            pool.discard_worker();
            ctx.tracker.record(
                &ctx.selected[route.site_idx],
                SiteRunOutcome {
                    status: "timeout".to_string(),
                    label: "TIMEOUT",
                    seconds: ctx.timeout_s,
                },
            );
            Ok(())
        }
        Ok(Some(rep)) => {
            pool.discard_worker();
            Err(rep.reason)
        }
        Err(err) => {
            pool.discard_worker();
            Err(err)
        }
    }
}

fn batch_union_nodeids(batch: &[usize], routes: &[SiteRouteEntry]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut union = Vec::new();
    for &r_idx in batch {
        for nid in &routes[r_idx].nodeids {
            if seen.insert(nid.clone()) {
                union.push(nid.clone());
            }
        }
    }
    union
}

fn record_packed_outcome(
    batch: &[usize],
    routes: &[SiteRouteEntry],
    rep: &DriverReply,
    ctx: &mut ExecCtx<'_>,
) {
    let failing: HashSet<&str> = rep.failing_nodeids.iter().map(String::as_str).collect();
    let per_site_secs = (rep.duration_ms / 1000.0) / batch.len().max(1) as f64;
    for &r_idx in batch {
        let route = &routes[r_idx];
        let killer_node = route
            .nodeids
            .iter()
            .find(|nid| failing.contains(nid.as_str()));
        if let Some(nid) = killer_node {
            if let Some(frel) = route.file_rels.get(nid)
                && !frel.is_empty()
            {
                *ctx.last_killer = Some(frel.clone());
                ctx.killers.insert(route.mutation_id.clone(), frel.clone());
            }
            ctx.in_process_killed.insert(route.site_idx);
            ctx.tracker.record(
                &ctx.selected[route.site_idx],
                SiteRunOutcome {
                    status: "killed".to_string(),
                    label: "KILLED",
                    seconds: per_site_secs,
                },
            );
        } else {
            ctx.tracker.record(
                &ctx.selected[route.site_idx],
                SiteRunOutcome {
                    status: "survived".to_string(),
                    label: "SURVIVED",
                    seconds: per_site_secs,
                },
            );
        }
    }
}

fn run_packed_batch(
    pool: &mut ReusablePythonPool,
    batch: &[usize],
    routes: &[SiteRouteEntry],
    ctx: &mut ExecCtx<'_>,
) -> Result<(), String> {
    if batch.len() == 1 {
        return run_single_route(pool, &routes[batch[0]], ctx);
    }
    ensure_worker_ready(pool, ctx)?;
    let active_ids: Vec<usize> = batch.iter().map(|&i| routes[i].site_id).collect();
    let union_nodeids = batch_union_nodeids(batch, routes);
    for nid in &union_nodeids {
        ctx.executed_items.insert(nid.clone());
    }
    let worker = pool.worker.as_mut().expect("worker present");
    let reply = worker.run_mutant(None, Some(&active_ids), &union_nodeids, ctx.timeout_s, true);
    match reply {
        Ok(Some(rep)) if rep.ok && matches!(rep.outcome.as_str(), "killed" | "survived") => {
            record_packed_outcome(batch, routes, &rep, ctx);
            Ok(())
        }
        _ => {
            pool.discard_worker();
            for &r_idx in batch {
                run_single_route(pool, &routes[r_idx], ctx)?;
            }
            Ok(())
        }
    }
}

fn run_subprocess_subset<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    command: &Command,
    cwd: &Path,
    indices: &[usize],
) -> Result<HashMap<String, String>, PlanExecutionOutcome> {
    if indices.is_empty() {
        return Ok(HashMap::new());
    }
    let subset: Vec<Site> = indices.iter().map(|&i| req.selected[i].clone()).collect();
    let sub_req = FileExecutionRequest {
        root: req.root,
        source: req.source,
        file_key: req.file_key,
        language: req.language,
        original: req.original,
        selected: &subset,
        plan: req.plan,
        importers: req.importers,
        tiered_specs: req.tiered_specs.clone(),
        full_graph: req.full_graph,
        timeout_policy: req.timeout_policy,
        max_workers: Some(1),
        schemata_mode: req.schemata_mode,
        checkpoint: req.checkpoint,
    };
    match execute_subprocess_plan(&sub_req, runner, baselines, command, cwd, None) {
        PlanExecutionOutcome::Completed { outcomes, .. } => Ok(outcomes),
        other => Err(other),
    }
}

struct CanaryMergeCtx<'a> {
    req: &'a FileExecutionRequest<'a>,
    command: &'a Command,
    cwd: &'a Path,
    timeout_s: f64,
    executed_items: &'a BTreeSet<String>,
    in_process_killed: &'a HashSet<usize>,
    fallback_indices: &'a [usize],
}

fn verify_canary_and_merge_fallbacks<R: Runner + Sync>(
    pool: &mut ReusablePythonPool,
    ctx: &CanaryMergeCtx<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    outcomes: &mut HashMap<String, String>,
    killers: &mut HashMap<String, String>,
) -> Option<PlanExecutionOutcome> {
    if !ctx.executed_items.is_empty() && !ctx.in_process_killed.is_empty() {
        let items: Vec<String> = ctx.executed_items.iter().cloned().collect();
        let canary_ok = pool
            .worker
            .as_mut()
            .and_then(|w| w.canary(&items, ctx.timeout_s).ok())
            .is_some_and(|rep| rep.ok && rep.passed);
        if !canary_ok {
            eprintln!(
                "[mutator] WARN  {} canary failed; re-verifying {} killed site(s) in isolated subprocess",
                ctx.req.file_key,
                ctx.in_process_killed.len()
            );
            pool.discard_worker();
            let mut killed_vec: Vec<usize> = ctx.in_process_killed.iter().copied().collect();
            killed_vec.sort_unstable();
            match run_subprocess_subset(ctx.req, runner, baselines, ctx.command, ctx.cwd, &killed_vec)
            {
                Ok(verified) => {
                    for (mid, status) in verified {
                        if status != "killed" {
                            killers.remove(&mid);
                        }
                        outcomes.insert(mid, status);
                    }
                }
                Err(err_outcome) => return Some(err_outcome),
            }
        }
    }

    if !ctx.fallback_indices.is_empty() {
        match run_subprocess_subset(
            ctx.req,
            runner,
            baselines,
            ctx.command,
            ctx.cwd,
            ctx.fallback_indices,
        ) {
            Ok(fb_outcomes) => outcomes.extend(fb_outcomes),
            Err(err_outcome) => return Some(err_outcome),
        }
    }
    None
}

/// Execute a Python Mutant Schemata plan and return both execution outcome and killer file paths.
pub(crate) fn execute_python_schemata_plan_with_killers<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    pool_slot: &mut Option<ReusablePythonPool>,
    command: &Command,
    cwd: &Path,
) -> PythonSchemataRunResult {
    let empty_killers = HashMap::new();
    let Some(py_cmd) = extract_python_test_command(command) else {
        return PythonSchemataRunResult {
            execution: PythonSchemataExecution::Unavailable {
                reason: "not a python -m pytest/unittest command".to_string(),
            },
            killers: empty_killers,
        };
    };
    let PythonTestCommand {
        python_bin,
        runner_mode,
        extra_args: pytest_args,
    } = py_cmd;
    let Ok(source_str) = std::str::from_utf8(req.original) else {
        return PythonSchemataRunResult {
            execution: PythonSchemataExecution::Unavailable {
                reason: "source is not valid UTF-8".to_string(),
            },
            killers: empty_killers,
        };
    };
    let plan = match compile_python_schemata(source_str, req.selected) {
        Ok(p) => p,
        Err(reason) => {
            return PythonSchemataRunResult {
                execution: PythonSchemataExecution::Unavailable { reason },
                killers: empty_killers,
            };
        }
    };
    if plan.schematized_count == 0 {
        return PythonSchemataRunResult {
            execution: PythonSchemataExecution::Unavailable {
                reason: "no schematizable Python sites".to_string(),
            },
            killers: empty_killers,
        };
    }

    let root_resolved = resolve_path(req.root);
    let cwd_resolved = resolve_path(cwd);
    let source_resolved = resolve_path(req.source);
    let rel = relative_posix(&source_resolved, &root_resolved)
        .unwrap_or_else(|| req.file_key.to_string());
    let abs = source_resolved.to_string_lossy().into_owned();
    let file_spec = FilePayload {
        rel: &rel,
        abs: &abs,
        source: &plan.transformed_source,
    };
    let file_sig = vec![format!("{abs}:{}", plan.transformed_source.len())];

    let pool = match ensure_pool(
        pool_slot,
        PythonPoolKey {
            python_bin,
            runner_mode: runner_mode.to_string(),
            cwd_resolved,
        },
    ) {
        Ok(p) => p,
        Err(err) => {
            return PythonSchemataRunResult {
                execution: PythonSchemataExecution::Unavailable {
                    reason: format!("failed to initialize python pool: {err}"),
                },
                killers: empty_killers,
            };
        }
    };

    let baseline = match boot_and_baseline(
        pool,
        &file_spec,
        file_sig.clone(),
        &pytest_args,
        runner.is_verbose(),
    ) {
        Ok(BootOutcome::Ready(rep)) => rep,
        Ok(BootOutcome::Unsupported(reason)) => {
            return PythonSchemataRunResult {
                execution: PythonSchemataExecution::Unavailable { reason },
                killers: empty_killers,
            };
        }
        Ok(BootOutcome::BaselineFailed(output_tail)) => {
            return PythonSchemataRunResult {
                execution: PythonSchemataExecution::Done(PlanExecutionOutcome::BaselineFailed {
                    command_display: display_command(command),
                    output_tail,
                }),
                killers: empty_killers,
            };
        }
        Err(reason) => {
            return PythonSchemataRunResult {
                execution: PythonSchemataExecution::Unavailable { reason },
                killers: empty_killers,
            };
        }
    };

    if baseline.total_tests == 0 {
        return PythonSchemataRunResult {
            execution: PythonSchemataExecution::Unavailable {
                reason: "pytest collected 0 tests".to_string(),
            },
            killers: empty_killers,
        };
    }

    let baseline_seconds = baseline.duration_ms / 1000.0;
    let timeout_s = match req.timeout_policy.validate_against_baseline(baseline_seconds) {
        Ok(t) => t,
        Err(message) => {
            return PythonSchemataRunResult {
                execution: PythonSchemataExecution::Done(PlanExecutionOutcome::TimeoutCapTooLow {
                    message,
                }),
                killers: empty_killers,
            };
        }
    };

    let routing = build_site_routes(req.selected, &plan, &baseline);
    let batches = pack_disjoint_routes(&routing.routes);
    let tracker = ProgressTracker::new(
        req.file_key,
        req.selected.len(),
        1,
        Some(baseline_seconds),
        Some("python-schemata"),
        req.checkpoint,
    );

    for skip in &routing.skips {
        tracker.record(
            &req.selected[skip.site_idx],
            SiteRunOutcome {
                status: "survived".to_string(),
                label: skip.label,
                seconds: 0.0,
            },
        );
    }

    let mut killers = HashMap::new();
    let mut executed_items = BTreeSet::new();
    let mut in_process_killed = HashSet::new();
    let mut last_killer = None;
    let mut ctx = ExecCtx {
        selected: req.selected,
        timeout_s,
        pytest_args: &pytest_args,
        file_spec: &file_spec,
        file_sig: &file_sig,
        verbose: runner.is_verbose(),
        tracker: &tracker,
        killers: &mut killers,
        executed_items: &mut executed_items,
        in_process_killed: &mut in_process_killed,
        last_killer: &mut last_killer,
        restarts: 0,
    };

    for batch in &batches {
        if let Err(reason) = run_packed_batch(pool, batch, &routing.routes, &mut ctx) {
            return PythonSchemataRunResult {
                execution: PythonSchemataExecution::Unavailable { reason },
                killers: HashMap::new(),
            };
        }
    }

    let mut outcomes = HashMap::new();
    tracker.finish(&mut outcomes);

    let canary_ctx = CanaryMergeCtx {
        req,
        command,
        cwd,
        timeout_s,
        executed_items: &executed_items,
        in_process_killed: &in_process_killed,
        fallback_indices: &routing.fallbacks,
    };
    if let Some(err_outcome) = verify_canary_and_merge_fallbacks(
        pool,
        &canary_ctx,
        runner,
        baselines,
        &mut outcomes,
        &mut killers,
    ) {
        return PythonSchemataRunResult {
            execution: PythonSchemataExecution::Done(err_outcome),
            killers: HashMap::new(),
        };
    }

    PythonSchemataRunResult {
        execution: PythonSchemataExecution::Done(PlanExecutionOutcome::Completed {
            outcomes,
            killers: killers.clone(),
        }),
        killers,
    }
}

/// Execute a Python Mutant Schemata plan (wrapper returning only `PythonSchemataExecution`).
#[allow(dead_code)]
pub(crate) fn execute_python_schemata_plan<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    pool_slot: &mut Option<ReusablePythonPool>,
    command: &Command,
    cwd: &Path,
) -> PythonSchemataExecution {
    execute_python_schemata_plan_with_killers(req, runner, baselines, pool_slot, command, cwd)
        .execution
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{CommandResult, SchemataMode, TestPlan, TimeoutPolicy};
    use crate::sites::discover_raw;

    struct StubRunner {
        calls: Mutex<Vec<Command>>,
        return_code: i32,
    }

    impl StubRunner {
        fn new(return_code: i32) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                return_code,
            }
        }
    }

    impl Runner for StubRunner {
        fn is_verbose(&self) -> bool {
            false
        }

        fn run(&self, command: &Command, _cwd: &Path, _timeout: Option<f64>) -> CommandResult {
            self.calls.lock().unwrap().push(command.clone());
            CommandResult {
                code: self.return_code,
                timed_out: false,
                seconds: 0.01,
                output: String::new(),
            }
        }
    }

    fn sites_for(source: &str) -> Vec<Site> {
        discover_raw(source, "python", "src/calc.py")
            .unwrap()
            .into_iter()
            .enumerate()
            .map(|(i, raw)| Site {
                file: "src/calc.py".to_string(),
                namespace: "calc".to_string(),
                form_id: "defn/calc".to_string(),
                name: "calc".to_string(),
                line: raw.line,
                start: raw.start,
                end: raw.end,
                original: raw.original,
                mutant: raw.mutant,
                category: raw.category,
                mutation_id: format!("py-{i}"),
                anchor_line: raw.anchor_line,
            })
            .collect()
    }

    fn write_fake_pytest_pkg(dir: &Path) {
        std::fs::create_dir_all(dir.join("pytest")).unwrap();
        std::fs::write(dir.join("pytest").join("__init__.py"), "").unwrap();
        std::fs::create_dir_all(dir.join("_pytest")).unwrap();
        std::fs::write(dir.join("_pytest").join("__init__.py"), "").unwrap();
        std::fs::write(
            dir.join("_pytest").join("config.py"),
            r#"
class _HC:
    def __init__(self, pm, name): self.pm = pm; self.name = name
    def __call__(self, **kw):
        for p in self.pm.plugins:
            fn = getattr(p, self.name, None)
            if fn: fn(**kw)
class _Hooks:
    def __init__(self, pm): self.pm = pm
    def __getattr__(self, name): return _HC(self.pm, name)
class _PM:
    def __init__(self, plugins): self.plugins = list(plugins)
    def is_registered(self, p): return p in self.plugins
    def register(self, p, name=None):
        if p not in self.plugins: self.plugins.append(p)
class _Cfg:
    def __init__(self, args, plugins):
        self.args = args; self.pluginmanager = _PM(plugins); self.hook = _Hooks(self.pluginmanager)
    def _do_configure(self): pass
    def _ensure_unconfigure(self): pass
def _prepareconfig(args, plugins): return _Cfg(args, plugins)
"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("_pytest").join("main.py"),
            r#"
import importlib.util, os, pathlib, time
class _Rep:
    def __init__(self, nodeid, when, failed, duration, text=""):
        self.nodeid = nodeid; self.when = when; self.failed = failed
        self.duration = duration; self.longreprtext = text
class _Item:
    def __init__(self, session, nodeid, path, fn):
        self.session = session; self.nodeid = nodeid; self.path = path; self.fn = fn; self.ihook = self
    def pytest_runtest_protocol(self, item=None, nextitem=None):
        h = self.session.config.hook
        h.pytest_runtest_setup(item=self); h.pytest_runtest_call(item=self)
        t0 = time.perf_counter(); failed = False; text = ""
        try: self.fn()
        except Exception as exc: failed = True; text = repr(exc)
        h.pytest_runtest_logreport(report=_Rep(self.nodeid, "call", failed, time.perf_counter() - t0, text))
        h.pytest_runtest_teardown(item=self, nextitem=nextitem)
        h.pytest_runtest_logreport(report=_Rep(self.nodeid, "teardown", False, 0.0))
class _DH:
    def pytest_sessionstart(self, session): pass
    def pytest_collection(self, session):
        for tf in sorted(pathlib.Path(os.getcwd()).glob("tests/test_*.py")):
            spec = importlib.util.spec_from_file_location(tf.stem, str(tf))
            mod = importlib.util.module_from_spec(spec); spec.loader.exec_module(mod)
            for name in sorted(dir(mod)):
                if name.startswith("test_") and callable(getattr(mod, name)):
                    rel = tf.relative_to(os.getcwd()).as_posix()
                    session.items.append(_Item(session, f"{rel}::{name}", tf, getattr(mod, name)))
class Session:
    def __init__(self, config):
        self.config = config; self.items = []
        config.pluginmanager.plugins.insert(0, _DH())
    @classmethod
    def from_config(cls, config): return cls(config)
"#,
        )
        .unwrap();
    }

    #[test]
    fn command_parsing_and_disjoint_packing_behave_cleanly() {
        let parsed_pytest = extract_python_test_command(&Command::Argv(vec![
            "python".into(),
            "-m".into(),
            "pytest".into(),
            "-k".into(),
            "foo".into(),
        ]))
        .expect("pytest");
        assert_eq!(parsed_pytest.python_bin, "python");
        assert_eq!(parsed_pytest.runner_mode, "auto");
        assert_eq!(parsed_pytest.extra_args, vec!["-k".to_string(), "foo".to_string()]);

        let parsed_unittest = extract_python_test_command(&Command::Argv(vec![
            "python".into(),
            "-m".into(),
            "unittest".into(),
            "discover".into(),
        ]))
        .expect("unittest");
        assert_eq!(parsed_unittest.runner_mode, "unittest");
        assert_eq!(parsed_unittest.extra_args, vec!["discover".to_string()]);

        assert!(extract_python_test_command(&Command::Shell("pytest".into())).is_none());

        let mk_route = |idx: usize, nid: &str, reach: &[&str], mod_hit: bool| SiteRouteEntry {
            site_idx: idx,
            site_id: idx + 1,
            mutation_id: format!("m-{idx}"),
            nodeids: vec![nid.into()],
            file_rels: HashMap::from([(nid.into(), format!("t{idx}.py"))]),
            reachable_nodeids: reach.iter().map(|s| (*s).to_string()).collect(),
            module_hit: mod_hit,
        };
        let routes = vec![
            mk_route(0, "t::a", &["t::a"], false),
            mk_route(1, "t::b", &["t::b"], false),
            mk_route(2, "t::c", &["t::a", "t::c"], false),
            mk_route(3, "t::d", &["t::d"], true),
        ];
        let batches = pack_disjoint_routes(&routes);
        assert_eq!(batches, vec![vec![0, 1], vec![2], vec![3]]);

        let reordered = reorder_with_last_killer(
            &["a::1".into(), "b::1".into(), "c::1".into()],
            &HashMap::from([
                ("a::1".into(), "tests/test_a.py".into()),
                ("b::1".into(), "tests/test_b.py".into()),
                ("c::1".into(), "tests/test_c.py".into()),
            ]),
            Some("tests/test_b.py"),
        );
        assert_eq!(reordered[0], "b::1");
    }

    #[test]
    fn runner_executes_0ms_skip_pack_kill_timeout_and_canary_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "mutator_py_runner_test_{}",
            uuid::Uuid::new_v4()
        ));
        let src = dir.join("src").join("calc.py");
        let tests_dir = dir.join("tests");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&tests_dir).unwrap();
        std::fs::write(tests_dir.join("__init__.py"), "").unwrap();
        write_fake_pytest_pkg(&dir);

        let original = concat!(
            "def is_big(x):\n",
            "    return x > 10\n",
            "def add(a, b):\n",
            "    return a + b\n",
            "def sub(a, b):\n",
            "    return a - b\n",
        );
        std::fs::write(&src, original).unwrap();
        std::fs::write(
            tests_dir.join("test_a.py"),
            concat!(
                "from calc import is_big, add\n",
                "def test_big_non_infected():\n",
                "    assert is_big(20) is True\n",
                "def test_add():\n",
                "    assert add(2, 3) == 5\n",
            ),
        )
        .unwrap();
        std::fs::write(
            tests_dir.join("test_b.py"),
            concat!(
                "from calc import sub\n",
                "def test_sub():\n",
                "    assert sub(5, 2) == 3\n",
            ),
        )
        .unwrap();

        let sites = sites_for(original);
        let py_bin = if cfg!(windows) { "python" } else { "python3" };
        let cmd = Command::Argv(vec![py_bin.into(), "-m".into(), "pytest".into()]);
        let plan = TestPlan::subprocess(cmd.clone(), dir.clone());
        let importers = HashSet::new();
        let req = FileExecutionRequest {
            root: &dir,
            source: &src,
            file_key: "src/calc.py",
            language: "python",
            original: original.as_bytes(),
            selected: &sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        };
        let stub = StubRunner::new(0);
        let mut baselines = BaselineCache::new();
        let mut pool = None;
        let result = execute_python_schemata_plan_with_killers(
            &req,
            &stub,
            &mut baselines,
            &mut pool,
            &cmd,
            &dir,
        );
        match result.execution {
            PythonSchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                let gt_id = &sites.iter().find(|s| s.original == ">").unwrap().mutation_id;
                let add_id = &sites.iter().find(|s| s.original == "+").unwrap().mutation_id;
                let sub_id = &sites.iter().find(|s| s.original == "-").unwrap().mutation_id;
                assert_eq!(outcomes.get(gt_id).map(String::as_str), Some("survived"));
                assert_eq!(outcomes.get(add_id).map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get(sub_id).map(String::as_str), Some("killed"));
                assert_eq!(
                    result.killers.get(add_id).map(String::as_str),
                    Some("tests/test_a.py")
                );
                assert_eq!(
                    result.killers.get(sub_id).map(String::as_str),
                    Some("tests/test_b.py")
                );
            }
            PythonSchemataExecution::Done(other) => panic!("unexpected outcome: {other:?}"),
            PythonSchemataExecution::Unavailable { reason } => {
                panic!("unexpected unavailable: {reason}")
            }
        }
        assert_eq!(std::fs::read_to_string(&src).unwrap(), original);
        assert!(stub.calls.lock().unwrap().is_empty());

        // Canary failure triggers isolated subprocess fallback (stub returns 0 -> survived, killer dropped)
        std::fs::write(
            tests_dir.join("test_b.py"),
            concat!(
                "from calc import sub\n",
                "CALLS = 0\n",
                "def test_sub():\n",
                "    global CALLS\n",
                "    CALLS += 1\n",
                "    assert sub(5, 2) == 3\n",
                "    assert CALLS <= 2\n",
            ),
        )
        .unwrap();
        let mut pool2 = None;
        let canary_res = execute_python_schemata_plan_with_killers(
            &req,
            &stub,
            &mut baselines,
            &mut pool2,
            &cmd,
            &dir,
        );
        match canary_res.execution {
            PythonSchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                let add_id = &sites.iter().find(|s| s.original == "+").unwrap().mutation_id;
                assert_eq!(outcomes.get(add_id).map(String::as_str), Some("survived"));
                assert!(!canary_res.killers.contains_key(add_id));
                assert!(!stub.calls.lock().unwrap().is_empty());
            }
            other => match other {
                PythonSchemataExecution::Done(d) => panic!("unexpected done: {d:?}"),
                PythonSchemataExecution::Unavailable { reason } => panic!("unavailable: {reason}"),
            },
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_enforces_timeout_1_5x_baseline_guard() {
        let dir = std::env::temp_dir().join(format!(
            "mutator_py_timeout_guard_{}",
            uuid::Uuid::new_v4()
        ));
        let src = dir.join("src").join("slow.py");
        let tests_dir = dir.join("tests");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&tests_dir).unwrap();
        write_fake_pytest_pkg(&dir);
        let original = "def add(a, b):\n    return a + b\n";
        std::fs::write(&src, original).unwrap();
        std::fs::write(
            tests_dir.join("test_slow.py"),
            "import time\nfrom slow import add\ndef test_slow():\n    time.sleep(0.15)\n    assert add(1, 2) == 3\n",
        )
        .unwrap();
        let sites = sites_for(original);
        let py_bin = if cfg!(windows) { "python" } else { "python3" };
        let cmd = Command::Argv(vec![py_bin.into(), "-m".into(), "pytest".into()]);
        let plan = TestPlan::subprocess(cmd.clone(), dir.clone());
        let importers = HashSet::new();
        let req = FileExecutionRequest {
            root: &dir,
            source: &src,
            file_key: "src/slow.py",
            language: "python",
            original: original.as_bytes(),
            selected: &sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy {
                factor: 10.0,
                max_seconds: Some(0.1),
            },
            max_workers: Some(1),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        };
        let stub = StubRunner::new(0);
        let mut baselines = BaselineCache::new();
        let mut pool = None;
        let res = execute_python_schemata_plan_with_killers(
            &req,
            &stub,
            &mut baselines,
            &mut pool,
            &cmd,
            &dir,
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(
            res.execution,
            PythonSchemataExecution::Done(PlanExecutionOutcome::TimeoutCapTooLow { .. })
        ));
    }

    #[test]
    fn runner_executes_real_stdlib_unittest_end_to_end() {
        let dir = std::env::temp_dir().join(format!(
            "mutator_py_real_unittest_{}",
            uuid::Uuid::new_v4()
        ));
        let src = dir.join("src").join("calc.py");
        let tests_dir = dir.join("tests");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&tests_dir).unwrap();
        std::fs::write(tests_dir.join("__init__.py"), "").unwrap();
        let original = concat!(
            "def is_big(x):\n",
            "    return x > 10\n",
            "def add(a, b):\n",
            "    return a + b\n",
            "def sub(a, b):\n",
            "    return a - b\n",
        );
        std::fs::write(&src, original).unwrap();
        std::fs::write(
            tests_dir.join("test_a.py"),
            concat!(
                "import unittest\n",
                "from calc import is_big, add\n",
                "class TestA(unittest.TestCase):\n",
                "    def test_big(self):\n",
                "        self.assertTrue(is_big(20))\n",
                "    def test_add(self):\n",
                "        self.assertEqual(add(2, 3), 5)\n",
            ),
        )
        .unwrap();
        std::fs::write(
            tests_dir.join("test_b.py"),
            concat!(
                "import unittest\n",
                "from calc import sub\n",
                "class TestB(unittest.TestCase):\n",
                "    def test_sub(self):\n",
                "        self.assertEqual(sub(5, 2), 3)\n",
            ),
        )
        .unwrap();

        let sites = sites_for(original);
        let py_bin = if cfg!(windows) { "python" } else { "python3" };
        let cmd = Command::Argv(vec![
            py_bin.into(),
            "-m".into(),
            "unittest".into(),
            "discover".into(),
        ]);
        let plan = TestPlan::subprocess(cmd.clone(), dir.clone());
        let importers = HashSet::new();
        let req = FileExecutionRequest {
            root: &dir,
            source: &src,
            file_key: "src/calc.py",
            language: "python",
            original: original.as_bytes(),
            selected: &sites,
            plan: &plan,
            importers: &importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        };
        let stub = StubRunner::new(0);
        let mut baselines = BaselineCache::new();
        let mut pool = None;
        let res = execute_python_schemata_plan_with_killers(
            &req,
            &stub,
            &mut baselines,
            &mut pool,
            &cmd,
            &dir,
        );
        assert_eq!(std::fs::read_to_string(&src).unwrap(), original);
        assert!(stub.calls.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        match res.execution {
            PythonSchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, .. }) => {
                let gt_id = &sites.iter().find(|s| s.original == ">").unwrap().mutation_id;
                let add_id = &sites.iter().find(|s| s.original == "+").unwrap().mutation_id;
                let sub_id = &sites.iter().find(|s| s.original == "-").unwrap().mutation_id;
                assert_eq!(outcomes.get(gt_id).map(String::as_str), Some("survived"));
                assert_eq!(outcomes.get(add_id).map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get(sub_id).map(String::as_str), Some("killed"));
                assert_eq!(
                    res.killers.get(add_id).map(String::as_str),
                    Some("tests/test_a.py")
                );
                assert_eq!(
                    res.killers.get(sub_id).map(String::as_str),
                    Some("tests/test_b.py")
                );
            }
            PythonSchemataExecution::Done(other) => panic!("unexpected outcome: {other:?}"),
            PythonSchemataExecution::Unavailable { reason } => panic!("unavailable: {reason}"),
        }
    }
}
