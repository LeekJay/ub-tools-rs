//! Run mutants in symlink overlays, preserving binary bytes and cleaning up reliably.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use regex::Regex;
use ub_runtime::FileStamp;

use crate::cache::{CachedImports, ImportGraphCache};
use crate::engine::{BaselineCache, BaselineKey};
use crate::model::Site;
use crate::path_util::{relative_posix, resolve_path, to_posix};
use crate::runner::{Command, Runner, TestPlan, TimeoutPolicy, display_command};
use crate::vitest::{FilterSource, SpawnOutcome, VitestConfig, VitestRunOutcome, VitestWorker};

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

const JS_EXTENSIONS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".vue",
];

static SPECIFIER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:from|import|require)\s*\(?\s*['"](\.[^'"]*)['"]"#).expect("valid regex")
});

/// Replace UTF-8 byte slice `start..end` in `source` with `mutant`.
pub fn apply_site(source: &str, start: usize, end: usize, mutant: &str) -> Result<String, String> {
    let data = source.as_bytes();
    if start > end || end > data.len() {
        return Err(format!(
            "byte span {start}..{end} out of range {}",
            data.len()
        ));
    }
    let mut updated = Vec::with_capacity(data.len() - (end - start) + mutant.len());
    updated.extend_from_slice(&data[..start]);
    updated.extend_from_slice(mutant.as_bytes());
    updated.extend_from_slice(&data[end..]);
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

fn worker_count_for(site_count: usize, processors: usize, requested: Option<usize>) -> usize {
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

fn acquire_run_dir(root: &Path) -> std::io::Result<PathBuf> {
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

fn remove_link_entry(path: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
            let res = if (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                std::fs::remove_dir(path)
            } else {
                std::fs::remove_file(path)
            };
            return match res {
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                other => other,
            };
        }
        #[cfg(not(windows))]
        {
            return match std::fs::remove_file(path) {
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                other => other,
            };
        }
    }
    if meta.is_dir() {
        std::fs::remove_dir(path)
    } else {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            other => other,
        }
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
        match delete_once(path) {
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

fn delete_once_seq(path: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return remove_link_entry(path);
    }
    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            delete_once_seq(&entry.path())?;
        }
        return std::fs::remove_dir(path);
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn delete_once(path: &Path) -> std::io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        return remove_link_entry(path);
    }
    if meta.is_dir() {
        let entries: Vec<PathBuf> = std::fs::read_dir(path)?
            .map(|entry| entry.map(|item| item.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        if entries.len() > 1 {
            entries.par_iter().try_for_each(|p| delete_once_seq(p))?;
        } else {
            for child in &entries {
                delete_once_seq(child)?;
            }
        }
        return std::fs::remove_dir(path);
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn read_configs(root: &Path, relative: &str) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    let mut configs = Vec::new();
    let mut seen = HashSet::new();
    for &name in CONFIGS.iter().chain(crate::vitest::CONFIG_FILES.iter()) {
        if LOCKFILES.contains(&name) || name == relative || !seen.insert(name) {
            continue;
        }
        let source = root.join(name);
        if !source.is_file() {
            continue;
        }
        configs.push((name.to_string(), std::fs::read(&source)?));
    }
    Ok(configs)
}

fn resolve_extra_config_rel(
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

fn read_nested_configs(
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
        let child = entry.path();
        let destination = worker_dir.join(&child_name);
        if destination.exists() || std::fs::symlink_metadata(&destination).is_ok() {
            continue;
        }
        if is_xcode_bundle(&child) {
            copy_bundle(&child, &destination)?;
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            symlink(&destination, &child)?;
        } else {
            create_os_symlink(&destination, &child, ft.is_dir())?;
        }
    }
    Ok(())
}

fn specifiers(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for cap in SPECIFIER_RE.captures_iter(text) {
        let raw = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let stripped = raw.split('?').next().unwrap_or(raw);
        let stripped = stripped.split('#').next().unwrap_or(stripped);
        if stripped.starts_with('.') {
            found.push(stripped.to_string());
        }
    }
    found
}

fn has_js_extension(path: &Path) -> bool {
    let text = path.to_string_lossy();
    JS_EXTENSIONS.iter().any(|ext| text.ends_with(ext))
}

fn strip_js_extension_str(path: &str) -> &str {
    for ext in JS_EXTENSIONS {
        if let Some(stem) = path.strip_suffix(ext) {
            return stem;
        }
    }
    path
}

fn lookup_key(rel: &str) -> String {
    #[cfg(windows)]
    {
        rel.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        rel.to_string()
    }
}

fn resolve_relative_posix(parent_rel: &str, spec: &str) -> Option<String> {
    let mut parts: Vec<&str> = if parent_rel.is_empty() {
        Vec::new()
    } else {
        parent_rel.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in spec.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn collect_js_sources_fast(root_resolved: &Path) -> Vec<(PathBuf, String)> {
    fn push_if_under(path: PathBuf, root_resolved: &Path, out: &mut Vec<(PathBuf, String)>) {
        if let Some(rel) = path.strip_prefix(root_resolved).ok().map(to_posix) {
            out.push((path, rel));
        }
    }
    fn walk(dir: &Path, root_resolved: &Path, in_symlink: bool, out: &mut Vec<(PathBuf, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if ft.is_dir() {
                if !is_skip_link(&name_str) && name_str != "node_modules" {
                    walk(&path, root_resolved, in_symlink, out);
                }
            } else if ft.is_symlink() {
                if path.is_dir() {
                    if !is_skip_link(&name_str) && name_str != "node_modules" {
                        walk(&path, root_resolved, true, out);
                    }
                } else if path.is_file() && has_js_extension(&path) {
                    push_if_under(resolve_path(&path), root_resolved, out);
                }
            } else if ft.is_file() && has_js_extension(&path) {
                let target = if in_symlink {
                    resolve_path(&path)
                } else {
                    path
                };
                push_if_under(target, root_resolved, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root_resolved, root_resolved, false, &mut out);
    out
}

fn extract_specifiers(text: &str) -> Vec<String> {
    if !text.contains("import") && !text.contains("from") && !text.contains("require") {
        return Vec::new();
    }
    specifiers(text)
}

fn resolve_specifiers(
    source_rel: &str,
    specs: &[String],
    known: &HashMap<String, String>,
) -> HashSet<String> {
    if specs.is_empty() {
        return HashSet::new();
    }
    let parent_rel = match source_rel.rsplit_once('/') {
        Some((dir, _)) => dir,
        None => "",
    };
    let mut found = HashSet::new();
    for spec in specs {
        let Some(norm) = resolve_relative_posix(parent_rel, spec) else {
            continue;
        };
        if !norm.is_empty()
            && let Some(canonical) = known.get(&lookup_key(&norm))
        {
            found.insert(canonical.clone());
        }
        let stem = strip_js_extension_str(&norm);
        if !stem.is_empty() {
            for ext in JS_EXTENSIONS {
                let cand = format!("{stem}{ext}");
                if let Some(canonical) = known.get(&lookup_key(&cand)) {
                    found.insert(canonical.clone());
                }
            }
        }
        for ext in JS_EXTENSIONS {
            let cand = if stem.is_empty() {
                format!("index{ext}")
            } else {
                format!("{stem}/index{ext}")
            };
            if let Some(canonical) = known.get(&lookup_key(&cand)) {
                found.insert(canonical.clone());
            }
        }
    }
    found
}

/// Reusable in-memory reverse dependency graph for JS/TS relative imports.
#[derive(Debug, Default, Clone)]
pub struct ImportGraph {
    canonical: HashMap<String, String>,
    reverse: HashMap<String, Vec<String>>,
}

struct ParsedImportSource {
    rel: String,
    stamp: Option<FileStamp>,
    specifiers: Option<Vec<String>>,
    imported: HashSet<String>,
    was_miss: bool,
}

impl ImportGraph {
    /// Build a reverse-import graph across all JS/TS modules under `root` in parallel.
    pub fn build(root: &Path) -> Self {
        Self::build_with_cache(root, false)
    }

    /// Build a reverse-import graph using the per-repository `UBC1` specifier cache when `use_cache` is true.
    pub fn build_with_cache(root: &Path, use_cache: bool) -> Self {
        let root_resolved = resolve_path(root);
        let cache_path = use_cache.then(|| ImportGraphCache::repo_path(&root_resolved));
        Self::build_with_cache_path(&root_resolved, cache_path.as_deref())
    }

    /// Build a reverse-import graph backed by an explicit optional cache path.
    pub fn build_with_cache_path(root: &Path, cache_path: Option<&Path>) -> Self {
        let root_resolved = resolve_path(root);
        let sources = collect_js_sources_fast(&root_resolved);
        let mut canonical = HashMap::with_capacity(sources.len());
        for (_, rel) in &sources {
            canonical.insert(lookup_key(rel), rel.clone());
        }

        let prior = cache_path.map(ImportGraphCache::load_from);
        let parsed: Vec<ParsedImportSource> = sources
            .par_iter()
            .filter_map(|(path, rel)| {
                let stamp = if prior.is_some() {
                    FileStamp::from_paths(path, 0, 0)
                } else {
                    None
                };
                if let (Some(cache), Some(st)) = (prior.as_ref(), stamp)
                    && let Some(cached_specs) = cache.get(rel, st)
                {
                    let imported = resolve_specifiers(rel, cached_specs, &canonical);
                    return Some(ParsedImportSource {
                        rel: rel.clone(),
                        stamp: Some(st),
                        specifiers: None,
                        imported,
                        was_miss: false,
                    });
                }
                let text = std::fs::read_to_string(path).ok()?;
                let specs = extract_specifiers(&text);
                let imported = resolve_specifiers(rel, &specs, &canonical);
                Some(ParsedImportSource {
                    rel: rel.clone(),
                    stamp,
                    specifiers: if prior.is_some() { Some(specs) } else { None },
                    imported,
                    was_miss: true,
                })
            })
            .collect();

        let mut reverse: HashMap<String, Vec<String>> = HashMap::new();
        let any_miss = parsed.iter().any(|item| item.was_miss);
        let active_cacheable = parsed.iter().filter(|item| item.stamp.is_some()).count();

        if let (Some(path), Some(mut cache)) = (cache_path, prior)
            && (any_miss || cache.len() != active_cacheable)
        {
            let mut next_entries = HashMap::with_capacity(active_cacheable);
            for item in parsed {
                for target in item.imported {
                    reverse.entry(target).or_default().push(item.rel.clone());
                }
                if let Some(st) = item.stamp {
                    if let Some(specs) = item.specifiers {
                        next_entries.insert(
                            item.rel,
                            CachedImports {
                                stamp: st,
                                specifiers: specs,
                            },
                        );
                    } else if let Some(existing) = cache.remove(&item.rel) {
                        next_entries.insert(item.rel, existing);
                    }
                }
            }
            ImportGraphCache::from_entries(next_entries).save_to(path);
        } else {
            for item in parsed {
                for target in item.imported {
                    reverse.entry(target).or_default().push(item.rel.clone());
                }
            }
        }

        Self { canonical, reverse }
    }

    /// Return relative POSIX paths of all JS/TS modules that transitively import `relative`.
    pub fn importers_of(&self, relative: &str) -> HashSet<String> {
        let normalized = relative.replace('\\', "/");
        let trimmed = normalized.strip_prefix("./").unwrap_or(&normalized);
        if !has_js_extension(Path::new(trimmed)) {
            return HashSet::new();
        }
        let target = self
            .canonical
            .get(&lookup_key(trimmed))
            .map(String::as_str)
            .unwrap_or(trimmed);

        let mut found: HashSet<String> = HashSet::new();
        let mut pending: Vec<&str> = vec![target];
        while let Some(current) = pending.pop() {
            let Some(importers) = self.reverse.get(current) else {
                continue;
            };
            for importer in importers {
                if importer == target || found.contains(importer.as_str()) {
                    continue;
                }
                found.insert(importer.clone());
                pending.push(importer.as_str());
            }
        }
        found
    }
}

/// Per-run worker state caching the repository's `ImportGraph` and persistent runner fallback state.
#[derive(Debug, Default)]
pub struct WorkerContext {
    cached: Option<(PathBuf, ImportGraph)>,
    disabled_persistent_cwds: HashSet<PathBuf>,
    use_cache: bool,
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

    pub(crate) fn is_persistent_disabled(&self, cwd: &Path) -> bool {
        self.disabled_persistent_cwds.contains(&resolve_path(cwd))
    }

    pub(crate) fn disable_persistent(&mut self, cwd: PathBuf) {
        self.disabled_persistent_cwds.insert(resolve_path(&cwd));
    }

    /// Look up transitive JS/TS importers for `relative` under `root`, caching the graph per root.
    pub fn importers_of(&mut self, root: &Path, relative: &str) -> HashSet<String> {
        if !has_js_extension(Path::new(relative)) {
            return HashSet::new();
        }
        let root_resolved = if self.cached.as_ref().is_some_and(|(r, _)| r == root) {
            root.to_path_buf()
        } else {
            resolve_path(root)
        };
        let needs_build = !self
            .cached
            .as_ref()
            .is_some_and(|(r, _)| r == &root_resolved);
        if needs_build {
            let graph = ImportGraph::build_with_cache(&root_resolved, self.use_cache);
            self.cached = Some((root_resolved, graph));
        }
        self.cached
            .as_ref()
            .map(|(_, graph)| graph.importers_of(relative))
            .unwrap_or_default()
    }
}

/// Relative POSIX paths of JS/TS modules that reach `relative` via relative imports.
pub fn importers_of(root: &Path, relative: &str) -> HashSet<String> {
    if !has_js_extension(Path::new(relative)) {
        return HashSet::new();
    }
    ImportGraph::build(root).importers_of(relative)
}

fn expand_directory(link: &Path, real_dir: &Path) -> std::io::Result<()> {
    if !real_dir.is_dir() {
        return Ok(());
    }
    remove_link_entry(link)?;
    std::fs::create_dir_all(link)?;
    for entry in std::fs::read_dir(real_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if is_skip_link(&name.to_string_lossy()) {
            continue;
        }
        let child = entry.path();
        let dest = link.join(name);
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            symlink(&dest, &child)?;
        } else {
            create_os_symlink(&dest, &child, ft.is_dir())?;
        }
    }
    Ok(())
}

fn write_importer(worker: &Path, relative: &str, bytes: &[u8], root: &Path) -> std::io::Result<()> {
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

    let destination = worker.join(relative);
    let dest_is_sym = std::fs::symlink_metadata(&destination)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if dest_is_sym {
        remove_link_entry(&destination)?;
    } else if destination.exists() {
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

struct WorkerOverlaySpec<'a> {
    base: &'a Path,
    root_resolved: &'a Path,
    relative: &'a str,
    original: &'a [u8],
    count: usize,
    importers: &'a HashSet<String>,
    cwd: &'a Path,
    extra_config: Option<&'a str>,
}

fn write_single_worker(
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
        write_importer(&worker, importer, bytes, spec.root_resolved)?;
    }
    for (nested_rel, bytes) in nested_configs {
        write_importer(&worker, nested_rel, bytes, spec.root_resolved)?;
    }
    Ok(worker)
}

fn create_workers_with_extras(spec: &WorkerOverlaySpec<'_>) -> std::io::Result<Vec<PathBuf>> {
    let first = spec.relative.split('/').next().unwrap_or(spec.relative);
    let mut configs = read_configs(spec.root_resolved, spec.relative)?;
    let nested_configs = read_nested_configs(spec.root_resolved, spec.relative, spec.cwd, spec.extra_config)?;
    if let Some((rel, abs)) = spec
        .extra_config
        .and_then(|p| resolve_extra_config_rel(spec.root_resolved, spec.cwd, spec.relative, p))
        && !rel.contains('/')
        && !configs.iter().any(|(name, _)| name == &rel)
    {
        configs.push((rel, std::fs::read(&abs)?));
    }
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

fn create_workers_with_importers(
    base: &Path,
    root_resolved: &Path,
    relative: &str,
    original: &[u8],
    count: usize,
    importers: &HashSet<String>,
) -> std::io::Result<Vec<PathBuf>> {
    create_workers_with_extras(&WorkerOverlaySpec {
        base,
        root_resolved,
        relative,
        original,
        count,
        importers,
        cwd: root_resolved,
        extra_config: None,
    })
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
    create_workers_with_importers(base, &root_resolved, relative, original, count, &importers)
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

struct SiteRunOutcome {
    status: String,
    label: &'static str,
    seconds: f64,
}

/// Incremental persistence hook invoked by workers after each completed site.
pub trait CheckpointSink: Sync {
    fn record_outcome(&self, mutation_id: &str, status: &str);
}

pub(crate) struct FileExecutionRequest<'a> {
    pub root: &'a Path,
    pub source: &'a Path,
    pub file_key: &'a str,
    pub original: &'a [u8],
    pub selected: &'a [Site],
    pub plan: &'a TestPlan,
    pub importers: &'a HashSet<String>,
    pub timeout_policy: TimeoutPolicy,
    pub max_workers: Option<usize>,
    pub checkpoint: Option<&'a dyn CheckpointSink>,
}

#[derive(Debug)]
pub(crate) enum PlanExecutionOutcome {
    Completed { outcomes: HashMap<String, String> },
    BaselineFailed {
        command_display: String,
        output_tail: String,
    },
    OverlayError(std::io::Error),
}

fn prepare_site_mutation(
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

fn outcome_from_command(seconds: f64, timed_out: bool, code: i32) -> SiteRunOutcome {
    if timed_out {
        SiteRunOutcome {
            status: "killed".to_string(),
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

fn execute_site_impl<R: Runner>(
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

fn prune_empty_run_parents(base: &Path) {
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

struct ProgressTracker<'a> {
    file_key: &'a str,
    total: usize,
    started: Instant,
    completed: AtomicUsize,
    killed: AtomicUsize,
    survived: AtomicUsize,
    timeout: AtomicUsize,
    results: Mutex<Vec<(String, String)>>,
    checkpoint: Option<&'a dyn CheckpointSink>,
}

impl<'a> ProgressTracker<'a> {
    fn format_start(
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

    fn new(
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

    fn record_line(&self, site: &Site, outcome: SiteRunOutcome) -> String {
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

    fn record(&self, site: &Site, outcome: SiteRunOutcome) {
        eprintln!("{}", self.record_line(site, outcome));
    }

    fn finish_summary(&self, elapsed_s: f64) -> String {
        format!(
            "[mutator] DONE  {} (killed={}, survived={}, timeout={}, elapsed={:.1}s)",
            self.file_key,
            self.killed.load(Ordering::Relaxed),
            self.survived.load(Ordering::Relaxed),
            self.timeout.load(Ordering::Relaxed),
            elapsed_s,
        )
    }

    fn finish(self, outcomes: &mut HashMap<String, String>) {
        eprintln!("{}", self.finish_summary(self.started.elapsed().as_secs_f64()));
        for (id, status) in self.results.into_inner().expect("results unwrap") {
            outcomes.insert(id, status);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_subprocess_pool<R: Runner + Sync>(
    source: &Path,
    sites: &[Site],
    max_workers: Option<usize>,
    runner: &R,
    cfg: &MutantRunConfig<'_>,
    outcomes: &mut HashMap<String, String>,
    importers: &HashSet<String>,
    baseline_seconds: Option<f64>,
    checkpoint: Option<&dyn CheckpointSink>,
    extra_config: Option<&str>,
) -> std::io::Result<()> {
    if sites.is_empty() {
        return Ok(());
    }
    let root_resolved = resolve_path(cfg.root);
    let base = acquire_run_dir(&root_resolved)?;
    let mut cleanup = RunDirCleanup(Some(&base));

    let relative = relative_posix(source, &root_resolved)
        .ok_or_else(|| std::io::Error::other("source is outside project root"))?;
    let count = worker_count(sites.len(), max_workers);
    let directories = create_workers_with_extras(&WorkerOverlaySpec {
        base: &base,
        root_resolved: &root_resolved,
        relative: &relative,
        original: cfg.original,
        count,
        importers,
        cwd: cfg.cwd,
        extra_config,
    })?;

    let tracker = ProgressTracker::new(
        cfg.file_key,
        sites.len(),
        count,
        baseline_seconds,
        None,
        checkpoint,
    );
    let queue: Mutex<VecDeque<&Site>> = Mutex::new(sites.iter().collect());

    std::thread::scope(|scope| {
        for directory in &directories {
            let queue_ref = &queue;
            let tracker_ref = &tracker;
            let rel_ref = relative.as_str();
            let work_dir = mapped_cwd(directory, &root_resolved, cfg.cwd);
            scope.spawn(move || {
                loop {
                    let next_site = {
                        let mut guard = queue_ref.lock().expect("queue lock");
                        guard.pop_front()
                    };
                    let Some(site) = next_site else {
                        break;
                    };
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

/// Mutate `sites` in parallel overlays of `root`, reusing `ctx`'s cached import graph across files.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_mutants_with_context<R: Runner + Sync>(
    source: &Path,
    sites: &[Site],
    max_workers: Option<usize>,
    runner: &R,
    cfg: &MutantRunConfig<'_>,
    outcomes: &mut HashMap<String, String>,
    ctx: &mut WorkerContext,
    baseline_seconds: Option<f64>,
) -> std::io::Result<()> {
    if sites.is_empty() {
        return Ok(());
    }
    let root_resolved = resolve_path(cfg.root);
    let relative = relative_posix(source, &root_resolved)
        .ok_or_else(|| std::io::Error::other("source is outside project root"))?;
    let importers = ctx.importers_of(&root_resolved, &relative);
    run_subprocess_pool(
        source,
        sites,
        max_workers,
        runner,
        cfg,
        outcomes,
        &importers,
        baseline_seconds,
        None,
        None,
    )
}

fn tail_lines(output: &str, count: usize) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join("\n")
}

fn resolve_subprocess_baseline<R: Runner>(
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

fn execute_subprocess_plan<R: Runner + Sync>(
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
    let timeout = req.timeout_policy.compute_mutant(seconds);
    let cfg = MutantRunConfig {
        root: req.root,
        original: req.original,
        command,
        cwd,
        timeout,
        file_key: req.file_key,
    };
    let mut outcomes = HashMap::new();
    match run_subprocess_pool(
        req.source,
        req.selected,
        req.max_workers,
        runner,
        &cfg,
        &mut outcomes,
        req.importers,
        Some(seconds),
        req.checkpoint,
        extra_config,
    ) {
        Ok(()) => PlanExecutionOutcome::Completed { outcomes },
        Err(err) => PlanExecutionOutcome::OverlayError(err),
    }
}

enum BaselineProbe {
    Ready {
        worker: Option<Box<VitestWorker>>,
        seconds: f64,
        config: Box<VitestConfig>,
        fallback: Command,
    },
    TestFailed {
        command_display: String,
        output_tail: String,
    },
    FallbackToSubprocess {
        reason: String,
        record_cwd_disable: bool,
        fallback: Command,
    },
}

#[allow(clippy::too_many_arguments)]
fn can_widen_filter(source: FilterSource) -> bool {
    matches!(source, FilterSource::ImportGraph | FilterSource::RelatedFallback)
}

fn handle_probe_no_specs(
    mut worker: VitestWorker,
    active_config: &mut VitestConfig,
    active_fallback: &mut Command,
    unfiltered_fallback: &Command,
    boot_timeout: f64,
) -> Result<VitestWorker, BaselineProbe> {
    if !can_widen_filter(active_config.filter_source) {
        worker.close();
        return Err(BaselineProbe::FallbackToSubprocess {
            reason: "explicit filter matched 0 specs".into(),
            record_cwd_disable: false,
            fallback: active_fallback.clone(),
        });
    }
    match worker.widen_to_unfiltered(boot_timeout) {
        Ok(()) => {
            active_config.test_filters.clear();
            active_config.filter_source = FilterSource::Unfiltered;
            active_config.related_source = None;
            *active_fallback = unfiltered_fallback.clone();
            Ok(worker)
        }
        Err(err) => {
            worker.close();
            Err(BaselineProbe::FallbackToSubprocess {
                reason: err.to_string(),
                record_cwd_disable: true,
                fallback: unfiltered_fallback.clone(),
            })
        }
    }
}

enum BaselineDisposition {
    ReadyWithWorker {
        seconds: f64,
        config: Box<VitestConfig>,
        fallback: Command,
    },
    CloseAndReturn(BaselineProbe),
    ReturnWithoutClose(BaselineProbe),
}

fn classify_baseline_outcome(
    outcome: Result<VitestRunOutcome, crate::vitest::VitestDriverError>,
    baseline_key: BaselineKey,
    active_config: VitestConfig,
    active_fallback: Command,
    baselines: &mut BaselineCache,
) -> BaselineDisposition {
    match outcome {
        Ok(VitestRunOutcome::Completed { passed: true, seconds, .. }) => {
            baselines.insert(baseline_key, (true, seconds, String::new()));
            BaselineDisposition::ReadyWithWorker {
                seconds,
                config: Box::new(active_config),
                fallback: active_fallback,
            }
        }
        Ok(VitestRunOutcome::Completed { passed: false, failed_tests, seconds, output_tail, .. })
            if failed_tests > 0 =>
        {
            baselines.insert(baseline_key, (false, seconds, output_tail.clone()));
            BaselineDisposition::CloseAndReturn(BaselineProbe::TestFailed {
                command_display: display_command(&active_fallback),
                output_tail,
            })
        }
        Ok(VitestRunOutcome::Completed { output_tail, .. }) => {
            let reason = if output_tail.is_empty() {
                "Vitest baseline crashed with 0 test failures".into()
            } else {
                tail_lines(&output_tail, 3)
            };
            BaselineDisposition::CloseAndReturn(BaselineProbe::FallbackToSubprocess {
                reason,
                record_cwd_disable: true,
                fallback: active_fallback,
            })
        }
        Ok(VitestRunOutcome::TimedOut { seconds }) => {
            BaselineDisposition::ReturnWithoutClose(BaselineProbe::FallbackToSubprocess {
                reason: format!("Vitest baseline timed out after {seconds:.1}s"),
                record_cwd_disable: false,
                fallback: active_fallback,
            })
        }
        Err(err) => BaselineDisposition::CloseAndReturn(BaselineProbe::FallbackToSubprocess {
            reason: err.to_string(),
            record_cwd_disable: true,
            fallback: active_fallback,
        }),
    }
}

fn classify_baseline_run(
    worker: VitestWorker,
    outcome: Result<VitestRunOutcome, crate::vitest::VitestDriverError>,
    baseline_key: BaselineKey,
    active_config: VitestConfig,
    active_fallback: Command,
    baselines: &mut BaselineCache,
) -> BaselineProbe {
    match classify_baseline_outcome(outcome, baseline_key, active_config, active_fallback, baselines) {
        BaselineDisposition::ReadyWithWorker { seconds, config, fallback } => BaselineProbe::Ready {
            worker: Some(Box::new(worker)),
            seconds,
            config,
            fallback,
        },
        BaselineDisposition::CloseAndReturn(probe) => {
            worker.close();
            probe
        }
        BaselineDisposition::ReturnWithoutClose(probe) => probe,
    }
}

#[allow(clippy::too_many_arguments)]
fn probe_vitest_baseline(
    driver_path: &Path,
    worker_root: &Path,
    work_dir: &Path,
    baseline_key: BaselineKey,
    initial_config: &VitestConfig,
    initial_fallback: &Command,
    unfiltered_fallback: &Command,
    boot_timeout: f64,
    verbose: bool,
    baselines: &mut BaselineCache,
) -> BaselineProbe {
    if let Some((ok, seconds, tail)) = baselines.get(&baseline_key) {
        return if !*ok {
            BaselineProbe::TestFailed {
                command_display: display_command(initial_fallback),
                output_tail: tail.clone(),
            }
        } else {
            BaselineProbe::Ready {
                worker: None,
                seconds: *seconds,
                config: Box::new(initial_config.clone()),
                fallback: initial_fallback.clone(),
            }
        };
    }

    let mut active_config = initial_config.clone();
    let mut active_fallback = initial_fallback.clone();
    let mut worker = match VitestWorker::spawn(
        driver_path,
        worker_root,
        work_dir,
        &active_config,
        boot_timeout,
        verbose,
    ) {
        Ok(SpawnOutcome::Ready(w)) => w,
        Ok(SpawnOutcome::NoSpecs(w)) => match handle_probe_no_specs(
            w,
            &mut active_config,
            &mut active_fallback,
            unfiltered_fallback,
            boot_timeout,
        ) {
            Ok(widened) => widened,
            Err(early) => return early,
        },
        Err(err) => {
            return BaselineProbe::FallbackToSubprocess {
                reason: err.to_string(),
                record_cwd_disable: true,
                fallback: active_fallback,
            };
        }
    };

    let outcome = worker.run_baseline(None);
    classify_baseline_run(
        worker,
        outcome,
        baseline_key,
        active_config,
        active_fallback,
        baselines,
    )
}

struct PersistentSlot {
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
    restarts: usize,
    fallen_back: bool,
}

impl PersistentSlot {
    const MAX_CRASH_RESTARTS: usize = 2;

    fn widen_after_no_specs(&mut self, mut worker: VitestWorker) -> Result<VitestWorker, String> {
        if can_widen_filter(self.config.filter_source)
            && worker.widen_to_unfiltered(self.boot_timeout).is_ok()
        {
            self.config.test_filters.clear();
            self.config.filter_source = FilterSource::Unfiltered;
            self.config.related_source = None;
            self.fallback = self.unfiltered_fallback.clone();
            Ok(worker)
        } else {
            worker.close();
            Err("matched 0 specs in worker".into())
        }
    }

    fn spawn_worker_with_widen(&mut self) -> Result<VitestWorker, String> {
        match VitestWorker::spawn(
            &self.driver_path,
            &self.worker_root,
            &self.work_dir,
            &self.config,
            self.boot_timeout,
            self.verbose,
        ) {
            Ok(SpawnOutcome::Ready(w)) => Ok(w),
            Ok(SpawnOutcome::NoSpecs(w)) => self.widen_after_no_specs(w),
            Err(err) => Err(err.to_string()),
        }
    }

    fn ensure_worker(&mut self) -> Result<&mut VitestWorker, String> {
        if self.worker.is_none() {
            let w = self.spawn_worker_with_widen()?;
            self.worker = Some(w);
        }
        self.worker.as_mut().ok_or_else(|| "missing worker".to_string())
    }

    fn handle_mutant_run_result(
        &mut self,
        res: Result<VitestRunOutcome, crate::vitest::VitestDriverError>,
    ) -> Option<SiteRunOutcome> {
        match res {
            Ok(VitestRunOutcome::Completed { passed, seconds, dirty, .. }) => {
                if dirty && let Some(w) = self.worker.take() {
                    w.close();
                }
                let (status, label) = if passed { ("survived", "SURVIVED") } else { ("killed", "KILLED") };
                Some(SiteRunOutcome { status: status.into(), label, seconds })
            }
            Ok(VitestRunOutcome::TimedOut { seconds }) => {
                self.worker = None;
                Some(SiteRunOutcome { status: "killed".into(), label: "TIMEOUT", seconds })
            }
            Err(err) => {
                self.worker = None;
                self.restarts += 1;
                if self.restarts > Self::MAX_CRASH_RESTARTS {
                    self.fallen_back = true;
                    eprintln!("[mutator] WARN: persistent Vitest crashed repeatedly ({err}); worker falling back to subprocess.");
                }
                None
            }
        }
    }

    fn run_persistent_attempt(
        &mut self,
        relative: &str,
        destination: &Path,
    ) -> Option<SiteRunOutcome> {
        let mutant_timeout = self.mutant_timeout;
        let worker = match self.ensure_worker() {
            Ok(w) => w,
            Err(reason) => {
                self.fallen_back = true;
                eprintln!("[mutator] WARN: persistent Vitest worker failed ({reason}); falling back to subprocess.");
                return None;
            }
        };
        let res = worker.run_mutant(relative, destination, mutant_timeout);
        self.handle_mutant_run_result(res)
    }

    fn run_site<R: Runner>(
        &mut self,
        runner: &R,
        site: &Site,
        relative: &str,
        file_key: &str,
        original: &[u8],
    ) -> SiteRunOutcome {
        let Some(destination) =
            prepare_site_mutation(&self.worker_root, site, relative, file_key, original)
        else {
            return SiteRunOutcome {
                status: "survived".to_string(),
                label: "SKIPPED",
                seconds: 0.0,
            };
        };

        if !self.fallen_back
            && let Some(outcome) = self.run_persistent_attempt(relative, &destination)
        {
            return outcome;
        }
        let res = runner.run(&self.fallback, &self.work_dir, Some(self.mutant_timeout));
        outcome_from_command(res.seconds, res.timed_out, res.code)
    }

    fn close(mut self) {
        if let Some(w) = self.worker.take() {
            w.close();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_persistent_worker_threads<R: Runner + Sync>(
    directories: &[PathBuf],
    driver_path: &Path,
    root_resolved: &Path,
    cwd: &Path,
    relative: &str,
    req: &FileExecutionRequest<'_>,
    runner: &R,
    active_config: &VitestConfig,
    active_fallback: &Command,
    unfiltered_fallback: &Command,
    boot_timeout: f64,
    mutant_timeout: f64,
    mut prebooted: Option<Box<VitestWorker>>,
    tracker: &ProgressTracker<'_>,
) {
    let queue: Mutex<VecDeque<&Site>> = Mutex::new(req.selected.iter().collect());
    let mut slots: Vec<PersistentSlot> = directories
        .iter()
        .enumerate()
        .map(|(idx, directory)| PersistentSlot {
            driver_path: driver_path.to_path_buf(),
            worker_root: directory.clone(),
            work_dir: mapped_cwd(directory, root_resolved, cwd),
            config: active_config.clone(),
            fallback: active_fallback.clone(),
            unfiltered_fallback: unfiltered_fallback.clone(),
            boot_timeout,
            mutant_timeout,
            verbose: runner.is_verbose(),
            worker: if idx == 0 { prebooted.take().map(|w| *w) } else { None },
            restarts: 0,
            fallen_back: false,
        })
        .collect();

    std::thread::scope(|scope| {
        for slot in &mut slots {
            let queue_ref = &queue;
            scope.spawn(move || {
                loop {
                    let Some(site) = queue_ref.lock().expect("queue lock").pop_front() else {
                        break;
                    };
                    if runner.is_verbose() {
                        eprintln!("{}:{} {}", req.file_key, site.line, site.description());
                    }
                    let outcome = slot.run_site(runner, site, relative, req.file_key, req.original);
                    tracker.record(site, outcome);
                }
            });
        }
    });
    for slot in slots {
        slot.close();
    }
}

struct PreparedPersistentWorkspace {
    root_resolved: PathBuf,
    relative: String,
    base: PathBuf,
    directories: Vec<PathBuf>,
    driver_path: PathBuf,
    count: usize,
}

fn prepare_persistent_workspace(
    req: &FileExecutionRequest<'_>,
    cwd: &Path,
    extra_config: Option<&str>,
) -> Result<PreparedPersistentWorkspace, PlanExecutionOutcome> {
    let root_resolved = resolve_path(req.root);
    let Some(relative) = relative_posix(req.source, &root_resolved) else {
        return Err(PlanExecutionOutcome::OverlayError(std::io::Error::other(
            "source is outside project root",
        )));
    };
    let base = acquire_run_dir(&root_resolved).map_err(PlanExecutionOutcome::OverlayError)?;
    let count = worker_count(req.selected.len(), req.max_workers);
    let spec = WorkerOverlaySpec {
        base: &base,
        root_resolved: &root_resolved,
        relative: &relative,
        original: req.original,
        count,
        importers: req.importers,
        cwd,
        extra_config,
    };
    let directories = match create_workers_with_extras(&spec) {
        Ok(dirs) => dirs,
        Err(err) => {
            let _ = delete_tree(&base);
            prune_empty_run_parents(&base);
            return Err(PlanExecutionOutcome::OverlayError(err));
        }
    };
    let driver_path = match crate::vitest::write_driver_script(&base) {
        Ok(p) => p,
        Err(err) => {
            let _ = delete_tree(&base);
            prune_empty_run_parents(&base);
            return Err(PlanExecutionOutcome::OverlayError(err));
        }
    };
    Ok(PreparedPersistentWorkspace {
        root_resolved,
        relative,
        base,
        directories,
        driver_path,
        count,
    })
}

fn finish_persistent_workspace(
    base: &Path,
    mut cleanup: RunDirCleanup<'_>,
    tracker: ProgressTracker<'_>,
) -> PlanExecutionOutcome {
    let mut outcomes = HashMap::new();
    tracker.finish(&mut outcomes);
    cleanup.0 = None;
    if let Err(err) = delete_tree(base) {
        return PlanExecutionOutcome::OverlayError(err);
    }
    prune_empty_run_parents(base);
    PlanExecutionOutcome::Completed { outcomes }
}

#[allow(clippy::too_many_arguments)]
fn execute_vitest_persistent_plan<R: Runner + Sync>(
    req: &FileExecutionRequest<'_>,
    runner: &R,
    baselines: &mut BaselineCache,
    ctx: &mut WorkerContext,
    config: &VitestConfig,
    fallback: &Command,
    unfiltered_fallback: &Command,
    cwd: &Path,
) -> PlanExecutionOutcome {
    if !runner.allows_persistent_sessions() || ctx.is_persistent_disabled(cwd) {
        return execute_subprocess_plan(req, runner, baselines, fallback, cwd, config.config_file.as_deref());
    }
    let ws = match prepare_persistent_workspace(req, cwd, config.config_file.as_deref()) {
        Ok(ws) => ws,
        Err(early) => return early,
    };
    let cleanup = RunDirCleanup(Some(&ws.base));
    let boot_timeout = req.timeout_policy.persistent_boot();
    let work_dir_0 = mapped_cwd(&ws.directories[0], &ws.root_resolved, cwd);
    let probe = probe_vitest_baseline(
        &ws.driver_path,
        &ws.directories[0],
        &work_dir_0,
        req.plan.baseline_key(),
        config,
        fallback,
        unfiltered_fallback,
        boot_timeout,
        runner.is_verbose(),
        baselines,
    );
    let (prebooted, baseline_seconds, active_config, active_fallback) = match probe {
        BaselineProbe::Ready { worker, seconds, config, fallback } => (worker, seconds, config, fallback),
        BaselineProbe::TestFailed { command_display, output_tail } => {
            drop(cleanup);
            return PlanExecutionOutcome::BaselineFailed { command_display, output_tail };
        }
        BaselineProbe::FallbackToSubprocess { reason, record_cwd_disable, fallback: fb } => {
            eprintln!("[mutator] WARN: persistent Vitest unavailable ({reason}); falling back to subprocess.");
            if record_cwd_disable {
                ctx.disable_persistent(cwd.to_path_buf());
            }
            drop(cleanup);
            return execute_subprocess_plan(req, runner, baselines, &fb, cwd, config.config_file.as_deref());
        }
    };

    let mutant_timeout = req.timeout_policy.compute_mutant(baseline_seconds);
    let tracker = ProgressTracker::new(
        req.file_key,
        req.selected.len(),
        ws.count,
        Some(baseline_seconds),
        Some("vitest-persistent"),
        req.checkpoint,
    );
    run_persistent_worker_threads(
        &ws.directories,
        &ws.driver_path,
        &ws.root_resolved,
        cwd,
        &ws.relative,
        req,
        runner,
        &active_config,
        &active_fallback,
        unfiltered_fallback,
        boot_timeout,
        mutant_timeout,
        prebooted,
        &tracker,
    );
    finish_persistent_workspace(&ws.base, cleanup, tracker)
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
        };
    }
    match req.plan {
        TestPlan::Subprocess { command, cwd } => {
            execute_subprocess_plan(req, runner, baselines, command, cwd, None)
        }
        TestPlan::VitestPersistent {
            config,
            fallback,
            unfiltered_fallback,
            cwd,
        } => execute_vitest_persistent_plan(
            req,
            runner,
            baselines,
            ctx,
            config,
            fallback,
            unfiltered_fallback,
            cwd,
        ),
    }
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
    let mut ctx = WorkerContext::new();
    run_mutants_with_context(
        source,
        sites,
        max_workers,
        runner,
        cfg,
        outcomes,
        &mut ctx,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::CommandResult;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mutator_workers_test_{name}_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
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
            (0, true, 2.0, "killed", "TIMEOUT"),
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
        // Non-JS target stays lazy (no graph built).
        assert!(ctx.importers_of(&root, "src/app.py").is_empty());
        assert!(ctx.cached.is_none());

        // First JS target builds and caches graph under resolved root.
        assert_eq!(ctx.importers_of(&root, "src/a.ts"), a_importers);
        assert!(ctx.cached.is_some());

        // Delete a.ts-unrelated edge on disk? Reuse proves cached graph returns prior state without rescanning.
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

        // Replace `src/b.ts` with non-UTF-8 bytes of identical length and mtime so a warm hit
        // proves file contents are not read from disk and the cache file is not rewritten.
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

        // Restoring `src/b.ts` and deleting `src/a.ts` updates resolved edges immediately even
        // though `src/b.ts` keeps its cached specifiers.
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

        // Re-creating `src/a.ts` and removing the import from `src/b.ts` invalidates `b`'s cache.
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

        // Pre-seed a stale run-active leftover to ensure acquire_run_dir clears and reuses it.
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
            // Verify one mutant never leaks into the next site when restore_after == false.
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
        std::fs::write(root.join("vite.config.ts"), "export default { root: import.meta.dirname };\n").unwrap();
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
            original,
            selected: &sites,
            plan: &plan,
            importers: &importers,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            checkpoint: Some(&sink),
        };
        let runner = BaselinePassKillMutants {
            calls: AtomicUsize::new(0),
        };
        let mut baselines = BaselineCache::new();
        let mut ctx = WorkerContext::new();
        match execute_file_plan(&req, &runner, &mut baselines, &mut ctx) {
            PlanExecutionOutcome::Completed { outcomes } => {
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
        std::fs::create_dir_all(root.join("node_modules").join("vitest")).unwrap();
        let src_path = root.join("src").join("calc.ts");
        let original = b"export function calc(a: number, b: number) { return a + b; }\n";
        std::fs::write(&src_path, original).unwrap();
        std::fs::write(root.join("package.json"), r#"{"name":"fake-vitest-app","type":"module"}"#).unwrap();
        std::fs::write(
            root.join("node_modules").join("vitest").join("package.json"),
            r#"{"name":"vitest","type":"module","exports":{"./node":"./node.mjs"}}"#,
        )
        .unwrap();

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
        std::fs::write(root.join("node_modules").join("vitest").join("node.mjs"), fake_vitest).unwrap();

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
        let cfg = crate::vitest::VitestConfig {
            test_filters: vec!["src/calc.spec.ts".into()],
            filter_source: crate::vitest::FilterSource::ImportGraph,
            related_source: Some("src/calc.ts".into()),
            launcher: crate::vitest::VitestLauncher::VitePlus,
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
        let plan = TestPlan::VitestPersistent {
            config: Box::new(cfg),
            fallback: Command::Argv(vec!["vp".into(), "test".into(), "src/calc.spec.ts".into()]),
            unfiltered_fallback: Command::Argv(vec!["vp".into(), "test".into()]),
            cwd: root.clone(),
        };
        let importers = HashSet::new();

        // Prebooted slot-0 reuse: clean sites boot Vitest only once (not re-booted by slot 0).
        let clean_sites = vec![make_site("m-pre-kill", "-"), make_site("m-pre-survive", "*")];
        let pre_req = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/calc.ts",
            original,
            selected: &clean_sites,
            plan: &plan,
            importers: &importers,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            checkpoint: None,
        };
        let mut pre_baselines = BaselineCache::new();
        let mut pre_ctx = WorkerContext::new();
        match execute_file_plan(&pre_req, &FallbackRunner, &mut pre_baselines, &mut pre_ctx) {
            PlanExecutionOutcome::Completed { outcomes } => {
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
            original,
            selected: &sites,
            plan: &plan,
            importers: &importers,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            checkpoint: None,
        };
        let mut baselines = BaselineCache::new();
        let mut ctx = WorkerContext::new();
        match execute_file_plan(&req, &FallbackRunner, &mut baselines, &mut ctx) {
            PlanExecutionOutcome::Completed { outcomes } => {
                assert_eq!(outcomes.get("m-kill").map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get("m-survive").map(String::as_str), Some("survived"));
                assert_eq!(outcomes.get("m-dirty").map(String::as_str), Some("killed"));
                assert_eq!(outcomes.get("m-crash").map(String::as_str), Some("killed"));
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        // Disabled persistent cwd skips persistent worker boot even when runner allows it.
        struct SubprocessSurvivesRunner;
        impl Runner for SubprocessSurvivesRunner {
            fn is_verbose(&self) -> bool { false }
            fn allows_persistent_sessions(&self) -> bool { true }
            fn run(&self, _: &Command, _: &Path, _: Option<f64>) -> CommandResult {
                CommandResult { code: 0, timed_out: false, seconds: 0.01, output: String::new() }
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
            original,
            selected: &two_crash_sites,
            plan: &plan,
            importers: &importers,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            checkpoint: None,
        };
        match execute_file_plan(&crash_req, &SubprocessSurvivesRunner, &mut BaselineCache::new(), &mut WorkerContext::new()) {
            PlanExecutionOutcome::Completed { outcomes } => {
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
            original,
            selected: &disabled_sites,
            plan: &plan,
            importers: &importers,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            checkpoint: None,
        };
        match execute_file_plan(&disabled_req, &SubprocessSurvivesRunner, &mut BaselineCache::new(), &mut pre_ctx) {
            PlanExecutionOutcome::Completed { outcomes } => {
                assert_eq!(
                    outcomes.get("m-disabled-cwd").map(String::as_str),
                    Some("survived"),
                    "disabled persistent cwd should use subprocess fallback (code 0 -> survived) instead of persistent Vitest"
                );
            }
            other => panic!("expected subprocess fallback Completed, got {other:?}"),
        }

        // Second run hits BaselineCache (worker: None) and spawns via ensure_worker + widen.
        let _ = std::fs::remove_file(root.join("init_seen.txt"));
        let cached_sites = vec![make_site("m-survive-2", "*")];
        let req2 = FileExecutionRequest {
            root: &root,
            source: &src_path,
            file_key: "src/calc.ts",
            original,
            selected: &cached_sites,
            plan: &plan,
            importers: &importers,
            timeout_policy: TimeoutPolicy::default(),
            max_workers: Some(1),
            checkpoint: None,
        };
        match execute_file_plan(&req2, &FallbackRunner, &mut baselines, &mut ctx) {
            PlanExecutionOutcome::Completed { outcomes } => {
                assert_eq!(outcomes.get("m-survive-2").map(String::as_str), Some("survived"));
            }
            other => panic!("expected cached Completed, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_baseline_outcome_and_mutant_timeout_cover_all_branches() {
        let cfg = crate::vitest::VitestConfig {
            test_filters: Vec::new(),
            filter_source: crate::vitest::FilterSource::Unfiltered,
            related_source: None,
            launcher: crate::vitest::VitestLauncher::VitePlus,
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
        let fallback = Command::Argv(vec!["vp".into(), "test".into()]);
        let key = (Vec::new(), ".".to_string());
        let mut baselines = BaselineCache::new();

        assert!(matches!(
            classify_baseline_outcome(
                Ok(VitestRunOutcome::Completed {
                    passed: true,
                    seconds: 1.2,
                    failed_tests: 0,
                    dirty: false,
                    output_tail: String::new(),
                }),
                key.clone(),
                cfg.clone(),
                fallback.clone(),
                &mut baselines,
            ),
            BaselineDisposition::ReadyWithWorker { .. }
        ));
        assert!(matches!(
            classify_baseline_outcome(
                Ok(VitestRunOutcome::Completed {
                    passed: false,
                    seconds: 0.9,
                    failed_tests: 2,
                    dirty: false,
                    output_tail: "boom".into(),
                }),
                key.clone(),
                cfg.clone(),
                fallback.clone(),
                &mut baselines,
            ),
            BaselineDisposition::CloseAndReturn(BaselineProbe::TestFailed { .. })
        ));
        assert!(matches!(
            classify_baseline_outcome(
                Ok(VitestRunOutcome::Completed {
                    passed: false,
                    seconds: 0.9,
                    failed_tests: 1,
                    dirty: false,
                    output_tail: "one".into(),
                }),
                key.clone(),
                cfg.clone(),
                fallback.clone(),
                &mut baselines,
            ),
            BaselineDisposition::CloseAndReturn(BaselineProbe::TestFailed { .. })
        ));
        assert_eq!(baselines.get(&key).map(|entry| entry.0), Some(false));
        assert!(matches!(
            classify_baseline_outcome(
                Ok(VitestRunOutcome::Completed {
                    passed: false,
                    seconds: 0.4,
                    failed_tests: 0,
                    dirty: true,
                    output_tail: String::new(),
                }),
                key.clone(),
                cfg.clone(),
                fallback.clone(),
                &mut baselines,
            ),
            BaselineDisposition::CloseAndReturn(BaselineProbe::FallbackToSubprocess { record_cwd_disable: true, .. })
        ));
        assert!(matches!(
            classify_baseline_outcome(
                Ok(VitestRunOutcome::Completed {
                    passed: false,
                    seconds: 0.4,
                    failed_tests: 0,
                    dirty: true,
                    output_tail: "l1\nl2\nl3\nl4".into(),
                }),
                key.clone(),
                cfg.clone(),
                fallback.clone(),
                &mut baselines,
            ),
            BaselineDisposition::CloseAndReturn(BaselineProbe::FallbackToSubprocess { .. })
        ));
        assert!(matches!(
            classify_baseline_outcome(
                Ok(VitestRunOutcome::TimedOut { seconds: 10.0 }),
                key.clone(),
                cfg.clone(),
                fallback.clone(),
                &mut baselines,
            ),
            BaselineDisposition::ReturnWithoutClose(BaselineProbe::FallbackToSubprocess { record_cwd_disable: false, .. })
        ));
        assert!(matches!(
            classify_baseline_outcome(
                Err(crate::vitest::VitestDriverError::BootTimeout { seconds: 5.0 }),
                key,
                cfg.clone(),
                fallback.clone(),
                &mut baselines,
            ),
            BaselineDisposition::CloseAndReturn(BaselineProbe::FallbackToSubprocess { record_cwd_disable: true, .. })
        ));

        let mut slot = PersistentSlot {
            driver_path: PathBuf::from("driver.mjs"),
            worker_root: PathBuf::from("."),
            work_dir: PathBuf::from("."),
            config: cfg,
            fallback: fallback.clone(),
            unfiltered_fallback: fallback,
            boot_timeout: 5.0,
            mutant_timeout: 5.0,
            verbose: false,
            worker: None,
            restarts: 0,
            fallen_back: false,
        };
        let timeout_outcome = slot
            .handle_mutant_run_result(Ok(VitestRunOutcome::TimedOut { seconds: 3.5 }))
            .expect("TimedOut returns KILLED/TIMEOUT");
        assert_eq!(timeout_outcome.status, "killed");
        assert_eq!(timeout_outcome.label, "TIMEOUT");
        assert!((timeout_outcome.seconds - 3.5).abs() < f64::EPSILON);
    }

    #[test]
    fn progress_tracker_read_configs_extra_config_and_baseline_cache_work() {
        let tmp = temp_dir("configs_progress_baseline");
        let root = tmp.join("root");
        let base = tmp.join("run");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("package-lock.json"), "{}").unwrap();
        std::fs::write(root.join("vitest.config.ts"), "export default {}").unwrap();
        std::fs::write(root.join("vitest.custom.mts"), "export default { custom: true }").unwrap();
        std::fs::write(root.join("src/app.ts"), "export const x = 1;").unwrap();

        let cfg_names: Vec<String> = read_configs(&root, "vitest.config.ts")
            .unwrap()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(cfg_names, vec!["package.json".to_string()]);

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
        assert!(tracker
            .record_line(&mk_site("m1", 1), SiteRunOutcome { status: "killed".into(), label: "KILLED", seconds: 0.1 })
            .starts_with("[mutator] [1/3] KILLED"));
        assert!(tracker
            .record_line(&mk_site("m2", 2), SiteRunOutcome { status: "killed".into(), label: "TIMEOUT", seconds: 0.2 })
            .starts_with("[mutator] [2/3] TIMEOUT"));
        assert!(tracker
            .record_line(&mk_site("m3", 3), SiteRunOutcome { status: "survived".into(), label: "SURVIVED", seconds: 0.3 })
            .starts_with("[mutator] [3/3] SURVIVED"));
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
        assert_eq!(recorded.get("m2").map(String::as_str), Some("killed"));
        assert_eq!(recorded.get("m3").map(String::as_str), Some("survived"));

        struct FailingBaselineRunner(AtomicUsize);
        impl Runner for FailingBaselineRunner {
            fn is_verbose(&self) -> bool { false }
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
        let key = (crate::runner::command_key(&cmd), root.to_string_lossy().into_owned());
        let mut baselines = BaselineCache::new();
        let (ok1, _, tail1) = resolve_subprocess_baseline(&mut baselines, key.clone(), &runner, &cmd, &root);
        let (ok2, _, tail2) = resolve_subprocess_baseline(&mut baselines, key, &runner, &cmd, &root);
        assert!(!ok1 && !ok2);
        assert_eq!(tail1, "fail line");
        assert_eq!(tail2, "fail line");
        assert_eq!(runner.0.load(Ordering::Acquire), 1);

        let missing_driver = tmp.join("missing_driver.mjs");
        let import_cfg = VitestConfig {
            test_filters: vec!["src/app.spec.ts".into()],
            filter_source: FilterSource::ImportGraph,
            related_source: Some("src/app.ts".into()),
            launcher: crate::vitest::VitestLauncher::VitePlus,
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
        let explicit_cfg = VitestConfig {
            filter_source: FilterSource::Explicit,
            ..import_cfg.clone()
        };
        let fb = Command::Argv(vec!["vp".into(), "test".into()]);
        assert!(matches!(
            probe_vitest_baseline(
                &missing_driver,
                &root,
                &root,
                (vec!["spawn_err".into()], "cwd".into()),
                &import_cfg,
                &fb,
                &fb,
                5.0,
                false,
                &mut BaselineCache::new(),
            ),
            BaselineProbe::FallbackToSubprocess { record_cwd_disable: true, .. }
        ));

        let fail_widen_driver = tmp.join("fail_widen_driver.mjs");
        std::fs::write(
            &fail_widen_driver,
            r#"import readline from 'node:readline';
const sentinel = process.env.MUTATOR_VITEST_SENTINEL || '';
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const m = JSON.parse(line);
  if (m.op === 'init') {
    process.stdout.write(sentinel + JSON.stringify({ v: 1, id: m.id, ok: true, kind: 'no_specs' }) + '\n');
  } else if (m.op === 'widen') {
    process.stdout.write(sentinel + JSON.stringify({ v: 1, id: m.id, ok: false, kind: 'error', error: 'widen boom' }) + '\n');
  } else if (m.op === 'close') {
    process.stdout.write(sentinel + JSON.stringify({ v: 1, id: m.id, ok: true, kind: 'closed' }) + '\n');
    process.exit(0);
  }
});
"#,
        )
        .unwrap();
        assert!(matches!(
            probe_vitest_baseline(
                &fail_widen_driver,
                &root,
                &root,
                (vec!["widen_err".into()], "cwd".into()),
                &import_cfg,
                &fb,
                &fb,
                5.0,
                false,
                &mut BaselineCache::new(),
            ),
            BaselineProbe::FallbackToSubprocess { record_cwd_disable: true, reason, .. }
                if reason.contains("widen boom")
        ));
        assert!(matches!(
            probe_vitest_baseline(
                &fail_widen_driver,
                &root,
                &root,
                (vec!["explicit_no_specs".into()], "cwd".into()),
                &explicit_cfg,
                &fb,
                &fb,
                5.0,
                false,
                &mut BaselineCache::new(),
            ),
            BaselineProbe::FallbackToSubprocess { record_cwd_disable: false, .. }
        ));

        let mut slot = PersistentSlot {
            driver_path: fail_widen_driver.clone(),
            worker_root: root.clone(),
            work_dir: root.clone(),
            config: import_cfg,
            fallback: fb.clone(),
            unfiltered_fallback: fb,
            boot_timeout: 5.0,
            mutant_timeout: 5.0,
            verbose: false,
            worker: None,
            restarts: 0,
            fallen_back: false,
        };
        let widen_worker = match VitestWorker::spawn(&fail_widen_driver, &root, &root, &slot.config, 5.0, false).unwrap() {
            SpawnOutcome::NoSpecs(w) => w,
            SpawnOutcome::Ready(_) => panic!("expected NoSpecs"),
        };
        assert!(slot.widen_after_no_specs(widen_worker).is_err());

        for expect_fallback in [false, false, true] {
            assert!(slot
                .handle_mutant_run_result(Err(crate::vitest::VitestDriverError::InitFailed {
                    reason: "boom".into(),
                    output_tail: String::new(),
                }))
                .is_none());
            assert_eq!(slot.fallen_back, expect_fallback);
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
