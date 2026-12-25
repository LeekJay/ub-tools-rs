//! Single-process persistent in-memory pytest/unittest Mutant Schemata runner.
//!
//! Spawns ONE persistent Python process running `pytest_driver.py` (keeping CPU
//! usage to 1 core), serves schematized source in memory through `sys.meta_path`
//! (zero disk overlays), short-circuits non-infected sites in 0ms, packs
//! non-overlapping sites into disjoint batches, runs a post-batch baseline canary
//! check, and falls back to isolated subprocess execution on canary failure or
//! unsupported environments.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as ProcessCommand, Stdio};
use std::sync::mpsc;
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
};
use crate::vitest::{
    TailBuffer, WorkerIo, alloc_ipc_id, kill_worker_state, spawn_tagged_stderr_drain,
};

const PYTEST_DRIVER_SCRIPT: &str = include_str!("pytest_driver.py");
const DRIVER_FILENAME: &str = ".mutator-pytest-driver.py";
const IPC_SENTINEL: &str = "__MUTATOR_PY_IPC__ ";
const MAX_PACK_BATCH: usize = 16;
const MAX_WORKER_RESTARTS: usize = 2;
const BOOT_TIMEOUT_SECS: f64 = 30.0;
const CLOSE_GRACE: Duration = Duration::from_millis(800);
const POST_KILL_REAP: Duration = Duration::from_millis(500);
const TAIL_BYTES: usize = 4096;

/// Result of running a Python Mutant Schemata plan.
pub(crate) enum PythonSchemataExecution {
    Done(PlanExecutionOutcome),
    Unavailable { reason: String },
}

/// Wrapper returned by `execute_python_schemata_plan_with_killers` (killers live inside
/// `PlanExecutionOutcome::Completed`).
pub(crate) struct PythonSchemataRunResult {
    pub execution: PythonSchemataExecution,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PythonPoolKey {
    python_bin: String,
    runner_mode: String,
    cwd_resolved: PathBuf,
}

/// Reusable single-process persistent pytest/unittest worker pool (lives across files).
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

#[derive(Debug, Clone, Default, Deserialize)]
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
        let stderr_thread = Some(spawn_tagged_stderr_drain(
            stderr,
            tail.clone(),
            verbose,
            "python-worker",
        ));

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

    fn write_request<T: Serialize>(&mut self, payload: &T) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(format!(
                "python worker stdin closed\n{}",
                self.tail.snapshot_tail(TAIL_BYTES)
            ));
        };
        let encoded = serde_json::to_string(payload).map_err(|e| e.to_string())?;
        if let Err(err) = writeln!(stdin, "{encoded}").and_then(|()| stdin.flush()) {
            self.kill_and_reap();
            return Err(format!(
                "python worker write failed: {err}\n{}",
                self.tail.snapshot_tail(TAIL_BYTES)
            ));
        }
        Ok(())
    }

    fn wait_for_reply(
        &mut self,
        id: u64,
        deadline: Instant,
    ) -> Result<Option<DriverReply>, String> {
        let res = recv_matching_reply(&self.events_rx, id, deadline, &self.tail);
        if matches!(res, Ok(None) | Err(_)) {
            self.kill_and_reap();
        }
        res
    }

    fn send_and_recv<T: Serialize>(
        &mut self,
        id: u64,
        payload: &T,
        timeout_s: f64,
    ) -> Result<Option<DriverReply>, String> {
        self.write_request(payload)?;
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.05));
        self.wait_for_reply(id, deadline)
    }

    fn call_required<T: Serialize>(
        &mut self,
        id: u64,
        payload: &T,
        timeout_s: f64,
        op_label: &str,
    ) -> Result<DriverReply, String> {
        self.send_and_recv(id, payload, timeout_s)?
            .ok_or_else(|| format!("python {op_label} timed out"))
    }

    fn init(
        &mut self,
        cwd: &Path,
        runner_mode: &str,
        files: &[FilePayload<'_>],
        pytest_args: &[String],
    ) -> Result<DriverReply, String> {
        let id = alloc_ipc_id(&mut self.next_id);
        let req = InitReq {
            v: 1,
            id,
            op: "init",
            cwd: &cwd.to_string_lossy(),
            runner: runner_mode,
            files,
            pytest_args,
        };
        self.call_required(id, &req, BOOT_TIMEOUT_SECS, "worker init")
    }

    fn set_files(&mut self, files: &[FilePayload<'_>]) -> Result<DriverReply, String> {
        let id = alloc_ipc_id(&mut self.next_id);
        let req = SetFilesReq {
            v: 1,
            id,
            op: "set_files",
            files,
        };
        self.call_required(id, &req, BOOT_TIMEOUT_SECS, "worker set_files")
    }

    fn baseline(&mut self, pytest_args: &[String]) -> Result<DriverReply, String> {
        let id = alloc_ipc_id(&mut self.next_id);
        let req = BaselineReq {
            v: 1,
            id,
            op: "baseline",
            pytest_args,
        };
        self.call_required(id, &req, BOOT_TIMEOUT_SECS, "worker baseline")
    }

    fn run_mutant(
        &mut self,
        active_id: Option<usize>,
        active_ids: Option<&[usize]>,
        item_nodeids: &[String],
        timeout_s: f64,
        disable_failfast: bool,
    ) -> Result<Option<DriverReply>, String> {
        let id = alloc_ipc_id(&mut self.next_id);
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
        let id = alloc_ipc_id(&mut self.next_id);
        let req = CanaryReq {
            v: 1,
            id,
            op: "canary",
            item_nodeids,
            timeout_s,
        };
        self.call_required(id, &req, timeout_s, "canary")
    }

    fn kill_and_reap(&mut self) {
        kill_worker_state(
            &mut self.alive,
            &mut self.child,
            WorkerIo {
                stdin: &mut self.stdin,
                stdout_thread: &mut self.stdout_thread,
                stderr_thread: &mut self.stderr_thread,
            },
            POST_KILL_REAP,
        );
    }

    fn shutdown_gracefully(&mut self) {
        if !self.alive {
            return;
        }
        self.alive = false;
        let id = alloc_ipc_id(&mut self.next_id);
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
            self.kill_and_reap();
            return;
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

fn recv_event_step(
    result: Result<DriverReply, mpsc::RecvTimeoutError>,
    id: u64,
    tail: &TailBuffer,
) -> Result<Option<Option<DriverReply>>, String> {
    match result {
        Ok(reply) if reply.id == id as i64 || reply.id < 0 => Ok(Some(Some(reply))),
        Ok(_) => Ok(None),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(Some(None)),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(format!(
            "python worker exited unexpectedly\n{}",
            tail.snapshot_tail(TAIL_BYTES)
        )),
    }
}

fn recv_matching_reply(
    events_rx: &mpsc::Receiver<DriverReply>,
    id: u64,
    deadline: Instant,
    tail: &TailBuffer,
) -> Result<Option<DriverReply>, String> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        if let Some(done) = recv_event_step(events_rx.recv_timeout(remaining), id, tail)? {
            return Ok(done);
        }
    }
}

fn handle_ipc_line(trimmed: &str, events_tx: &mpsc::Sender<DriverReply>, tail: &TailBuffer) {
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

fn spawn_ipc_reader<R: Read + Send + 'static>(
    stdout: R,
    events_tx: mpsc::Sender<DriverReply>,
    tail: TailBuffer,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while matches!(reader.read_line(&mut line), Ok(n) if n > 0) {
            handle_ipc_line(line.trim_end_matches(['\r', '\n']), &events_tx, &tail);
            line.clear();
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

struct ActiveItemQuery<'a> {
    items: &'a [BaselineItemDiag],
    item_order: &'a [usize],
    sid: usize,
    infection_sound: bool,
    module_hit: bool,
    module_infected: bool,
}

fn select_active_items(q: &ActiveItemQuery<'_>) -> (&'static str, Vec<String>) {
    if q.infection_sound {
        let infected = q
            .item_order
            .iter()
            .map(|&idx| &q.items[idx])
            .filter(|it| q.module_infected || it.infects.contains(&q.sid))
            .map(|it| it.nodeid.clone())
            .collect();
        ("SURVIVED (no-infection)", infected)
    } else {
        let hit = q
            .item_order
            .iter()
            .map(|&idx| &q.items[idx])
            .filter(|it| q.module_hit || it.hits.contains(&q.sid))
            .map(|it| it.nodeid.clone())
            .collect();
        ("SURVIVED (unhit)", hit)
    }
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

    let mut build = RoutingBuild {
        skips: Vec::new(),
        routes: Vec::new(),
        fallbacks: Vec::new(),
    };
    for (site_idx, site_plan) in plan.site_plans.iter().enumerate() {
        if site_plan.mode != PythonSchemataSiteMode::Schematized {
            build.fallbacks.push(site_idx);
            continue;
        }
        let sid = site_plan.site_index;
        let module_hit = mod_hits.contains(&sid);
        let (skip_label, active_items) = select_active_items(&ActiveItemQuery {
            items: &baseline.items,
            item_order: &item_order,
            sid,
            infection_sound: site_plan.infection_sound,
            module_hit,
            module_infected: mod_infects.contains(&sid),
        });
        if active_items.is_empty() {
            build.skips.push(ImmediateSkip {
                site_idx,
                label: skip_label,
            });
            continue;
        }
        let reachable_nodeids = baseline
            .items
            .iter()
            .filter(|it| it.hits.contains(&sid))
            .map(|it| it.nodeid.clone())
            .collect();
        build.routes.push(SiteRouteEntry {
            site_idx,
            site_id: sid,
            mutation_id: selected[site_idx].mutation_id.clone(),
            nodeids: active_items,
            file_rels: file_rels.clone(),
            reachable_nodeids,
            module_hit,
        });
    }
    build
}

fn routes_conflict(a: &SiteRouteEntry, b: &SiteRouteEntry) -> bool {
    if a.module_hit || b.module_hit {
        return true;
    }
    a.nodeids.iter().any(|n| b.reachable_nodeids.contains(n))
        || b.nodeids.iter().any(|n| a.reachable_nodeids.contains(n))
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
    let mut ordered: Vec<String> = nodeids
        .iter()
        .filter(|nid| file_rels.get(*nid).map(String::as_str) == Some(killer))
        .cloned()
        .collect();
    ordered.extend(
        nodeids
            .iter()
            .filter(|nid| file_rels.get(*nid).map(String::as_str) != Some(killer))
            .cloned(),
    );
    ordered
}

fn ensure_pool(
    pool: &mut Option<ReusablePythonPool>,
    key: PythonPoolKey,
) -> std::io::Result<&mut ReusablePythonPool> {
    if pool.as_ref().is_none_or(|existing| existing.key != key) {
        *pool = Some(ReusablePythonPool::create(key)?);
    }
    Ok(pool.as_mut().expect("pool initialized"))
}

enum BootOutcome {
    Ready(Box<DriverReply>),
    Unsupported(String),
    BaselineFailed(String),
}

fn open_or_retarget_worker(
    pool: &mut ReusablePythonPool,
    files: &[FilePayload<'_>],
    pytest_args: &[String],
    verbose: bool,
) -> Result<DriverReply, String> {
    if let Some(worker) = pool.worker.as_mut() {
        return worker.set_files(files);
    }
    let mut worker = PythonWorker::spawn(
        &pool.key.python_bin,
        &pool.driver_path,
        &pool.key.cwd_resolved,
        verbose,
    )?;
    let init_reply = worker.init(
        &pool.key.cwd_resolved,
        &pool.key.runner_mode,
        files,
        pytest_args,
    )?;
    pool.worker = Some(worker);
    Ok(init_reply)
}

fn validate_driver_reply(
    pool: &mut ReusablePythonPool,
    reply: &DriverReply,
) -> Result<Option<BootOutcome>, String> {
    if reply.kind == "unsupported" {
        pool.discard_worker();
        return Ok(Some(BootOutcome::Unsupported(reply.reason.clone())));
    }
    if !reply.ok {
        pool.discard_worker();
        return Err(reply.reason.clone());
    }
    Ok(None)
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
    let init_reply = open_or_retarget_worker(pool, &files, pytest_args, verbose)?;
    if let Some(early) = validate_driver_reply(pool, &init_reply)? {
        return Ok(early);
    }
    pool.loaded_files_sig = file_sig;
    let baseline = pool
        .worker
        .as_mut()
        .expect("worker present")
        .baseline(pytest_args)?;
    if let Some(early) = validate_driver_reply(pool, &baseline)? {
        return Ok(early);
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

fn map_restart_outcome(outcome: BootOutcome) -> Result<(), String> {
    match outcome {
        BootOutcome::Ready(_) => Ok(()),
        BootOutcome::Unsupported(reason) => Err(reason),
        BootOutcome::BaselineFailed(tail) => Err(format!("baseline failed on restart: {tail}")),
    }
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
    let outcome = boot_and_baseline(
        pool,
        ctx.file_spec,
        ctx.file_sig.to_vec(),
        ctx.pytest_args,
        ctx.verbose,
    )?;
    map_restart_outcome(outcome)
}

fn record_killed_route(route: &SiteRouteEntry, frel: Option<String>, seconds: f64, ctx: &mut ExecCtx<'_>) {
    if let Some(rel) = frel
        && !rel.is_empty()
    {
        *ctx.last_killer = Some(rel.clone());
        ctx.killers.insert(route.mutation_id.clone(), rel);
    }
    ctx.in_process_killed.insert(route.site_idx);
    ctx.tracker.record(
        &ctx.selected[route.site_idx],
        SiteRunOutcome {
            status: "killed".to_string(),
            label: "KILLED",
            seconds,
        },
    );
}

fn record_plain_status(
    site: &Site,
    tracker: &ProgressTracker<'_>,
    status: &str,
    label: &'static str,
    seconds: f64,
) {
    tracker.record(
        site,
        SiteRunOutcome {
            status: status.to_string(),
            label,
            seconds,
        },
    );
}

fn apply_single_reply(
    pool: &mut ReusablePythonPool,
    route: &SiteRouteEntry,
    reply: Result<Option<DriverReply>, String>,
    ctx: &mut ExecCtx<'_>,
) -> Result<(), String> {
    match reply {
        Ok(Some(rep)) if rep.ok && rep.outcome == "killed" => {
            let frel = rep
                .failing_file_rel
                .or_else(|| rep.failing_files_rel.first().cloned());
            record_killed_route(route, frel, rep.duration_ms / 1000.0, ctx);
            Ok(())
        }
        Ok(Some(rep)) if rep.ok && rep.outcome == "survived" => {
            record_plain_status(
                &ctx.selected[route.site_idx],
                ctx.tracker,
                "survived",
                "SURVIVED",
                rep.duration_ms / 1000.0,
            );
            Ok(())
        }
        Ok(Some(rep)) if rep.ok && rep.outcome == "timeout" => {
            record_plain_status(
                &ctx.selected[route.site_idx],
                ctx.tracker,
                "timeout",
                "TIMEOUT",
                rep.duration_ms / 1000.0,
            );
            Ok(())
        }
        Ok(None) => {
            pool.discard_worker();
            record_plain_status(
                &ctx.selected[route.site_idx],
                ctx.tracker,
                "timeout",
                "TIMEOUT",
                ctx.timeout_s,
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
    ctx.executed_items.extend(ordered.iter().cloned());
    let worker = pool.worker.as_mut().expect("worker present");
    let reply = worker.run_mutant(Some(route.site_id), None, &ordered, ctx.timeout_s, false);
    apply_single_reply(pool, route, reply, ctx)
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
            record_killed_route(route, route.file_rels.get(nid).cloned(), per_site_secs, ctx);
        } else {
            record_plain_status(
                &ctx.selected[route.site_idx],
                ctx.tracker,
                "survived",
                "SURVIVED",
                per_site_secs,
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
    ctx.executed_items.extend(union_nodeids.iter().cloned());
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

fn canary_passed(pool: &mut ReusablePythonPool, ctx: &CanaryMergeCtx<'_>) -> bool {
    let items: Vec<String> = ctx.executed_items.iter().cloned().collect();
    pool.worker
        .as_mut()
        .and_then(|w| w.canary(&items, ctx.timeout_s).ok())
        .is_some_and(|rep| rep.ok && rep.passed)
}

fn reverify_killed_after_canary_failure<R: Runner + Sync>(
    pool: &mut ReusablePythonPool,
    ctx: &CanaryMergeCtx<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    outcomes: &mut HashMap<String, String>,
    killers: &mut HashMap<String, String>,
) -> Option<PlanExecutionOutcome> {
    eprintln!(
        "[mutator] WARN  {} canary failed; re-verifying {} killed site(s) in isolated subprocess",
        ctx.req.file_key,
        ctx.in_process_killed.len()
    );
    pool.discard_worker();
    let mut killed_vec: Vec<usize> = ctx.in_process_killed.iter().copied().collect();
    killed_vec.sort_unstable();
    let verified =
        match run_subprocess_subset(ctx.req, runner, baselines, ctx.command, ctx.cwd, &killed_vec) {
            Ok(v) => v,
            Err(err_outcome) => return Some(err_outcome),
        };
    for (mid, status) in verified {
        if status != "killed" {
            killers.remove(&mid);
        }
        outcomes.insert(mid, status);
    }
    None
}

fn merge_fallback_outcomes<R: Runner + Sync>(
    ctx: &CanaryMergeCtx<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    outcomes: &mut HashMap<String, String>,
) -> Option<PlanExecutionOutcome> {
    if ctx.fallback_indices.is_empty() {
        return None;
    }
    match run_subprocess_subset(
        ctx.req,
        runner,
        baselines,
        ctx.command,
        ctx.cwd,
        ctx.fallback_indices,
    ) {
        Ok(fb_outcomes) => {
            outcomes.extend(fb_outcomes);
            None
        }
        Err(err_outcome) => Some(err_outcome),
    }
}

fn verify_canary_and_merge_fallbacks<R: Runner + Sync>(
    pool: &mut ReusablePythonPool,
    ctx: &CanaryMergeCtx<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    outcomes: &mut HashMap<String, String>,
    killers: &mut HashMap<String, String>,
) -> Option<PlanExecutionOutcome> {
    let needs_canary = !ctx.executed_items.is_empty() && !ctx.in_process_killed.is_empty();
    if needs_canary
        && !canary_passed(pool, ctx)
        && let Some(err) =
            reverify_killed_after_canary_failure(pool, ctx, runner, baselines, outcomes, killers)
    {
        return Some(err);
    }
    merge_fallback_outcomes(ctx, runner, baselines, outcomes)
}

fn unavailable_result(reason: impl Into<String>) -> PythonSchemataRunResult {
    PythonSchemataRunResult {
        execution: PythonSchemataExecution::Unavailable {
            reason: reason.into(),
        },
    }
}

fn done_result(outcome: PlanExecutionOutcome) -> PythonSchemataRunResult {
    PythonSchemataRunResult {
        execution: PythonSchemataExecution::Done(outcome),
    }
}

struct PreparedPythonRun {
    py_cmd: PythonTestCommand,
    plan: PythonSchemataPlan,
    rel: String,
    abs: String,
    cwd_resolved: PathBuf,
}

fn prepare_python_run(
    req: &FileExecutionRequest<'_>,
    command: &Command,
    cwd: &Path,
) -> Result<PreparedPythonRun, PythonSchemataRunResult> {
    let py_cmd = extract_python_test_command(command)
        .ok_or_else(|| unavailable_result("not a python -m pytest/unittest command"))?;
    let source_str = std::str::from_utf8(req.original)
        .map_err(|_| unavailable_result("source is not valid UTF-8"))?;
    let plan = compile_python_schemata(source_str, req.selected).map_err(unavailable_result)?;
    if plan.schematized_count == 0 {
        return Err(unavailable_result("no schematizable Python sites"));
    }
    let root_resolved = resolve_path(req.root);
    let source_resolved = resolve_path(req.source);
    let rel = relative_posix(&source_resolved, &root_resolved)
        .unwrap_or_else(|| req.file_key.to_string());
    let abs = source_resolved.to_string_lossy().into_owned();
    Ok(PreparedPythonRun {
        py_cmd,
        plan,
        rel,
        abs,
        cwd_resolved: resolve_path(cwd),
    })
}

fn start_python_baseline<'a>(
    pool_slot: &'a mut Option<ReusablePythonPool>,
    prepared: &PreparedPythonRun,
    file_spec: &FilePayload<'_>,
    file_sig: &[String],
    command: &Command,
    verbose: bool,
) -> Result<(&'a mut ReusablePythonPool, Box<DriverReply>), PythonSchemataRunResult> {
    let key = PythonPoolKey {
        python_bin: prepared.py_cmd.python_bin.clone(),
        runner_mode: prepared.py_cmd.runner_mode.to_string(),
        cwd_resolved: prepared.cwd_resolved.clone(),
    };
    let pool = ensure_pool(pool_slot, key)
        .map_err(|err| unavailable_result(format!("failed to initialize python pool: {err}")))?;
    let outcome = boot_and_baseline(
        pool,
        file_spec,
        file_sig.to_vec(),
        &prepared.py_cmd.extra_args,
        verbose,
    )
    .map_err(unavailable_result)?;
    let baseline = match outcome {
        BootOutcome::Ready(rep) => rep,
        BootOutcome::Unsupported(reason) => return Err(unavailable_result(reason)),
        BootOutcome::BaselineFailed(output_tail) => {
            return Err(done_result(PlanExecutionOutcome::BaselineFailed {
                command_display: display_command(command),
                output_tail,
            }));
        }
    };
    if baseline.total_tests == 0 {
        return Err(unavailable_result("pytest collected 0 tests"));
    }
    Ok((pool, baseline))
}

struct BatchRunArgs<'a> {
    req: &'a FileExecutionRequest<'a>,
    routing: &'a RoutingBuild,
    timeout_s: f64,
    baseline_seconds: f64,
    pytest_args: &'a [String],
    file_spec: &'a FilePayload<'a>,
    file_sig: &'a [String],
    verbose: bool,
}

struct BatchRunOutput {
    outcomes: HashMap<String, String>,
    killers: HashMap<String, String>,
    executed_items: BTreeSet<String>,
    in_process_killed: HashSet<usize>,
}

fn run_batches_and_finish(
    pool: &mut ReusablePythonPool,
    args: &BatchRunArgs<'_>,
) -> Result<BatchRunOutput, String> {
    let batches = pack_disjoint_routes(&args.routing.routes);
    let tracker = ProgressTracker::new(
        args.req.file_key,
        args.req.selected.len(),
        1,
        Some(args.baseline_seconds),
        Some("python-schemata"),
        args.req.checkpoint,
    );
    for skip in &args.routing.skips {
        record_plain_status(
            &args.req.selected[skip.site_idx],
            &tracker,
            "survived",
            skip.label,
            0.0,
        );
    }
    let mut killers = HashMap::new();
    let mut executed_items = BTreeSet::new();
    let mut in_process_killed = HashSet::new();
    let mut last_killer = None;
    let mut ctx = ExecCtx {
        selected: args.req.selected,
        timeout_s: args.timeout_s,
        pytest_args: args.pytest_args,
        file_spec: args.file_spec,
        file_sig: args.file_sig,
        verbose: args.verbose,
        tracker: &tracker,
        killers: &mut killers,
        executed_items: &mut executed_items,
        in_process_killed: &mut in_process_killed,
        last_killer: &mut last_killer,
        restarts: 0,
    };
    for batch in &batches {
        run_packed_batch(pool, batch, &args.routing.routes, &mut ctx)?;
    }
    let mut outcomes = HashMap::new();
    tracker.finish(&mut outcomes);
    Ok(BatchRunOutput {
        outcomes,
        killers,
        executed_items,
        in_process_killed,
    })
}

fn execute_python_schemata_inner<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    pool_slot: &mut Option<ReusablePythonPool>,
    command: &Command,
    cwd: &Path,
) -> Result<PlanExecutionOutcome, PythonSchemataRunResult> {
    let prepared = prepare_python_run(req, command, cwd)?;
    let file_spec = FilePayload {
        rel: &prepared.rel,
        abs: &prepared.abs,
        source: &prepared.plan.transformed_source,
    };
    let file_sig = vec![format!(
        "{}:{}",
        prepared.abs,
        prepared.plan.transformed_source.len()
    )];
    let (pool, baseline) = start_python_baseline(
        pool_slot,
        &prepared,
        &file_spec,
        &file_sig,
        command,
        runner.is_verbose(),
    )?;
    let baseline_seconds = baseline.duration_ms / 1000.0;
    let timeout_s = req
        .timeout_policy
        .validate_against_baseline(baseline_seconds)
        .map_err(|message| done_result(PlanExecutionOutcome::TimeoutCapTooLow { message }))?;
    let routing = build_site_routes(req.selected, &prepared.plan, &baseline);
    let batch_args = BatchRunArgs {
        req,
        routing: &routing,
        timeout_s,
        baseline_seconds,
        pytest_args: &prepared.py_cmd.extra_args,
        file_spec: &file_spec,
        file_sig: &file_sig,
        verbose: runner.is_verbose(),
    };
    let mut run_out = run_batches_and_finish(pool, &batch_args).map_err(unavailable_result)?;
    let canary_ctx = CanaryMergeCtx {
        req,
        command,
        cwd,
        timeout_s,
        executed_items: &run_out.executed_items,
        in_process_killed: &run_out.in_process_killed,
        fallback_indices: &routing.fallbacks,
    };
    if let Some(err_outcome) = verify_canary_and_merge_fallbacks(
        pool,
        &canary_ctx,
        runner,
        baselines,
        &mut run_out.outcomes,
        &mut run_out.killers,
    ) {
        return Ok(err_outcome);
    }
    Ok(PlanExecutionOutcome::Completed {
        outcomes: run_out.outcomes,
        killers: run_out.killers,
    })
}

/// Execute a Python Mutant Schemata plan and return execution outcome (with embedded killers map).
pub(crate) fn execute_python_schemata_plan_with_killers<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    pool_slot: &mut Option<ReusablePythonPool>,
    command: &Command,
    cwd: &Path,
) -> PythonSchemataRunResult {
    match execute_python_schemata_inner(req, runner, baselines, pool_slot, command, cwd) {
        Ok(outcome) => done_result(outcome),
        Err(early) => early,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{CommandResult, SchemataMode, TestPlan, TimeoutPolicy};
    use crate::sites::discover_raw;

    struct StubRunner {
        calls: std::sync::Mutex<Vec<Command>>,
        return_code: i32,
    }

    impl StubRunner {
        fn new(return_code: i32) -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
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

    fn make_req<'a>(
        root: &'a Path,
        source: &'a Path,
        original: &'a [u8],
        selected: &'a [Site],
        plan: &'a TestPlan,
        importers: &'a HashSet<String>,
        timeout_policy: TimeoutPolicy,
    ) -> FileExecutionRequest<'a> {
        FileExecutionRequest {
            root,
            source,
            file_key: "src/calc.py",
            language: "python",
            original,
            selected,
            plan,
            importers,
            tiered_specs: None,
            full_graph: false,
            timeout_policy,
            max_workers: Some(1),
            schemata_mode: SchemataMode::Auto,
            checkpoint: None,
        }
    }

    fn python_bin() -> &'static str {
        if cfg!(windows) { "python" } else { "python3" }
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
        assert_eq!(parsed_pytest.extra_args, vec!["-k", "foo"]);

        let parsed_unittest = extract_python_test_command(&Command::Argv(vec![
            "python".into(),
            "-m".into(),
            "unittest".into(),
            "discover".into(),
        ]))
        .expect("unittest");
        assert_eq!(parsed_unittest.runner_mode, "unittest");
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
        assert_eq!(pack_disjoint_routes(&routes), vec![vec![0, 1], vec![2], vec![3]]);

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
    fn single_reply_validation_prepare_errors_and_restart_budget_work() {
        let dir = std::env::temp_dir().join(format!("mutator_py_units_{}", uuid::Uuid::new_v4()));
        let src = dir.join("src").join("calc.py");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, "def f(a, b):\n    return a + b\n").unwrap();
        let sites = sites_for("def f(a, b):\n    return a + b\n");
        let plan = TestPlan::subprocess(Command::Shell("pytest".into()), dir.clone());
        let importers = HashSet::new();

        let shell_req = make_req(&dir, &src, b"def f(a, b):\n    return a + b\n", &sites, &plan, &importers, TimeoutPolicy::default());
        assert!(matches!(
            prepare_python_run(&shell_req, &Command::Shell("pytest".into()), &dir),
            Err(PythonSchemataRunResult { execution: PythonSchemataExecution::Unavailable { .. } })
        ));
        let bad_utf8 = [0xffu8, 0xfe];
        let utf8_cmd = Command::Argv(vec![python_bin().into(), "-m".into(), "pytest".into()]);
        let utf8_req = make_req(&dir, &src, &bad_utf8, &sites, &plan, &importers, TimeoutPolicy::default());
        assert!(matches!(
            prepare_python_run(&utf8_req, &utf8_cmd, &dir),
            Err(PythonSchemataRunResult { execution: PythonSchemataExecution::Unavailable { .. } })
        ));
        let empty_sites = sites_for("LIMIT = 1 + 0\n");
        let empty_req = make_req(&dir, &src, b"LIMIT = 1 + 0\n", &empty_sites, &plan, &importers, TimeoutPolicy::default());
        assert!(matches!(
            prepare_python_run(&empty_req, &utf8_cmd, &dir),
            Err(PythonSchemataRunResult { execution: PythonSchemataExecution::Unavailable { .. } })
        ));

        let mut pool = ReusablePythonPool::create(PythonPoolKey {
            python_bin: python_bin().into(),
            runner_mode: "unittest".into(),
            cwd_resolved: resolve_path(&dir),
        })
        .unwrap();
        let unsupported = DriverReply { kind: "unsupported".into(), reason: "no pytest".into(), ..Default::default() };
        assert!(matches!(validate_driver_reply(&mut pool, &unsupported), Ok(Some(BootOutcome::Unsupported(_)))));
        let failed = DriverReply { ok: false, reason: "boom".into(), ..Default::default() };
        assert!(validate_driver_reply(&mut pool, &failed).is_err());

        let tracker = ProgressTracker::new("src/calc.py", sites.len(), 1, None, None, None);
        let mut killers = HashMap::new();
        let mut executed = BTreeSet::new();
        let mut killed_set = HashSet::new();
        let mut last_killer = None;
        let file_spec = FilePayload { rel: "src/calc.py", abs: "calc.py", source: "" };
        let sig = vec![];
        let mut ctx = ExecCtx {
            selected: &sites,
            timeout_s: 1.0,
            pytest_args: &[],
            file_spec: &file_spec,
            file_sig: &sig,
            verbose: false,
            tracker: &tracker,
            killers: &mut killers,
            executed_items: &mut executed,
            in_process_killed: &mut killed_set,
            last_killer: &mut last_killer,
            restarts: MAX_WORKER_RESTARTS,
        };
        assert!(ensure_worker_ready(&mut pool, &mut ctx).is_err());

        let route = SiteRouteEntry {
            site_idx: 0,
            site_id: 1,
            mutation_id: sites[0].mutation_id.clone(),
            nodeids: vec!["t::a".into()],
            file_rels: HashMap::from([("t::a".into(), "tests/t.py".into())]),
            reachable_nodeids: HashSet::from(["t::a".into()]),
            module_hit: false,
        };
        let killed_rep = DriverReply { ok: true, outcome: "killed".into(), failing_file_rel: Some("tests/t.py".into()), duration_ms: 5.0, ..Default::default() };
        assert!(apply_single_reply(&mut pool, &route, Ok(Some(killed_rep)), &mut ctx).is_ok());
        let surv_rep = DriverReply { ok: true, outcome: "survived".into(), duration_ms: 2.0, ..Default::default() };
        assert!(apply_single_reply(&mut pool, &route, Ok(Some(surv_rep)), &mut ctx).is_ok());
        let to_rep = DriverReply { ok: true, outcome: "timeout".into(), duration_ms: 10.0, ..Default::default() };
        assert!(apply_single_reply(&mut pool, &route, Ok(Some(to_rep)), &mut ctx).is_ok());
        assert!(apply_single_reply(&mut pool, &route, Ok(None), &mut ctx).is_ok());
        assert!(apply_single_reply(&mut pool, &route, Err("ipc dead".into()), &mut ctx).is_err());
        let bad_rep = DriverReply { ok: false, reason: "err".into(), ..Default::default() };
        assert!(apply_single_reply(&mut pool, &route, Ok(Some(bad_rep)), &mut ctx).is_err());
        assert_eq!(ctx.killers.get(&sites[0].mutation_id).map(String::as_str), Some("tests/t.py"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restart_outcome_and_reply_recv_cover_all_branches() {
        assert!(map_restart_outcome(BootOutcome::Ready(Box::default())).is_ok());
        assert_eq!(
            map_restart_outcome(BootOutcome::Unsupported("missing".into())).unwrap_err(),
            "missing"
        );
        assert!(
            map_restart_outcome(BootOutcome::BaselineFailed("boom".into()))
                .unwrap_err()
                .contains("boom")
        );

        let tail = TailBuffer::default();
        tail.push_line("stderr-hint");
        let (tx, rx) = mpsc::channel();
        tx.send(DriverReply { id: 99, ..Default::default() }).unwrap();
        tx.send(DriverReply { id: 5, ok: true, ..Default::default() }).unwrap();
        let got = recv_matching_reply(&rx, 5, Instant::now() + Duration::from_secs(1), &tail)
            .unwrap()
            .unwrap();
        assert_eq!(got.id, 5);

        tx.send(DriverReply { id: -1, reason: "err".into(), ..Default::default() }).unwrap();
        let neg = recv_matching_reply(&rx, 7, Instant::now() + Duration::from_secs(1), &tail)
            .unwrap()
            .unwrap();
        assert_eq!(neg.id, -1);

        let zero_to = recv_matching_reply(&rx, 8, Instant::now(), &tail).unwrap();
        assert!(zero_to.is_none());

        let wait_to = recv_matching_reply(&rx, 8, Instant::now() + Duration::from_millis(15), &tail)
            .unwrap();
        assert!(wait_to.is_none());

        drop(tx);
        let disc = recv_matching_reply(&rx, 8, Instant::now() + Duration::from_secs(1), &tail);
        assert!(disc.unwrap_err().contains("stderr-hint"));
    }

    #[test]
    fn runner_executes_0ms_skip_pack_kill_timeout_and_canary_fallback() {
        let dir = std::env::temp_dir().join(format!("mutator_py_runner_test_{}", uuid::Uuid::new_v4()));
        let src = dir.join("src").join("calc.py");
        let tests_dir = dir.join("tests");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&tests_dir).unwrap();
        std::fs::write(tests_dir.join("__init__.py"), "").unwrap();
        write_fake_pytest_pkg(&dir);

        let original = "def is_big(x):\n    return x > 10\ndef add(a, b):\n    return a + b\ndef sub(a, b):\n    return a - b\n";
        std::fs::write(&src, original).unwrap();
        std::fs::write(
            tests_dir.join("test_a.py"),
            "from calc import is_big, add\ndef test_big_non_infected():\n    assert is_big(20) is True\ndef test_add():\n    assert add(2, 3) == 5\n",
        )
        .unwrap();
        std::fs::write(
            tests_dir.join("test_b.py"),
            "from calc import sub\ndef test_sub():\n    assert sub(5, 2) == 3\n",
        )
        .unwrap();

        let sites = sites_for(original);
        let cmd = Command::Argv(vec![python_bin().into(), "-m".into(), "pytest".into()]);
        let plan = TestPlan::subprocess(cmd.clone(), dir.clone());
        let importers = HashSet::new();
        let req = make_req(&dir, &src, original.as_bytes(), &sites, &plan, &importers, TimeoutPolicy::default());
        let stub = StubRunner::new(0);
        let mut baselines = BaselineCache::new();
        let mut pool = None;
        let result = execute_python_schemata_plan_with_killers(&req, &stub, &mut baselines, &mut pool, &cmd, &dir);
        match result.execution {
            PythonSchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, killers }) => {
                let gt_id = &sites.iter().find(|s| s.original == ">").unwrap().mutation_id;
                let add_id = &sites.iter().find(|s| s.original == "+").unwrap().mutation_id;
                let sub_id = &sites.iter().find(|s| s.original == "-").unwrap().mutation_id;
                assert_eq!(outcomes.get(gt_id).map(String::as_str), Some("survived"));
                assert_eq!(outcomes.get(add_id).map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get(sub_id).map(String::as_str), Some("killed"));
                assert_eq!(killers.get(add_id).map(String::as_str), Some("tests/test_a.py"));
                assert_eq!(killers.get(sub_id).map(String::as_str), Some("tests/test_b.py"));
            }
            PythonSchemataExecution::Done(other) => panic!("unexpected outcome: {other:?}"),
            PythonSchemataExecution::Unavailable { reason } => panic!("unavailable: {reason}"),
        }
        assert_eq!(std::fs::read_to_string(&src).unwrap(), original);
        assert!(stub.calls.lock().unwrap().is_empty());

        std::fs::write(
            tests_dir.join("test_b.py"),
            "from calc import sub\nCALLS = 0\ndef test_sub():\n    global CALLS\n    CALLS += 1\n    assert sub(5, 2) == 3\n    assert CALLS <= 2\n",
        )
        .unwrap();
        let mut pool2 = None;
        let canary_res = execute_python_schemata_plan_with_killers(&req, &stub, &mut baselines, &mut pool2, &cmd, &dir);
        match canary_res.execution {
            PythonSchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, killers }) => {
                let add_id = &sites.iter().find(|s| s.original == "+").unwrap().mutation_id;
                assert_eq!(outcomes.get(add_id).map(String::as_str), Some("survived"));
                assert!(!killers.contains_key(add_id));
                assert!(!stub.calls.lock().unwrap().is_empty());
            }
            PythonSchemataExecution::Done(d) => panic!("unexpected done: {d:?}"),
            PythonSchemataExecution::Unavailable { reason } => panic!("unavailable: {reason}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_enforces_timeout_1_5x_baseline_guard() {
        let dir = std::env::temp_dir().join(format!("mutator_py_timeout_guard_{}", uuid::Uuid::new_v4()));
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
        let cmd = Command::Argv(vec![python_bin().into(), "-m".into(), "pytest".into()]);
        let plan = TestPlan::subprocess(cmd.clone(), dir.clone());
        let importers = HashSet::new();
        let req = make_req(
            &dir,
            &src,
            original.as_bytes(),
            &sites,
            &plan,
            &importers,
            TimeoutPolicy { factor: 10.0, max_seconds: Some(0.1) },
        );
        let stub = StubRunner::new(0);
        let mut baselines = BaselineCache::new();
        let mut pool = None;
        let res = execute_python_schemata_plan_with_killers(&req, &stub, &mut baselines, &mut pool, &cmd, &dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(
            res.execution,
            PythonSchemataExecution::Done(PlanExecutionOutcome::TimeoutCapTooLow { .. })
        ));
    }

    #[test]
    fn runner_executes_real_stdlib_unittest_end_to_end() {
        let dir = std::env::temp_dir().join(format!("mutator_py_real_unittest_{}", uuid::Uuid::new_v4()));
        let src = dir.join("src").join("calc.py");
        let tests_dir = dir.join("tests");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&tests_dir).unwrap();
        std::fs::write(tests_dir.join("__init__.py"), "").unwrap();
        let original = "def is_big(x):\n    return x > 10\ndef add(a, b):\n    return a + b\ndef sub(a, b):\n    return a - b\n";
        std::fs::write(&src, original).unwrap();
        std::fs::write(
            tests_dir.join("test_a.py"),
            "import unittest\nfrom calc import is_big, add\nclass TestA(unittest.TestCase):\n    def test_big(self):\n        self.assertTrue(is_big(20))\n    def test_add(self):\n        self.assertEqual(add(2, 3), 5)\n",
        )
        .unwrap();
        std::fs::write(
            tests_dir.join("test_b.py"),
            "import unittest\nfrom calc import sub\nclass TestB(unittest.TestCase):\n    def test_sub(self):\n        self.assertEqual(sub(5, 2), 3)\n",
        )
        .unwrap();
        let sites = sites_for(original);
        let cmd = Command::Argv(vec![python_bin().into(), "-m".into(), "unittest".into(), "discover".into()]);
        let plan = TestPlan::subprocess(cmd.clone(), dir.clone());
        let importers = HashSet::new();
        let req = make_req(&dir, &src, original.as_bytes(), &sites, &plan, &importers, TimeoutPolicy::default());
        let stub = StubRunner::new(0);
        let mut baselines = BaselineCache::new();
        let mut pool = None;
        let res = execute_python_schemata_plan_with_killers(&req, &stub, &mut baselines, &mut pool, &cmd, &dir);
        assert_eq!(std::fs::read_to_string(&src).unwrap(), original);
        assert!(stub.calls.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        match res.execution {
            PythonSchemataExecution::Done(PlanExecutionOutcome::Completed { outcomes, killers }) => {
                let gt_id = &sites.iter().find(|s| s.original == ">").unwrap().mutation_id;
                let add_id = &sites.iter().find(|s| s.original == "+").unwrap().mutation_id;
                let sub_id = &sites.iter().find(|s| s.original == "-").unwrap().mutation_id;
                assert_eq!(outcomes.get(gt_id).map(String::as_str), Some("survived"));
                assert_eq!(outcomes.get(add_id).map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get(sub_id).map(String::as_str), Some("killed"));
                assert_eq!(killers.get(add_id).map(String::as_str), Some("tests/test_a.py"));
                assert_eq!(killers.get(sub_id).map(String::as_str), Some("tests/test_b.py"));
            }
            PythonSchemataExecution::Done(other) => panic!("unexpected outcome: {other:?}"),
            PythonSchemataExecution::Unavailable { reason } => panic!("unavailable: {reason}"),
        }
    }
}
