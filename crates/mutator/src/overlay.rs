//! Filesystem symlink overlays, binary-preserving mutations, and subprocess worker execution.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::import_graph::importers_of;
use crate::model::Site;
use crate::path_util::{relative_posix, resolve_path};
use crate::routing::TieredSpecs;
use crate::runner::{
    BaselineCache, BaselineKey, Command, Runner, SchemataMode, TestPlan, TimeoutPolicy,
    display_command,
};

/// Directories excluded from worker symlink overlays.
pub const SKIP_LINK: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".idea",
    ".venv",
    "venv",
    "target",
    "dist",
    "build",
    "out",
    "coverage",
    ".metrics",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".clj-kondo",
    ".gradle",
    ".build",
    ".swiftpm",
    "DerivedData",
];

/// Top-level manifest/config files copied privately into each worker.
pub const CONFIGS: &[&str] = &[
    "deps.edn",
    "bb.edn",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "go.mod",
    "go.sum",
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "tsconfig.json",
    "Cargo.toml",
    "Cargo.lock",
    "pyproject.toml",
    "pytest.ini",
    "setup.cfg",
    "setup.py",
    "conftest.py",
    "requirements.txt",
    "Pipfile",
    "poetry.lock",
];

const LOCKFILES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "Cargo.lock",
    "go.sum",
    "poetry.lock",
];

/// Replace UTF-8 byte slice `start..end` in `source` with `mutant`.
pub fn apply_site(source: &str, start: usize, end: usize, mutant: &str) -> Result<String, String> {
    let updated = apply_site_bytes(source.as_bytes(), start, end, mutant)?;
    String::from_utf8(updated).map_err(|e| e.to_string())
}

/// Apply a byte mutation directly on raw file bytes so non-mutated lines (including CRLF) are preserved verbatim.
pub fn apply_site_bytes(
    original: &[u8],
    start: usize,
    end: usize,
    mutant: &str,
) -> Result<Vec<u8>, String> {
    if start > end || end > original.len() {
        return Err(format!(
            "byte span {start}..{end} out of range {}",
            original.len()
        ));
    }
    let mut updated = Vec::with_capacity(original.len() - (end - start) + mutant.len());
    updated.extend_from_slice(&original[..start]);
    updated.extend_from_slice(mutant.as_bytes());
    updated.extend_from_slice(&original[end..]);
    Ok(updated)
}

/// Smaller of site count, available cores, and optional `--max-workers` (or default worker cap), clamped to at least 1.
pub fn worker_count(site_count: usize, requested: Option<usize>) -> usize {
    let processors = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    worker_count_for(site_count, processors, requested)
}

pub(crate) fn worker_count_for(
    site_count: usize,
    processors: usize,
    requested: Option<usize>,
) -> usize {
    let limit = match requested {
        Some(n) => n,
        None => ub_runtime::default_mutator_workers(processors),
    };
    1.max(site_count.min(processors).min(limit))
}

/// Create a fresh run directory under `root/target/mutation-workers`.
pub fn new_run_dir(root: &Path) -> std::io::Result<PathBuf> {
    let directory = root
        .join("target")
        .join("mutation-workers")
        .join(format!("run-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory)?;
    Ok(directory)
}

pub(crate) fn acquire_run_dir(root: &Path) -> std::io::Result<PathBuf> {
    let workers_dir = root.join("target").join("mutation-workers");
    std::fs::create_dir_all(&workers_dir)?;
    let stable = workers_dir.join("run-active");
    if std::fs::symlink_metadata(&stable).is_ok() {
        let _ = delete_tree_with(&stable, 2, std::thread::sleep);
    }
    match std::fs::create_dir(&stable) {
        Ok(()) => Ok(stable),
        Err(_) => new_run_dir(root),
    }
}

fn ignore_not_found(res: std::io::Result<()>) -> std::io::Result<()> {
    match res {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn remove_symlink_entry(path: &Path, meta: &std::fs::Metadata) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        let is_dir_link = (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0;
        ignore_not_found(if is_dir_link {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        })
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        ignore_not_found(std::fs::remove_file(path))
    }
}

fn remove_link_entry(path: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return remove_symlink_entry(path, &meta);
    }
    if meta.is_dir() {
        std::fs::remove_dir(path)
    } else {
        ignore_not_found(std::fs::remove_file(path))
    }
}

fn create_os_symlink(link: &Path, resolved_target: &Path, is_dir: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let _ = is_dir;
        std::os::unix::fs::symlink(resolved_target, link)
    }
    #[cfg(windows)]
    {
        if is_dir {
            std::os::windows::fs::symlink_dir(resolved_target, link)
        } else {
            std::os::windows::fs::symlink_file(resolved_target, link)
        }
    }
}

fn symlink_known(
    link: &Path,
    resolved_target: &Path,
    is_dir: bool,
    check_existing: bool,
) -> std::io::Result<()> {
    if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if check_existing && std::fs::symlink_metadata(link).is_ok() {
        remove_link_entry(link)?;
    }
    create_os_symlink(link, resolved_target, is_dir)
}

/// Create a symlink from `link` to resolved `target`, replacing any existing link/file at `link`.
pub fn symlink(link: &Path, target: &Path) -> std::io::Result<()> {
    let resolved = resolve_path(target);
    symlink_known(link, &resolved, resolved.is_dir(), true)
}

/// Remove a worker tree without following symlinks into the real project.
pub fn delete_tree(path: &Path) -> std::io::Result<()> {
    delete_tree_with(path, 20, std::thread::sleep)
}

/// Retryable tree deletion with configurable attempt count and sleep hook for tests.
pub fn delete_tree_with<F>(path: &Path, attempts: usize, mut sleep: F) -> std::io::Result<()>
where
    F: FnMut(Duration),
{
    let mut last_err = None;
    for attempt in 0..attempts {
        match delete_once_inner(path, true) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < attempts {
                    sleep(Duration::from_secs_f64(0.25 * (attempt + 1) as f64));
                }
            }
        }
    }
    match last_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn delete_dir_parallel(path: &Path) -> std::io::Result<()> {
    let entries: Vec<PathBuf> = std::fs::read_dir(path)?
        .map(|entry| entry.map(|item| item.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    if entries.len() > 1 {
        entries
            .par_iter()
            .try_for_each(|p| delete_once_inner(p, false))?;
    } else {
        for child in &entries {
            delete_once_inner(child, false)?;
        }
    }
    Ok(())
}

fn delete_dir_contents(path: &Path, parallel: bool) -> std::io::Result<()> {
    if parallel {
        delete_dir_parallel(path)?;
    } else {
        for entry in std::fs::read_dir(path)? {
            delete_once_inner(&entry?.path(), false)?;
        }
    }
    std::fs::remove_dir(path)
}

fn delete_once_inner(path: &Path, parallel: bool) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return remove_link_entry(path);
    }
    if meta.is_dir() {
        return delete_dir_contents(path, parallel);
    }
    ignore_not_found(std::fs::remove_file(path))
}

pub(crate) fn read_configs(root: &Path, relative: &str) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    let mut configs = Vec::new();
    let mut seen = HashSet::new();
    for &name in CONFIGS.iter().chain(crate::vitest::CONFIG_FILES.iter()) {
        if LOCKFILES.contains(&name) || name == relative || !seen.insert(name) {
            continue;
        }
        let source = root.join(name);
        if source.is_file() {
            configs.push((name.to_string(), std::fs::read(&source)?));
        }
    }
    Ok(configs)
}

pub(crate) fn resolve_extra_config_rel(
    root_resolved: &Path,
    cwd: &Path,
    relative: &str,
    cfg_path: &str,
) -> Option<(String, PathBuf)> {
    let resolved_cwd = resolve_path(cwd);
    let candidate = Path::new(cfg_path);
    let abs = if candidate.is_absolute() {
        resolve_path(candidate)
    } else {
        resolve_path(&resolved_cwd.join(candidate))
    };
    if !abs.is_file() {
        return None;
    }
    let rel = relative_posix(&abs, root_resolved)?;
    (rel != relative).then_some((rel, abs))
}

pub(crate) fn read_nested_configs(
    root_resolved: &Path,
    relative: &str,
    cwd: &Path,
    extra_config: Option<&str>,
) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    let mut nested = Vec::new();
    let mut seen = HashSet::new();
    let resolved_cwd = resolve_path(cwd);
    if resolved_cwd != *root_resolved
        && let Some(cwd_rel) = relative_posix(&resolved_cwd, root_resolved)
    {
        for &name in ["package.json", "tsconfig.json"]
            .iter()
            .chain(crate::vitest::CONFIG_FILES.iter())
        {
            let rel = format!("{cwd_rel}/{name}");
            let src = root_resolved.join(&rel);
            if rel != relative && src.is_file() && seen.insert(rel.clone()) {
                nested.push((rel, std::fs::read(&src)?));
            }
        }
    }
    if let Some((rel, abs)) = extra_config
        .and_then(|p| resolve_extra_config_rel(root_resolved, cwd, relative, p))
        && rel.contains('/')
        && seen.insert(rel.clone())
    {
        nested.push((rel, std::fs::read(&abs)?));
    }
    Ok(nested)
}

fn write_configs(worker: &Path, configs: &[(String, Vec<u8>)]) -> std::io::Result<()> {
    for (name, bytes) in configs {
        std::fs::write(worker.join(name), bytes)?;
    }
    Ok(())
}

fn is_xcode_bundle(path: &Path) -> bool {
    let ext = path.extension().and_then(|s| s.to_str());
    matches!(ext, Some("xcodeproj" | "xcworkspace")) && path.is_dir()
}

fn copy_bundle(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let child = entry.path();
        let target = destination.join(entry.file_name());
        if child.is_dir() {
            copy_bundle(&child, &target)?;
        } else {
            let bytes = std::fs::read(&child)?;
            std::fs::write(target, bytes)?;
        }
    }
    Ok(())
}

fn is_skip_link(name: &str) -> bool {
    SKIP_LINK.contains(&name)
}

fn link_single_child(worker_dir: &Path, entry: &std::fs::DirEntry) -> std::io::Result<()> {
    let child = entry.path();
    let destination = worker_dir.join(entry.file_name());
    if destination.exists() || std::fs::symlink_metadata(&destination).is_ok() {
        return Ok(());
    }
    if is_xcode_bundle(&child) {
        return copy_bundle(&child, &destination);
    }
    let ft = entry.file_type()?;
    if ft.is_symlink() {
        symlink(&destination, &child)
    } else {
        create_os_symlink(&destination, &child, ft.is_dir())
    }
}

fn link_children(worker_dir: &Path, real_dir: &Path, skip: &HashSet<&str>) -> std::io::Result<()> {
    if !real_dir.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(worker_dir)?;
    for entry in std::fs::read_dir(real_dir)? {
        let entry = entry?;
        let child_name = entry.file_name();
        let name_str = child_name.to_string_lossy();
        if skip.contains(name_str.as_ref()) || is_skip_link(name_str.as_ref()) {
            continue;
        }
        link_single_child(worker_dir, &entry)?;
    }
    Ok(())
}

fn expand_directory(link: &Path, real_dir: &Path) -> std::io::Result<()> {
    if !real_dir.is_dir() {
        return Ok(());
    }
    remove_link_entry(link)?;
    std::fs::create_dir_all(link)?;
    link_children(link, real_dir, &HashSet::new())
}

fn ensure_expanded_parents(worker: &Path, relative: &str, root: &Path) -> std::io::Result<()> {
    let mut real = root.to_path_buf();
    let mut current = worker.to_path_buf();
    let segments: Vec<&str> = relative.split('/').collect();
    for &segment in &segments[..segments.len().saturating_sub(1)] {
        real = real.join(segment);
        current = current.join(segment);
        let is_sym = std::fs::symlink_metadata(&current)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_sym {
            expand_directory(&current, &real)?;
        } else if !current.exists() {
            std::fs::create_dir_all(&current)?;
        }
    }
    Ok(())
}

/// Write a file into `worker/relative`, expanding symlinked parent directories as needed.
/// When `overwrite` is false, preserves any existing non-symlink file (used for importers).
pub(crate) fn write_overlay_file(
    worker: &Path,
    relative: &str,
    bytes: &[u8],
    root: &Path,
    overwrite: bool,
) -> std::io::Result<()> {
    ensure_expanded_parents(worker, relative, root)?;
    let destination = worker.join(relative);
    let dest_is_sym = std::fs::symlink_metadata(&destination)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if dest_is_sym {
        remove_link_entry(&destination)?;
    } else if !overwrite && destination.exists() {
        return Ok(());
    }
    std::fs::write(destination, bytes)
}

fn overlay(worker: &Path, root: &Path, relative: &str, original: &[u8]) -> std::io::Result<()> {
    let segments: Vec<&str> = relative.split('/').collect();
    for index in 0..segments.len().saturating_sub(1) {
        let mut rel_dir = PathBuf::new();
        for seg in &segments[..=index] {
            rel_dir.push(seg);
        }
        let mut skip = HashSet::new();
        skip.insert(segments[index + 1]);
        link_children(&worker.join(&rel_dir), &root.join(&rel_dir), &skip)?;
    }
    let mut destination = worker.to_path_buf();
    for seg in &segments {
        destination.push(seg);
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(destination, original)
}

pub(crate) struct WorkerOverlaySpec<'a> {
    pub base: &'a Path,
    pub root_resolved: &'a Path,
    pub relative: &'a str,
    pub original: &'a [u8],
    pub count: usize,
    pub importers: &'a HashSet<String>,
    pub cwd: &'a Path,
    pub extra_config: Option<&'a str>,
}

pub(crate) fn write_single_worker(
    worker: PathBuf,
    spec: &WorkerOverlaySpec<'_>,
    first: &str,
    configs: &[(String, Vec<u8>)],
    importer_bytes: &[(&str, Vec<u8>)],
    nested_configs: &[(String, Vec<u8>)],
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(&worker)?;
    write_configs(&worker, configs)?;
    let mut top_skip = HashSet::new();
    top_skip.insert(first);
    link_children(&worker, spec.root_resolved, &top_skip)?;
    overlay(&worker, spec.root_resolved, spec.relative, spec.original)?;
    for (importer, bytes) in importer_bytes {
        write_overlay_file(&worker, importer, bytes, spec.root_resolved, false)?;
    }
    for (nested_rel, bytes) in nested_configs {
        write_overlay_file(&worker, nested_rel, bytes, spec.root_resolved, false)?;
    }
    Ok(worker)
}

pub(crate) fn load_root_configs(
    root_resolved: &Path,
    relative: &str,
    cwd: &Path,
    extra_config: Option<&str>,
) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    let mut configs = read_configs(root_resolved, relative)?;
    if let Some((rel, abs)) = extra_config
        .and_then(|p| resolve_extra_config_rel(root_resolved, cwd, relative, p))
        && !rel.contains('/')
        && !configs.iter().any(|(name, _)| name == &rel)
    {
        configs.push((rel, std::fs::read(&abs)?));
    }
    Ok(configs)
}

pub(crate) fn create_workers_with_extras(
    spec: &WorkerOverlaySpec<'_>,
) -> std::io::Result<Vec<PathBuf>> {
    let first = spec.relative.split('/').next().unwrap_or(spec.relative);
    let configs = load_root_configs(spec.root_resolved, spec.relative, spec.cwd, spec.extra_config)?;
    let nested_configs =
        read_nested_configs(spec.root_resolved, spec.relative, spec.cwd, spec.extra_config)?;
    let mut sorted_importers: Vec<&str> = spec.importers.iter().map(String::as_str).collect();
    sorted_importers.sort_unstable();
    let importer_bytes: Vec<(&str, Vec<u8>)> = sorted_importers
        .par_iter()
        .map(|&rel| std::fs::read(spec.root_resolved.join(rel)).map(|bytes| (rel, bytes)))
        .collect::<std::io::Result<Vec<_>>>()?;

    (0..spec.count)
        .into_par_iter()
        .map(|index| {
            let worker = spec.base.join(format!("worker-{index}"));
            write_single_worker(worker, spec, first, &configs, &importer_bytes, &nested_configs)
        })
        .collect()
}

/// Create `count` parallel worker overlay directories under `base`.
pub fn create_workers(
    base: &Path,
    root: &Path,
    relative: &str,
    original: &[u8],
    count: usize,
) -> std::io::Result<Vec<PathBuf>> {
    let root_resolved = resolve_path(root);
    let importers = importers_of(&root_resolved, relative);
    create_workers_with_extras(&WorkerOverlaySpec {
        base,
        root_resolved: &root_resolved,
        relative,
        original,
        count,
        importers: &importers,
        cwd: &root_resolved,
        extra_config: None,
    })
}

/// Map a real-tree `cwd` into the equivalent path inside `worker`.
pub fn mapped_cwd(worker: &Path, root: &Path, cwd: &Path) -> PathBuf {
    let resolved_root = resolve_path(root);
    let resolved_cwd = resolve_path(cwd);
    match resolved_cwd.strip_prefix(&resolved_root) {
        Ok(rel) => resolve_path(&worker.join(rel)),
        Err(_) => worker.to_path_buf(),
    }
}

struct RestoreGuard<'a> {
    destination: &'a Path,
    original: &'a [u8],
}

impl Drop for RestoreGuard<'_> {
    fn drop(&mut self) {
        let _ = std::fs::write(self.destination, self.original);
    }
}

/// Shared configuration for executing mutants across worker overlays.
pub struct MutantRunConfig<'a> {
    pub root: &'a Path,
    pub original: &'a [u8],
    pub command: &'a Command,
    pub cwd: &'a Path,
    pub timeout: f64,
    pub file_key: &'a str,
}

pub(crate) struct SiteRunOutcome {
    pub status: String,
    pub label: &'static str,
    pub seconds: f64,
}

/// Incremental persistence hook invoked by workers after each completed site.
pub trait CheckpointSink: Sync {
    fn record_outcome(&self, mutation_id: &str, status: &str);
}

pub(crate) struct FileExecutionRequest<'a> {
    pub root: &'a Path,
    pub source: &'a Path,
    pub file_key: &'a str,
    pub language: &'a str,
    pub original: &'a [u8],
    pub selected: &'a [Site],
    pub plan: &'a TestPlan,
    pub importers: &'a HashSet<String>,
    pub tiered_specs: Option<TieredSpecs>,
    pub full_graph: bool,
    pub timeout_policy: TimeoutPolicy,
    pub max_workers: Option<usize>,
    pub schemata_mode: SchemataMode,
    pub checkpoint: Option<&'a dyn CheckpointSink>,
}

#[derive(Debug)]
pub(crate) enum PlanExecutionOutcome {
    Completed {
        outcomes: HashMap<String, String>,
        killers: HashMap<String, String>,
    },
    BaselineFailed {
        command_display: String,
        output_tail: String,
    },
    TimeoutCapTooLow { message: String },
    OverlayError(std::io::Error),
}

pub(crate) fn prepare_site_mutation(
    directory: &Path,
    site: &Site,
    relative: &str,
    file_key: &str,
    original: &[u8],
) -> Option<PathBuf> {
    let slice_ok = original
        .get(site.start..site.end)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        == Some(site.original.as_str());
    if !slice_ok {
        eprintln!(
            "Skipped {}:{line} {desc}; source bytes moved",
            file_key,
            line = site.line,
            desc = site.description()
        );
        return None;
    }
    let destination = directory.join(relative);
    let mutated = apply_site_bytes(original, site.start, site.end, &site.mutant).ok()?;
    std::fs::write(&destination, &mutated).ok()?;
    Some(destination)
}

pub(crate) fn outcome_from_command(seconds: f64, timed_out: bool, code: i32) -> SiteRunOutcome {
    if timed_out {
        SiteRunOutcome {
            status: "timeout".to_string(),
            label: "TIMEOUT",
            seconds,
        }
    } else if code != 0 {
        SiteRunOutcome {
            status: "killed".to_string(),
            label: "KILLED",
            seconds,
        }
    } else {
        SiteRunOutcome {
            status: "survived".to_string(),
            label: "SURVIVED",
            seconds,
        }
    }
}

pub(crate) fn execute_site_impl<R: Runner>(
    directory: &Path,
    site: &Site,
    relative: &str,
    runner: &R,
    cfg: &MutantRunConfig<'_>,
    work_dir: &Path,
    restore_after: bool,
) -> SiteRunOutcome {
    let Some(destination) =
        prepare_site_mutation(directory, site, relative, cfg.file_key, cfg.original)
    else {
        return SiteRunOutcome {
            status: "survived".to_string(),
            label: "SKIPPED",
            seconds: 0.0,
        };
    };
    let _guard = restore_after.then(|| RestoreGuard {
        destination: &destination,
        original: cfg.original,
    });
    let result = runner.run(cfg.command, work_dir, Some(cfg.timeout));
    outcome_from_command(result.seconds, result.timed_out, result.code)
}

pub fn execute_site<R: Runner>(
    directory: &Path,
    site: &Site,
    relative: &str,
    runner: &R,
    cfg: &MutantRunConfig<'_>,
) -> String {
    let work_dir = mapped_cwd(directory, cfg.root, cfg.cwd);
    execute_site_impl(directory, site, relative, runner, cfg, &work_dir, true).status
}

pub(crate) fn prune_empty_run_parents(base: &Path) {
    if let Some(workers_dir) = base.parent()
        && std::fs::remove_dir(workers_dir).is_ok()
        && let Some(target_dir) = workers_dir.parent()
    {
        let _ = std::fs::remove_dir(target_dir);
    }
}

struct RunDirCleanup<'a>(Option<&'a Path>);

impl Drop for RunDirCleanup<'_> {
    fn drop(&mut self) {
        if let Some(base) = self.0 {
            let _ = delete_tree(base);
            prune_empty_run_parents(base);
        }
    }
}

pub(crate) struct ProgressTracker<'a> {
    file_key: &'a str,
    total: usize,
    started: Instant,
    pub(crate) completed: AtomicUsize,
    pub(crate) killed: AtomicUsize,
    pub(crate) survived: AtomicUsize,
    pub(crate) timeout: AtomicUsize,
    results: Mutex<Vec<(String, String)>>,
    checkpoint: Option<&'a dyn CheckpointSink>,
}

impl<'a> ProgressTracker<'a> {
    pub(crate) fn format_start(
        file_key: &str,
        total: usize,
        count: usize,
        baseline_seconds: Option<f64>,
        mode_tag: Option<&str>,
    ) -> String {
        let site_word = if total == 1 { "site" } else { "sites" };
        let worker_word = if count == 1 { "worker" } else { "workers" };
        match (baseline_seconds, mode_tag) {
            (Some(base_s), Some(tag)) => format!(
                "[mutator] START {file_key} ({total} {site_word}, {count} {worker_word}, baseline {base_s:.1}s, {tag})"
            ),
            (Some(base_s), None) => format!(
                "[mutator] START {file_key} ({total} {site_word}, {count} {worker_word}, baseline {base_s:.1}s)"
            ),
            (None, Some(tag)) => {
                format!("[mutator] START {file_key} ({total} {site_word}, {count} {worker_word}, {tag})")
            }
            (None, None) => {
                format!("[mutator] START {file_key} ({total} {site_word}, {count} {worker_word})")
            }
        }
    }

    pub(crate) fn new(
        file_key: &'a str,
        total: usize,
        count: usize,
        baseline_seconds: Option<f64>,
        mode_tag: Option<&str>,
        checkpoint: Option<&'a dyn CheckpointSink>,
    ) -> Self {
        eprintln!(
            "{}",
            Self::format_start(file_key, total, count, baseline_seconds, mode_tag)
        );
        Self {
            file_key,
            total,
            started: Instant::now(),
            completed: AtomicUsize::new(0),
            killed: AtomicUsize::new(0),
            survived: AtomicUsize::new(0),
            timeout: AtomicUsize::new(0),
            results: Mutex::new(Vec::with_capacity(total)),
            checkpoint,
        }
    }

    pub(crate) fn record_line(&self, site: &Site, outcome: SiteRunOutcome) -> String {
        match outcome.label {
            "KILLED" => {
                self.killed.fetch_add(1, Ordering::Relaxed);
            }
            "TIMEOUT" => {
                self.timeout.fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                self.survived.fetch_add(1, Ordering::Relaxed);
            }
        }
        let done = self.completed.fetch_add(1, Ordering::AcqRel) + 1;
        let line = format!(
            "[mutator] [{done}/{}] {:<8} {}:{} {} ({:.1}s)",
            self.total,
            outcome.label,
            self.file_key,
            site.line,
            site.description(),
            outcome.seconds,
        );
        {
            let mut out_guard = self.results.lock().expect("results lock");
            out_guard.push((site.mutation_id.clone(), outcome.status.clone()));
        }
        if let Some(sink) = self.checkpoint {
            sink.record_outcome(&site.mutation_id, &outcome.status);
        }
        line
    }

    pub(crate) fn record(&self, site: &Site, outcome: SiteRunOutcome) {
        eprintln!("{}", self.record_line(site, outcome));
    }

    pub(crate) fn finish_summary(&self, elapsed_s: f64) -> String {
        format!(
            "[mutator] DONE  {} (killed={}, survived={}, timeout={}, elapsed={:.1}s)",
            self.file_key,
            self.killed.load(Ordering::Relaxed),
            self.survived.load(Ordering::Relaxed),
            self.timeout.load(Ordering::Relaxed),
            elapsed_s,
        )
    }

    pub(crate) fn finish(self, outcomes: &mut HashMap<String, String>) {
        eprintln!(
            "{}",
            self.finish_summary(self.started.elapsed().as_secs_f64())
        );
        for (id, status) in self.results.into_inner().expect("results unwrap") {
            outcomes.insert(id, status);
        }
    }
}

pub(crate) struct SubprocessPoolArgs<'a> {
    pub source: &'a Path,
    pub sites: &'a [Site],
    pub max_workers: Option<usize>,
    pub cfg: &'a MutantRunConfig<'a>,
    pub importers: &'a HashSet<String>,
    pub baseline_seconds: Option<f64>,
    pub checkpoint: Option<&'a dyn CheckpointSink>,
    pub extra_config: Option<&'a str>,
}

pub(crate) fn run_subprocess_pool<R: Runner + Sync>(
    args: &SubprocessPoolArgs<'_>,
    runner: &R,
    outcomes: &mut HashMap<String, String>,
) -> std::io::Result<()> {
    if args.sites.is_empty() {
        return Ok(());
    }
    let root_resolved = resolve_path(args.cfg.root);
    let base = acquire_run_dir(&root_resolved)?;
    let mut cleanup = RunDirCleanup(Some(&base));

    let relative = relative_posix(args.source, &root_resolved)
        .ok_or_else(|| std::io::Error::other("source is outside project root"))?;
    let count = worker_count(args.sites.len(), args.max_workers);
    let directories = create_workers_with_extras(&WorkerOverlaySpec {
        base: &base,
        root_resolved: &root_resolved,
        relative: &relative,
        original: args.cfg.original,
        count,
        importers: args.importers,
        cwd: args.cfg.cwd,
        extra_config: args.extra_config,
    })?;

    let tracker = ProgressTracker::new(
        args.cfg.file_key,
        args.sites.len(),
        count,
        args.baseline_seconds,
        None,
        args.checkpoint,
    );
    let queue: Mutex<VecDeque<&Site>> = Mutex::new(args.sites.iter().collect());

    std::thread::scope(|scope| {
        for directory in &directories {
            let queue_ref = &queue;
            let tracker_ref = &tracker;
            let rel_ref = relative.as_str();
            let work_dir = mapped_cwd(directory, &root_resolved, args.cfg.cwd);
            let cfg = args.cfg;
            scope.spawn(move || {
                while let Some(site) = queue_ref.lock().expect("queue lock").pop_front() {
                    if runner.is_verbose() {
                        eprintln!("{}:{} {}", cfg.file_key, site.line, site.description());
                    }
                    let outcome =
                        execute_site_impl(directory, site, rel_ref, runner, cfg, &work_dir, false);
                    tracker_ref.record(site, outcome);
                }
            });
        }
    });

    tracker.finish(outcomes);
    cleanup.0 = None;
    delete_tree(&base)?;
    prune_empty_run_parents(&base);
    Ok(())
}

pub(crate) fn tail_lines(output: &str, count: usize) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join("\n")
}

pub(crate) fn resolve_subprocess_baseline<R: Runner>(
    baselines: &mut BaselineCache,
    key: BaselineKey,
    runner: &R,
    command: &Command,
    cwd: &Path,
) -> (bool, f64, String) {
    if let Some(entry) = baselines.get(&key) {
        return entry.clone();
    }
    let res = runner.run(command, cwd, None);
    let entry = if res.code == 0 {
        (true, res.seconds, String::new())
    } else {
        (false, res.seconds, tail_lines(&res.output, 20))
    };
    baselines.insert(key, entry.clone());
    entry
}

pub(crate) fn execute_subprocess_plan<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    command: &Command,
    cwd: &Path,
    extra_config: Option<&str>,
) -> PlanExecutionOutcome {
    let key = (
        crate::runner::command_key(command),
        cwd.to_string_lossy().into_owned(),
    );
    let (ok, seconds, tail) = resolve_subprocess_baseline(baselines, key, runner, command, cwd);
    if !ok {
        return PlanExecutionOutcome::BaselineFailed {
            command_display: display_command(command),
            output_tail: tail,
        };
    }
    let timeout = match req.timeout_policy.validate_against_baseline(seconds) {
        Ok(t) => t,
        Err(message) => return PlanExecutionOutcome::TimeoutCapTooLow { message },
    };
    let cfg = MutantRunConfig {
        root: req.root,
        original: req.original,
        command,
        cwd,
        timeout,
        file_key: req.file_key,
    };
    let mut outcomes = HashMap::new();
    let pool_args = SubprocessPoolArgs {
        source: req.source,
        sites: req.selected,
        max_workers: req.max_workers,
        cfg: &cfg,
        importers: req.importers,
        baseline_seconds: Some(seconds),
        checkpoint: req.checkpoint,
        extra_config,
    };
    match run_subprocess_pool(&pool_args, runner, &mut outcomes) {
        Ok(()) => PlanExecutionOutcome::Completed {
            outcomes,
            killers: HashMap::new(),
        },
        Err(err) => PlanExecutionOutcome::OverlayError(err),
    }
}
