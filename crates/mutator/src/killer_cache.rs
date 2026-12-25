//! External content-addressed cache of killed mutation sites.
//!
//! Stores per-file kill records under `ub_runtime::repo_cache_path` (never under
//! `.metrics/`) so repeated `--no-metrics` or `--changed-lines` retries can skip
//! already-killed mutants in unchanged forms when test stamps still match.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use ub_runtime::{CacheDecoder, CacheEncoder, FileStamp, repo_cache_path};

use crate::cache::{CacheCodec, decode_blob, load_blob, merge_and_cap_map, save_blob};
use crate::model::Site;
use crate::path_util::{relative_posix, resolve_path, to_posix};
use crate::sources::{DiscoverProvider, is_test_path};

/// Binary cache schema version for `mutator` killer records.
pub const KILLER_CACHE_SCHEMA_VERSION: u32 = 1;

/// Maximum number of source files retained in one killer cache file.
pub const MAX_KILLER_CACHE_FILES: usize = 10_000;

const TOOL_NAME: &str = "mutator-killers";
const MAX_ENTRIES_PER_FILE: usize = 4_096;
const MAX_TEST_FILES: usize = 4_096;
const MAX_PREALLOC: usize = 1_024;

const PACKAGE_MARKERS: &[&str] = &[
    "package.json",
    "Cargo.toml",
    "go.mod",
    "pyproject.toml",
    "setup.cfg",
    "setup.py",
    "pytest.ini",
    "tox.ini",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "deps.edn",
    "project.clj",
    "Package.swift",
];

/// Cached proof that one mutation site was killed under a matching test setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KillerEntry {
    pub form_digest: String,
    pub mutation_id: String,
    pub runner_fingerprint: String,
    pub killer_spec_rel: Option<String>,
    pub killer_spec_stamp: Option<FileStamp>,
    pub test_tree_fingerprint: Option<String>,
}

/// Inputs identifying the test runner configuration for a mutation run.
#[derive(Debug, Clone, Copy)]
pub struct RunnerKey<'a> {
    pub language: &'a str,
    pub test_command: Option<&'a str>,
    pub xcode_scheme: Option<&'a str>,
    pub xcode_destination: Option<&'a str>,
}

/// Per-file lookup and recording context for `KillerCache`.
#[derive(Debug, Clone, Copy)]
pub struct KillContext<'a> {
    pub file_key: &'a str,
    pub runner_fp: &'a str,
    pub digests: &'a HashMap<(String, String), String>,
    pub test_tree_fp: Option<&'a str>,
    pub killers: Option<&'a HashMap<String, String>>,
}

/// In-memory view of the external per-repository killer cache.
///
/// Memoizes package test-tree fingerprints for the lifetime of one run so
/// multi-file invocations walk each package's test files at most once.
#[derive(Debug, Default)]
pub struct KillerCache {
    entries: HashMap<String, Vec<KillerEntry>>,
    dirty: bool,
    pkg_tree_cache: HashMap<PathBuf, Option<String>>,
}

/// External cache file path for `root` under the configured `ub_runtime` cache dir.
pub fn killer_cache_path(root: &Path) -> PathBuf {
    repo_cache_path(TOOL_NAME, KILLER_CACHE_SCHEMA_VERSION, root)
}

/// Deterministic SHA-256 fingerprint of the language and test plan overrides.
pub fn runner_fingerprint(key: &RunnerKey<'_>) -> String {
    let mut hasher = Sha256::new();
    for field in [
        key.language,
        key.test_command.unwrap_or("<default>"),
        key.xcode_scheme.unwrap_or(""),
        key.xcode_destination.unwrap_or(""),
    ] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// Walk up from `source_path` to the nearest package manifest inside `root`.
pub fn nearest_package_root(source_path: &Path, root: &Path) -> PathBuf {
    let resolved_root = resolve_path(root);
    let resolved_src = resolve_path(source_path);
    let mut dir = resolved_src
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| resolved_root.clone());
    loop {
        if PACKAGE_MARKERS.iter().any(|m| dir.join(m).is_file()) {
            return dir;
        }
        if dir == resolved_root || !dir.starts_with(&resolved_root) {
            return resolved_root;
        }
        let Some(parent) = dir.parent() else {
            return resolved_root;
        };
        if parent == dir {
            return resolved_root;
        }
        dir = parent.to_path_buf();
    }
}

struct TestWalkCtx<'a> {
    pkg_root: &'a Path,
    skip_dirs: &'a HashSet<&'a str>,
    test_dirs: &'a HashSet<&'a str>,
    discover: &'a dyn DiscoverProvider,
}

fn is_swift_tests_dir(name: &str) -> bool {
    name.ends_with("Tests")
}

fn record_test_file_entry(
    ctx: &TestWalkCtx<'_>,
    path: &Path,
    name: &str,
    in_test_dir: bool,
    out: &mut Vec<(String, u128, u64)>,
) -> bool {
    if !in_test_dir && !ctx.discover.is_test_filename(name) {
        return true;
    }
    if out.len() >= MAX_TEST_FILES {
        return false;
    }
    let Some(stamp) = FileStamp::from_paths(path, 0, 0) else {
        return false;
    };
    let rel = relative_posix(path, ctx.pkg_root).unwrap_or_else(|| to_posix(path));
    out.push((rel, stamp.mtime_ns, stamp.size));
    true
}

fn visit_test_entry(
    ctx: &TestWalkCtx<'_>,
    entry: &fs::DirEntry,
    in_test_dir: bool,
    out: &mut Vec<(String, u128, u64)>,
) -> bool {
    let Ok(file_type) = entry.file_type() else {
        return true;
    };
    let path = entry.path();
    let name = entry.file_name();
    let name_str = name.to_string_lossy();
    if file_type.is_dir() {
        if ctx.skip_dirs.contains(name_str.as_ref()) || name_str.starts_with('.') {
            return true;
        }
        let rel = path.strip_prefix(ctx.pkg_root).unwrap_or(&path);
        let next_in_test =
            in_test_dir || is_test_path(rel, ctx.test_dirs) || is_swift_tests_dir(&name_str);
        return collect_test_entries(ctx, &path, next_in_test, out);
    }
    if file_type.is_file() {
        return record_test_file_entry(ctx, &path, &name_str, in_test_dir, out);
    }
    true
}

fn collect_test_entries(
    ctx: &TestWalkCtx<'_>,
    dir: &Path,
    in_test_dir: bool,
    out: &mut Vec<(String, u128, u64)>,
) -> bool {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return true;
    };
    for entry in read_dir.flatten() {
        if !visit_test_entry(ctx, &entry, in_test_dir, out) {
            return false;
        }
    }
    true
}

fn hash_test_entries(
    entries: &mut [(String, u128, u64)],
    self_stamp: Option<(u128, u64)>,
) -> Option<String> {
    if entries.is_empty() && self_stamp.is_none() {
        return None;
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (rel, mtime_ns, size) in entries.iter() {
        hasher.update((rel.len() as u64).to_le_bytes());
        hasher.update(rel.as_bytes());
        hasher.update(mtime_ns.to_le_bytes());
        hasher.update(size.to_le_bytes());
    }
    if let Some((mtime_ns, size)) = self_stamp {
        hasher.update(b"<self>");
        hasher.update(mtime_ns.to_le_bytes());
        hasher.update(size.to_le_bytes());
    }
    Some(format!("{:x}", hasher.finalize()))
}

fn rust_inline_test_stamp(
    source_path: &Path,
    source_text: &str,
    discover: &dyn DiscoverProvider,
) -> Option<(u128, u64)> {
    if discover.language_of(source_path) != Some("rust") || !source_text.contains("#[cfg(test)]") {
        return None;
    }
    FileStamp::from_paths(source_path, 0, 0).map(|s| (s.mtime_ns, s.size))
}

/// Hash `(mtime_ns, size)` of test files under `source_path`'s nearest package root.
///
/// Returns `None` if no verifiable test files exist or the test-file cap is exceeded.
pub fn test_tree_fingerprint(
    root: &Path,
    source_path: &Path,
    source_text: &str,
    discover: &dyn DiscoverProvider,
) -> Option<String> {
    let pkg_root = nearest_package_root(source_path, root);
    let skip_dirs: HashSet<&str> = discover.skip_dirs().iter().copied().collect();
    let test_dirs: HashSet<&str> = discover.test_dirs().iter().copied().collect();
    let ctx = TestWalkCtx {
        pkg_root: &pkg_root,
        skip_dirs: &skip_dirs,
        test_dirs: &test_dirs,
        discover,
    };
    let mut entries = Vec::new();
    if !collect_test_entries(&ctx, &pkg_root, false, &mut entries) {
        return None;
    }
    let self_stamp = rust_inline_test_stamp(source_path, source_text, discover);
    hash_test_entries(&mut entries, self_stamp)
}

fn verify_entry_stamps(
    entry: &KillerEntry,
    root: &Path,
    current_tree_fp: Option<&str>,
) -> bool {
    if let (Some(rel), Some(expected)) = (&entry.killer_spec_rel, entry.killer_spec_stamp) {
        return FileStamp::from_paths(&root.join(rel), 0, 0) == Some(expected);
    }
    match (&entry.test_tree_fingerprint, current_tree_fp) {
        (Some(cached), Some(current)) => cached == current,
        _ => false,
    }
}

fn write_opt_stamp(enc: &mut CacheEncoder, stamp: Option<FileStamp>) {
    match stamp {
        Some(st) => {
            enc.write_u8(1);
            enc.write_stamp(st);
        }
        None => enc.write_u8(0),
    }
}

fn read_opt_stamp(dec: &mut CacheDecoder<'_>) -> Option<Option<FileStamp>> {
    match dec.read_u8()? {
        0 => Some(None),
        1 => Some(Some(dec.read_stamp()?)),
        _ => None,
    }
}

fn encode_entry(enc: &mut CacheEncoder, entry: &KillerEntry) {
    enc.write_str(&entry.form_digest);
    enc.write_raw_str(&entry.mutation_id);
    enc.write_str(&entry.runner_fingerprint);
    enc.write_opt_str(entry.killer_spec_rel.as_deref());
    write_opt_stamp(enc, entry.killer_spec_stamp);
    enc.write_opt_str(entry.test_tree_fingerprint.as_deref());
}

fn decode_entry(dec: &mut CacheDecoder<'_>) -> Option<KillerEntry> {
    Some(KillerEntry {
        form_digest: dec.read_str()?.to_string(),
        mutation_id: dec.read_raw_str()?.to_string(),
        runner_fingerprint: dec.read_str()?.to_string(),
        killer_spec_rel: dec.read_opt_str()?.map(str::to_string),
        killer_spec_stamp: read_opt_stamp(dec)?,
        test_tree_fingerprint: dec.read_opt_str()?.map(str::to_string),
    })
}

fn decode_file_entries(dec: &mut CacheDecoder<'_>) -> Option<(String, Vec<KillerEntry>)> {
    let key = dec.read_str()?.to_string();
    let count = dec.read_usize()?;
    if count > MAX_ENTRIES_PER_FILE {
        return None;
    }
    let mut list = Vec::with_capacity(count.min(MAX_PREALLOC));
    for _ in 0..count {
        list.push(decode_entry(dec)?);
    }
    Some((key, list))
}

fn verified_killer_stamp(
    root: &Path,
    ctx: &KillContext<'_>,
    mutation_id: &str,
) -> (Option<String>, Option<FileStamp>) {
    let Some(rel) = ctx.killers.and_then(|map| map.get(mutation_id)) else {
        return (None, None);
    };
    let candidate = root.join(rel);
    if !candidate.is_file() {
        return (None, None);
    }
    match FileStamp::from_paths(&candidate, 0, 0) {
        Some(stamp) => (Some(rel.clone()), Some(stamp)),
        None => (None, None),
    }
}

fn upsert_entry(list: &mut Vec<KillerEntry>, entry: KillerEntry) -> bool {
    if let Some(existing) = list.iter_mut().find(|e| e.mutation_id == entry.mutation_id) {
        if *existing == entry {
            return false;
        }
        *existing = entry;
        return true;
    }
    if list.len() >= MAX_ENTRIES_PER_FILE {
        list.remove(0);
    }
    list.push(entry);
    true
}

impl CacheCodec for KillerCache {
    type Value = Vec<KillerEntry>;
    const VERSION: u32 = KILLER_CACHE_SCHEMA_VERSION;

    fn max_files() -> usize {
        MAX_KILLER_CACHE_FILES
    }

    fn decode_entry(dec: &mut CacheDecoder<'_>) -> Option<(String, Vec<KillerEntry>)> {
        decode_file_entries(dec)
    }

    fn from_map(entries: HashMap<String, Vec<KillerEntry>>) -> Self {
        Self {
            entries,
            dirty: false,
            pkg_tree_cache: HashMap::new(),
        }
    }
}

impl KillerCache {
    /// Create an empty cache instance.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of indexed source files.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no file kill records are stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// True when in-memory records have new or updated kills awaiting flush.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Load the repository killer cache for `root`, returning empty on miss/corruption.
    pub fn load(root: &Path) -> Self {
        Self::load_from(&killer_cache_path(root))
    }

    /// Load a killer cache blob from `path`.
    pub fn load_from(path: &Path) -> Self {
        load_blob(path)
    }

    /// Decode a `UBC1` binary blob, validating schema version, bounds, and `is_eof()`.
    pub fn decode(data: &[u8]) -> Option<Self> {
        decode_blob(data)
    }

    /// Encode all cached kill records deterministically.
    pub fn encode(&self) -> Vec<u8> {
        let mut keys: Vec<&str> = self.entries.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut enc = CacheEncoder::new();
        enc.write_usize(keys.len());
        for key in keys {
            let list = &self.entries[key];
            enc.write_str(key);
            enc.write_usize(list.len());
            for entry in list {
                encode_entry(&mut enc, entry);
            }
        }
        enc.finish(KILLER_CACHE_SCHEMA_VERSION)
    }

    /// Return `true` iff any cached entry for `file_key` relies on a repo test-tree fingerprint.
    pub fn file_needs_tree_fingerprint(&self, file_key: &str) -> bool {
        self.entries
            .get(file_key)
            .is_some_and(|list| list.iter().any(|e| e.killer_spec_rel.is_none()))
    }

    /// Return `true` iff any newly killed site lacks an existing per-spec killer file on disk.
    pub fn needs_tree_fp_for_record(
        root: &Path,
        executed: &[Site],
        outcomes: &HashMap<String, String>,
        killers: &HashMap<String, String>,
    ) -> bool {
        executed.iter().any(|site| {
            outcomes.get(&site.mutation_id).map(String::as_str) == Some("killed")
                && !killers
                    .get(&site.mutation_id)
                    .is_some_and(|rel| root.join(rel).is_file())
        })
    }

    /// Compute the test-tree fingerprint for `source_path`, memoizing pure package walks per run.
    pub fn current_tree_fingerprint(
        &mut self,
        root: &Path,
        source_path: &Path,
        source_text: &str,
        discover: &dyn DiscoverProvider,
    ) -> Option<String> {
        let pkg_root = nearest_package_root(source_path, root);
        let self_stamp = rust_inline_test_stamp(source_path, source_text, discover);
        if self_stamp.is_some() {
            return test_tree_fingerprint(root, source_path, source_text, discover);
        }
        if let Some(cached) = self.pkg_tree_cache.get(&pkg_root) {
            return cached.clone();
        }
        let computed = test_tree_fingerprint(root, source_path, source_text, discover);
        self.pkg_tree_cache.insert(pkg_root, computed.clone());
        computed
    }

    /// Return `true` iff `mutation_id` has a sound, stamp-verified killed entry.
    pub fn matches_kill(
        &self,
        root: &Path,
        site: &Site,
        ctx: &KillContext<'_>,
    ) -> bool {
        let key = (site.namespace.clone(), site.form_id.clone());
        let Some(form_digest) = ctx.digests.get(&key) else {
            return false;
        };
        let Some(list) = self.entries.get(ctx.file_key) else {
            return false;
        };
        list.iter().any(|entry| {
            entry.mutation_id == site.mutation_id
                && entry.form_digest == *form_digest
                && entry.runner_fingerprint == ctx.runner_fp
                && verify_entry_stamps(entry, root, ctx.test_tree_fp)
        })
    }

    /// Split `selected` into `(remaining_to_execute, skipped_killed_ids)`.
    pub fn partition_cached_kills(
        &self,
        root: &Path,
        selected: &[Site],
        ctx: &KillContext<'_>,
    ) -> (Vec<Site>, Vec<String>) {
        let mut remaining = Vec::with_capacity(selected.len());
        let mut skipped = Vec::new();
        for site in selected {
            if self.matches_kill(root, site, ctx) {
                skipped.push(site.mutation_id.clone());
            } else {
                remaining.push(site.clone());
            }
        }
        (remaining, skipped)
    }

    /// Insert an entry directly (used by unit tests and custom integrations).
    pub fn insert_entry(&mut self, file_key: String, entry: KillerEntry) {
        let list = self.entries.entry(file_key).or_default();
        if upsert_entry(list, entry) {
            self.dirty = true;
        }
    }

    /// Record newly `"killed"` sites from `executed` when a verifiable killer file or tree stamp exists.
    pub fn record_kills(
        &mut self,
        root: &Path,
        ctx: &KillContext<'_>,
        executed: &[Site],
        outcomes: &HashMap<String, String>,
    ) -> usize {
        let mut added = 0usize;
        for site in executed {
            if outcomes.get(&site.mutation_id).map(String::as_str) != Some("killed") {
                continue;
            }
            let key = (site.namespace.clone(), site.form_id.clone());
            let Some(form_digest) = ctx.digests.get(&key) else {
                continue;
            };
            let (killer_spec_rel, killer_spec_stamp) = verified_killer_stamp(root, ctx, &site.mutation_id);
            if killer_spec_rel.is_none() && ctx.test_tree_fp.is_none() {
                continue;
            }
            let entry = KillerEntry {
                form_digest: form_digest.clone(),
                mutation_id: site.mutation_id.clone(),
                runner_fingerprint: ctx.runner_fp.to_string(),
                killer_spec_rel,
                killer_spec_stamp,
                test_tree_fingerprint: ctx.test_tree_fp.map(str::to_string),
            };
            let list = self.entries.entry(ctx.file_key.to_string()).or_default();
            if upsert_entry(list, entry) {
                added += 1;
                self.dirty = true;
            }
        }
        added
    }

    /// Bound total indexed files to `max_files`, preferring `active_keys` first.
    pub fn cap_files(&mut self, active_keys: &HashSet<String>, max_files: usize) {
        merge_and_cap_map(&mut self.entries, std::iter::empty(), active_keys, max_files);
    }

    /// Persist atomically to `path`.
    pub fn save_to(&self, path: &Path) {
        save_blob(path, &self.encode());
    }

    /// Persist once to the repo cache path iff new kills were recorded; returns `true` when written.
    pub fn flush(&mut self, root: &Path, active_keys: &HashSet<String>) -> bool {
        self.flush_to(&killer_cache_path(root), active_keys)
    }

    /// Persist once to `path` iff dirty; returns `true` when written.
    pub fn flush_to(&mut self, path: &Path, active_keys: &HashSet<String>) -> bool {
        if !self.dirty {
            return false;
        }
        self.cap_files(active_keys, MAX_KILLER_CACHE_FILES);
        self.save_to(path);
        self.dirty = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDiscover;

    impl DiscoverProvider for TestDiscover {
        fn language_of(&self, path: &Path) -> Option<&'static str> {
            match path.extension().and_then(|e| e.to_str()) {
                Some("rs") => Some("rust"),
                Some("ts") => Some("typescript"),
                _ => None,
            }
        }

        fn is_test_filename(&self, file_name: &str) -> bool {
            file_name.ends_with(".test.ts") || file_name.ends_with("_test.rs")
        }

        fn skip_dirs(&self) -> &[&str] {
            &["target", "node_modules", ".git", ".metrics"]
        }

        fn test_dirs(&self) -> &[&str] {
            &["tests", "test", "__tests__"]
        }
    }

    fn sample_site(id: &str) -> Site {
        Site {
            file: "src/lib.rs".to_string(),
            namespace: "demo".to_string(),
            form_id: "defn/add".to_string(),
            name: "add".to_string(),
            line: 2,
            start: 10,
            end: 11,
            original: "+".to_string(),
            mutant: "-".to_string(),
            category: "arithmetic".to_string(),
            mutation_id: id.to_string(),
            anchor_line: 2,
        }
    }

    fn make_temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("killer_cache_{name}_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trip_encode_decode_and_corruption_rejection() {
        let mut cache = KillerCache::new();
        let stamp = FileStamp {
            mtime_ns: 123_456,
            size: 42,
            extra_mtime_ns: 0,
            extra_size: 0,
        };
        cache.insert_entry(
            "src/lib.rs".into(),
            KillerEntry {
                form_digest: "d1".into(),
                mutation_id: "m1".into(),
                runner_fingerprint: "r1".into(),
                killer_spec_rel: Some("tests/a.test.ts".into()),
                killer_spec_stamp: Some(stamp),
                test_tree_fingerprint: Some("t1".into()),
            },
        );
        let blob = cache.encode();
        let decoded = KillerCache::decode(&blob).expect("decode valid blob");
        assert!(!decoded.is_dirty());
        assert_eq!(decoded.entries, cache.entries);

        let mut truncated = blob.clone();
        truncated.pop();
        assert!(KillerCache::decode(&truncated).is_none());

        let mut trailing = blob;
        trailing.push(0);
        assert!(KillerCache::decode(&trailing).is_none());
    }

    #[test]
    fn verifies_exact_killer_spec_stamp_and_tree_fingerprint_fallback() {
        let root = make_temp("verify");
        let spec = root.join("tests").join("math.test.ts");
        fs::create_dir_all(spec.parent().unwrap()).unwrap();
        fs::write(&spec, "test('ok', () => {});\n").unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        let src = root.join("src").join("math.ts");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "export const add = (a: number, b: number) => a + b;\n").unwrap();

        let stamp = FileStamp::from_paths(&spec, 0, 0).unwrap();
        let tree_fp = test_tree_fingerprint(&root, &src, "", &TestDiscover).unwrap();
        let runner_fp = runner_fingerprint(&RunnerKey {
            language: "typescript",
            test_command: None,
            xcode_scheme: None,
            xcode_destination: None,
        });
        let digests = HashMap::from([(("demo".into(), "defn/add".into()), "digest-v1".into())]);
        let site = sample_site("m1");

        let mut cache = KillerCache::new();
        cache.insert_entry(
            "src/math.ts".into(),
            KillerEntry {
                form_digest: "digest-v1".into(),
                mutation_id: "m1".into(),
                runner_fingerprint: runner_fp.clone(),
                killer_spec_rel: Some("tests/math.test.ts".into()),
                killer_spec_stamp: Some(stamp),
                test_tree_fingerprint: Some(tree_fp.clone()),
            },
        );
        let ctx = KillContext {
            file_key: "src/math.ts",
            runner_fp: &runner_fp,
            digests: &digests,
            test_tree_fp: Some(&tree_fp),
            killers: None,
        };
        assert!(cache.matches_kill(&root, &site, &ctx));

        // Changing form digest invalidates.
        let wrong_digest = HashMap::from([(("demo".into(), "defn/add".into()), "digest-v2".into())]);
        let bad_digest_ctx = KillContext {
            digests: &wrong_digest,
            ..ctx
        };
        assert!(!cache.matches_kill(&root, &site, &bad_digest_ctx));

        // Changing runner fingerprint invalidates.
        let other_runner = runner_fingerprint(&RunnerKey {
            language: "typescript",
            test_command: Some("npm test"),
            xcode_scheme: None,
            xcode_destination: None,
        });
        let bad_runner_ctx = KillContext {
            runner_fp: &other_runner,
            ..ctx
        };
        assert!(!cache.matches_kill(&root, &site, &bad_runner_ctx));

        // Changing killer spec content invalidates exact stamp.
        fs::write(&spec, "test('changed', () => { expect(1).toBe(1); });\n").unwrap();
        assert!(!cache.matches_kill(&root, &site, &ctx));

        // Fallback entry without killer_spec_rel requires matching test_tree_fingerprint.
        let new_tree_fp = test_tree_fingerprint(&root, &src, "", &TestDiscover).unwrap();
        assert_ne!(new_tree_fp, tree_fp);
        let mut fallback = KillerCache::new();
        fallback.insert_entry(
            "src/math.ts".into(),
            KillerEntry {
                form_digest: "digest-v1".into(),
                mutation_id: "m1".into(),
                runner_fingerprint: runner_fp.clone(),
                killer_spec_rel: None,
                killer_spec_stamp: None,
                test_tree_fingerprint: Some(new_tree_fp.clone()),
            },
        );
        let new_ctx = KillContext {
            test_tree_fp: Some(&new_tree_fp),
            ..ctx
        };
        assert!(fallback.matches_kill(&root, &site, &new_ctx));
        assert!(!fallback.matches_kill(&root, &site, &ctx));
        let unverifiable_ctx = KillContext {
            test_tree_fp: None,
            ..ctx
        };
        assert!(!fallback.matches_kill(&root, &site, &unverifiable_ctx));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn record_flush_zero_write_when_clean_and_cap_files() {
        let root = make_temp("flush");
        let cache_file = root.join("killers.cache");
        let mut cache = KillerCache::new();
        assert!(!cache.flush_to(&cache_file, &HashSet::new()));
        assert!(!cache_file.exists());

        let digests = HashMap::from([(("demo".into(), "defn/add".into()), "d1".into())]);
        let ctx = KillContext {
            file_key: "src/lib.rs",
            runner_fp: "r1",
            digests: &digests,
            test_tree_fp: None,
            killers: None,
        };
        // Unverifiable test tree must not write any entry.
        assert_eq!(
            cache.record_kills(&root, &ctx, &[sample_site("m1")], &HashMap::from([("m1".into(), "killed".into())])),
            0
        );
        assert!(!cache.flush_to(&cache_file, &HashSet::new()));
        assert!(!cache_file.exists());

        // Non-file killer label (e.g. Rust binary key "lib") must not store killer_spec_rel.
        let lib_killer = HashMap::from([("m1".into(), "lib".into())]);
        let ctx_ok = KillContext {
            test_tree_fp: Some("tree-1"),
            killers: Some(&lib_killer),
            ..ctx
        };
        let outcomes = HashMap::from([("m1".into(), "killed".into()), ("m2".into(), "survived".into())]);
        assert_eq!(cache.record_kills(&root, &ctx_ok, &[sample_site("m1"), sample_site("m2")], &outcomes), 1);
        assert_eq!(cache.entries["src/lib.rs"][0].killer_spec_rel, None);
        assert_eq!(cache.entries["src/lib.rs"][0].killer_spec_stamp, None);
        let (remaining, skipped) =
            cache.partition_cached_kills(&root, &[sample_site("m1"), sample_site("m2")], &ctx_ok);
        assert_eq!(skipped, vec!["m1".to_string()]);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].mutation_id, "m2");
        assert!(cache.flush_to(&cache_file, &HashSet::from(["src/lib.rs".into()])));
        assert!(cache_file.is_file());
        assert!(!cache.flush_to(&cache_file, &HashSet::new()));

        // Capping prefers active keys.
        cache.insert_entry("a.rs".into(), KillerEntry {
            form_digest: "d".into(),
            mutation_id: "x".into(),
            runner_fingerprint: "r".into(),
            killer_spec_rel: None,
            killer_spec_stamp: None,
            test_tree_fingerprint: Some("t".into()),
        });
        cache.cap_files(&HashSet::from(["src/lib.rs".into()]), 1);
        assert_eq!(cache.len(), 1);
        assert!(cache.entries.contains_key("src/lib.rs"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rust_inline_tests_affect_fingerprint_even_without_tests_dir() {
        let root = make_temp("rust_inline");
        fs::write(root.join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        let src = root.join("src").join("lib.rs");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        let body_a = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)]\nmod t { #[test] fn ok() {} }\n";
        fs::write(&src, body_a).unwrap();
        let fp1 = test_tree_fingerprint(&root, &src, body_a, &TestDiscover).expect("inline stamp");

        let body_b = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(add(1,2), 3); } }\n";
        fs::write(&src, body_b).unwrap();
        let fp2 = test_tree_fingerprint(&root, &src, body_b, &TestDiscover).expect("updated inline stamp");
        assert_ne!(fp1, fp2);

        let body_no_tests = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n";
        assert!(test_tree_fingerprint(&root, &src, body_no_tests, &TestDiscover).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_hidden_dirs_and_detects_lazy_tree_fingerprint_need() {
        let root = make_temp("hidden_and_lazy");
        fs::write(root.join("package.json"), "{}").unwrap();
        let src = root.join("src").join("a.ts");
        let spec = root.join("src").join("a.test.ts");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "export const x = 1;").unwrap();
        fs::write(&spec, "test('ok', () => {});").unwrap();
        let fp_before = test_tree_fingerprint(&root, &src, "", &TestDiscover).expect("fp");
        let hidden = root.join(".alma-snapshots");
        fs::create_dir_all(&hidden).unwrap();
        fs::write(hidden.join("ghost.test.ts"), "ignored").unwrap();
        let fp_after = test_tree_fingerprint(&root, &src, "", &TestDiscover).expect("fp");
        assert_eq!(fp_before, fp_after);

        let mut cache = KillerCache::new();
        assert!(!cache.file_needs_tree_fingerprint("src/a.ts"));
        cache.insert_entry(
            "src/a.ts".into(),
            KillerEntry {
                form_digest: "d".into(),
                mutation_id: "m1".into(),
                runner_fingerprint: "r".into(),
                killer_spec_rel: Some("src/a.test.ts".into()),
                killer_spec_stamp: None,
                test_tree_fingerprint: None,
            },
        );
        assert!(!cache.file_needs_tree_fingerprint("src/a.ts"));
        cache.insert_entry(
            "src/a.ts".into(),
            KillerEntry {
                form_digest: "d".into(),
                mutation_id: "m2".into(),
                runner_fingerprint: "r".into(),
                killer_spec_rel: None,
                killer_spec_stamp: None,
                test_tree_fingerprint: Some("t".into()),
            },
        );
        assert!(cache.file_needs_tree_fingerprint("src/a.ts"));

        let s1 = sample_site("m1");
        let outcomes = HashMap::from([("m1".into(), "killed".into())]);
        let with_file = HashMap::from([("m1".into(), "src/a.test.ts".into())]);
        assert!(!KillerCache::needs_tree_fp_for_record(&root, std::slice::from_ref(&s1), &outcomes, &with_file));
        let missing = HashMap::new();
        assert!(KillerCache::needs_tree_fp_for_record(&root, &[s1], &outcomes, &missing));

        let _ = fs::remove_dir_all(&root);
    }
}
