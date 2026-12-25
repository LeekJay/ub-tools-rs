//! Reusable JS/TS/Vue reverse & forward import graph with `tsconfig*.json` / `vite.config.*`
//! path-alias resolution and exact `R(target) ∩ F(specs)` minimal overlay subgraph computation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rayon::prelude::*;
use regex::Regex;

use ub_runtime::FileStamp;

use crate::aliases::AliasTable;
use crate::cache::{CachedImports, ImportGraphCache};
use crate::path_util::{resolve_path, to_posix};

pub(crate) const JS_EXTENSIONS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".vue",
];

const SKIP_DIRS: &[&str] = &[
    "target",
    "dist",
    "build",
    "out",
    "coverage",
    "vendor",
    "venv",
    "__pycache__",
];

static SPECIFIER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:from|import|require)\s*\(?\s*['"](\.[^'"]*)['"]"#).expect("valid regex")
});

static ANY_SPECIFIER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:from|import|require)\s*\(?\s*['"]([^'"]+)['"]"#).expect("valid regex")
});

pub(crate) fn has_js_extension(path: &Path) -> bool {
    let text = path.to_string_lossy();
    JS_EXTENSIONS.iter().any(|ext| text.ends_with(ext))
}

fn is_skip_dir(name: &str) -> bool {
    name == "node_modules" || name.starts_with('.') || SKIP_DIRS.contains(&name)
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

fn push_if_under(path: PathBuf, root_resolved: &Path, out: &mut Vec<(PathBuf, String)>) {
    if let Some(rel) = path.strip_prefix(root_resolved).ok().map(to_posix) {
        out.push((path, rel));
    }
}

fn walk_js_sources(dir: &Path, root_resolved: &Path, in_symlink: bool, out: &mut Vec<(PathBuf, String)>) {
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
            if !is_skip_dir(&name_str) {
                walk_js_sources(&path, root_resolved, in_symlink, out);
            }
        } else if ft.is_symlink() {
            walk_symlink_entry(&path, &name_str, root_resolved, out);
        } else if ft.is_file() && has_js_extension(&path) {
            let target = if in_symlink { resolve_path(&path) } else { path };
            push_if_under(target, root_resolved, out);
        }
    }
}

fn walk_symlink_entry(
    path: &Path,
    name_str: &str,
    root_resolved: &Path,
    out: &mut Vec<(PathBuf, String)>,
) {
    if path.is_dir() {
        if !is_skip_dir(name_str) {
            walk_js_sources(path, root_resolved, true, out);
        }
    } else if path.is_file() && has_js_extension(path) {
        push_if_under(resolve_path(path), root_resolved, out);
    }
}

fn collect_js_sources_fast(root_resolved: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    walk_js_sources(root_resolved, root_resolved, false, &mut out);
    out
}

fn relative_specifiers(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for cap in SPECIFIER_RE.captures_iter(text) {
        let raw = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let stripped = raw.split(['?', '#']).next().unwrap_or(raw);
        if stripped.starts_with('.') {
            found.push(stripped.to_string());
        }
    }
    found
}

fn extract_specifiers_with_aliases(text: &str, aliases: Option<&AliasTable>) -> Vec<String> {
    if !text.contains("import") && !text.contains("from") && !text.contains("require") {
        return Vec::new();
    }
    let Some(table) = aliases.filter(|t| !t.is_empty()) else {
        return relative_specifiers(text);
    };
    let mut found = Vec::new();
    for cap in ANY_SPECIFIER_RE.captures_iter(text) {
        let raw = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let stripped = raw.split(['?', '#']).next().unwrap_or(raw);
        if stripped.starts_with('.') || table.matches_any(stripped) {
            found.push(stripped.to_string());
        }
    }
    found
}

fn push_known_candidates(norm: &str, known: &HashMap<String, String>, found: &mut HashSet<String>) {
    if !norm.is_empty()
        && let Some(canonical) = known.get(&lookup_key(norm))
    {
        found.insert(canonical.clone());
    }
    let stem = strip_js_extension_str(norm);
    for ext in JS_EXTENSIONS {
        if !stem.is_empty()
            && let Some(canonical) = known.get(&lookup_key(&format!("{stem}{ext}")))
        {
            found.insert(canonical.clone());
        }
        let idx = if stem.is_empty() {
            format!("index{ext}")
        } else {
            format!("{stem}/index{ext}")
        };
        if let Some(canonical) = known.get(&lookup_key(&idx)) {
            found.insert(canonical.clone());
        }
    }
}

fn resolve_specifiers_with_aliases(
    source_rel: &str,
    specs: &[String],
    known: &HashMap<String, String>,
    aliases: Option<&AliasTable>,
) -> HashSet<String> {
    if specs.is_empty() {
        return HashSet::new();
    }
    let parent_rel = source_rel.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
    let mut found = HashSet::new();
    for spec in specs {
        if spec.starts_with('.') {
            if let Some(norm) = resolve_relative_posix(parent_rel, spec) {
                push_known_candidates(&norm, known, &mut found);
            }
        } else if let Some(table) = aliases {
            for mapped in table.resolve_all(spec) {
                push_known_candidates(&mapped, known, &mut found);
            }
        }
    }
    found
}

struct ParsedImportSource {
    rel: String,
    stamp: Option<FileStamp>,
    specifiers: Option<Vec<String>>,
    imported: HashSet<String>,
    was_miss: bool,
}

fn parse_single_source(
    path: &Path,
    rel: &str,
    prior: Option<&ImportGraphCache>,
    canonical: &HashMap<String, String>,
    aliases: Option<&AliasTable>,
) -> Option<ParsedImportSource> {
    let stamp = prior.and_then(|_| FileStamp::from_paths(path, 0, 0));
    if let (Some(cache), Some(st)) = (prior, stamp)
        && let Some(cached_specs) = cache.get(rel, st)
    {
        let imported = resolve_specifiers_with_aliases(rel, cached_specs, canonical, aliases);
        return Some(ParsedImportSource {
            rel: rel.to_string(),
            stamp: Some(st),
            specifiers: None,
            imported,
            was_miss: false,
        });
    }
    let text = std::fs::read_to_string(path).ok()?;
    let specs = extract_specifiers_with_aliases(&text, aliases);
    let imported = resolve_specifiers_with_aliases(rel, &specs, canonical, aliases);
    Some(ParsedImportSource {
        rel: rel.to_string(),
        stamp,
        specifiers: prior.map(|_| specs),
        imported,
        was_miss: true,
    })
}

fn insert_edges(
    rel: &str,
    imported: HashSet<String>,
    forward: &mut HashMap<String, Vec<String>>,
    reverse: &mut HashMap<String, Vec<String>>,
) {
    for target in imported {
        forward
            .entry(rel.to_string())
            .or_default()
            .push(target.clone());
        reverse.entry(target).or_default().push(rel.to_string());
    }
}

fn build_edges_and_persist_cache(
    parsed: Vec<ParsedImportSource>,
    cache_path: Option<&Path>,
    prior: Option<ImportGraphCache>,
) -> (HashMap<String, Vec<String>>, HashMap<String, Vec<String>>) {
    let mut forward = HashMap::new();
    let mut reverse = HashMap::new();
    let any_miss = parsed.iter().any(|item| item.was_miss);
    let active_cacheable = parsed.iter().filter(|item| item.stamp.is_some()).count();

    let Some((path, mut cache)) = cache_path.zip(prior) else {
        for item in parsed {
            insert_edges(&item.rel, item.imported, &mut forward, &mut reverse);
        }
        return (forward, reverse);
    };
    if !any_miss && cache.len() == active_cacheable {
        for item in parsed {
            insert_edges(&item.rel, item.imported, &mut forward, &mut reverse);
        }
        return (forward, reverse);
    }

    let mut next_entries = HashMap::with_capacity(active_cacheable);
    for item in parsed {
        insert_edges(&item.rel, item.imported, &mut forward, &mut reverse);
        if let Some(st) = item.stamp {
            if let Some(specs) = item.specifiers {
                next_entries.insert(item.rel, CachedImports { stamp: st, specifiers: specs });
            } else if let Some(existing) = cache.remove(&item.rel) {
                next_entries.insert(item.rel, existing);
            }
        }
    }
    ImportGraphCache::from_entries(next_entries).save_to(path);
    (forward, reverse)
}

/// Reusable in-memory reverse & forward dependency graph for JS/TS/Vue relative and path-aliased imports.
#[derive(Debug, Default, Clone)]
pub struct ImportGraph {
    canonical: HashMap<String, String>,
    reverse: HashMap<String, Vec<String>>,
    forward: HashMap<String, Vec<String>>,
}

impl ImportGraph {
    /// Build an alias-aware import graph across all JS/TS/Vue modules under `root` in parallel.
    pub fn build(root: &Path) -> Self {
        Self::build_with_cache(root, false)
    }

    /// Build an alias-aware import graph using the per-repository specifier cache when `use_cache` is true.
    pub fn build_with_cache(root: &Path, use_cache: bool) -> Self {
        Self::build_with_aliases(root, use_cache, true)
    }

    /// Build an import graph with explicit alias-resolution toggle.
    pub fn build_with_aliases(root: &Path, use_cache: bool, enable_aliases: bool) -> Self {
        let root_resolved = resolve_path(root);
        let cache_path = if !use_cache {
            None
        } else if enable_aliases {
            Some(ub_runtime::repo_cache_path("mutator-imports", 2, &root_resolved))
        } else {
            Some(ImportGraphCache::repo_path(&root_resolved))
        };
        Self::build_with_cache_path_and_aliases(&root_resolved, cache_path.as_deref(), enable_aliases)
    }

    /// Build an alias-aware import graph backed by an explicit optional cache path.
    pub fn build_with_cache_path(root: &Path, cache_path: Option<&Path>) -> Self {
        Self::build_with_cache_path_and_aliases(root, cache_path, true)
    }

    /// Build an import graph with explicit cache path and optional path-alias resolution.
    pub fn build_with_cache_path_and_aliases(
        root: &Path,
        cache_path: Option<&Path>,
        enable_aliases: bool,
    ) -> Self {
        let root_resolved = resolve_path(root);
        let aliases = enable_aliases.then(|| AliasTable::load(&root_resolved));
        let sources = collect_js_sources_fast(&root_resolved);
        let mut canonical = HashMap::with_capacity(sources.len());
        for (_, rel) in &sources {
            canonical.insert(lookup_key(rel), rel.clone());
        }
        let prior = cache_path.map(ImportGraphCache::load_from);
        let parsed: Vec<ParsedImportSource> = sources
            .par_iter()
            .filter_map(|(path, rel)| {
                parse_single_source(path, rel, prior.as_ref(), &canonical, aliases.as_ref())
            })
            .collect();
        let (forward, reverse) = build_edges_and_persist_cache(parsed, cache_path, prior);
        Self {
            canonical,
            reverse,
            forward,
        }
    }

    /// Return relative POSIX paths of all JS/TS/Vue modules that transitively import `relative`,
    /// mapped to their shortest BFS hop distance (`1` = direct importer, `2` = 2-hop, etc.).
    pub fn importers_with_depth(&self, relative: &str) -> HashMap<String, usize> {
        let normalized = relative.replace('\\', "/");
        let trimmed = normalized.strip_prefix("./").unwrap_or(&normalized);
        if !has_js_extension(Path::new(trimmed)) {
            return HashMap::new();
        }
        let target = self
            .canonical
            .get(&lookup_key(trimmed))
            .map(String::as_str)
            .unwrap_or(trimmed);

        let mut depths = HashMap::new();
        let mut queue = VecDeque::from([(target, 0usize)]);
        while let Some((current, dist)) = queue.pop_front() {
            let Some(importers) = self.reverse.get(current) else {
                continue;
            };
            for importer in importers {
                if importer != target && !depths.contains_key(importer.as_str()) {
                    depths.insert(importer.clone(), dist + 1);
                    queue.push_back((importer.as_str(), dist + 1));
                }
            }
        }
        depths
    }

    /// Return relative POSIX paths of all JS/TS/Vue modules that transitively import `relative`.
    pub fn importers_of(&self, relative: &str) -> HashSet<String> {
        self.importers_with_depth(relative).into_keys().collect()
    }

    fn resolve_seed_specs<'a>(&'a self, spec_rels: &[String]) -> Option<Vec<&'a str>> {
        let mut seeds = Vec::with_capacity(spec_rels.len());
        for raw in spec_rels {
            let norm = raw.replace('\\', "/");
            let trimmed = norm.strip_prefix("./").unwrap_or(&norm);
            let canon = self.canonical.get(&lookup_key(trimmed))?;
            seeds.push(canon.as_str());
        }
        Some(seeds)
    }

    fn forward_reachable<'a>(&'a self, seeds: Vec<&'a str>) -> HashSet<&'a str> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        for seed in seeds {
            if visited.insert(seed) {
                queue.push_back(seed);
            }
        }
        while let Some(current) = queue.pop_front() {
            let Some(deps) = self.forward.get(current) else {
                continue;
            };
            for dep in deps {
                if visited.insert(dep.as_str()) {
                    queue.push_back(dep.as_str());
                }
            }
        }
        visited
    }

    /// Compute the exact minimal overlay importer subgraph `R(target) ∩ F(specs)`:
    /// modules that both transitively import `target_rel` (`R`) and are forward-reachable from
    /// at least one spec in `spec_rels` (`F`).
    ///
    /// Conservatively returns full `R` when `spec_rels` is empty or any entry is not an exact
    /// canonical file in the graph (such as a substring or directory Vitest filter).
    pub fn overlay_importers_for_specs(
        &self,
        target_rel: &str,
        spec_rels: &[String],
    ) -> HashSet<String> {
        let reverse_set = self.importers_of(target_rel);
        if reverse_set.is_empty() || spec_rels.is_empty() {
            return reverse_set;
        }
        let Some(seeds) = self.resolve_seed_specs(spec_rels) else {
            return reverse_set;
        };
        let forward_visited = self.forward_reachable(seeds);
        reverse_set
            .into_iter()
            .filter(|imp| forward_visited.contains(imp.as_str()))
            .collect()
    }
}

/// Relative POSIX paths of JS/TS/Vue modules that reach `relative` via relative or aliased imports.
pub fn importers_of(root: &Path, relative: &str) -> HashSet<String> {
    if !has_js_extension(Path::new(relative)) {
        return HashSet::new();
    }
    ImportGraph::build(root).importers_of(relative)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mutator_ig_{prefix}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn alias_import_graph_finds_alias_importers_and_bfs_depths() {
        let root = temp_dir("alias-bfs");
        std::fs::create_dir_all(root.join("src/domain/services/__tests__")).unwrap();
        std::fs::create_dir_all(root.join("src/renderer/src/pages/__tests__")).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "@domain/*": ["src/domain/*"], "@renderer/*": ["src/renderer/src/*"] } } }"#,
        )
        .unwrap();
        std::fs::write(root.join("src/domain/services/target.ts"), "export const v = 1;\n").unwrap();
        std::fs::write(
            root.join("src/domain/services/__tests__/target.spec.ts"),
            "import { v } from '@domain/services/target';\nvoid v;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/renderer/src/pages/view.ts"),
            "import { v } from '@domain/services/target';\nexport const w = v + 1;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/renderer/src/pages/__tests__/view.spec.ts"),
            "import { w } from '@renderer/pages/view';\nvoid w;\n",
        )
        .unwrap();

        let rel_only = ImportGraph::build_with_aliases(&root, false, false);
        assert!(rel_only.importers_of("src/domain/services/target.ts").is_empty());

        let with_aliases = ImportGraph::build(&root);
        let depths = with_aliases.importers_with_depth("src/domain/services/target.ts");
        assert_eq!(depths.get("src/domain/services/__tests__/target.spec.ts"), Some(&1));
        assert_eq!(depths.get("src/renderer/src/pages/view.ts"), Some(&1));
        assert_eq!(depths.get("src/renderer/src/pages/__tests__/view.spec.ts"), Some(&2));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn overlay_importers_for_specs_computes_exact_r_intersect_f() {
        let root = temp_dir("r-intersect-f");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/target.ts"), "export const x = 1;\n").unwrap();
        std::fs::write(root.join("src/helper.ts"), "import { x } from './target';\nexport const h = x;\n").unwrap();
        std::fs::write(root.join("src/unrelated.ts"), "import { x } from './target';\nexport const u = x;\n").unwrap();
        std::fs::write(root.join("src/deep_app.ts"), "import { u } from './unrelated';\nexport const a = u;\n").unwrap();
        std::fs::write(root.join("src/direct.spec.ts"), "import { h } from './helper';\nvoid h;\n").unwrap();
        std::fs::write(root.join("src/other.spec.ts"), "import { a } from './deep_app';\nvoid a;\n").unwrap();

        let graph = ImportGraph::build(&root);
        let full_r = graph.importers_of("src/target.ts");
        assert_eq!(full_r.len(), 5);

        let scoped = graph.overlay_importers_for_specs("src/target.ts", &["src/direct.spec.ts".into()]);
        let expected: HashSet<String> = ["src/direct.spec.ts", "src/helper.ts"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(scoped, expected);

        let fallback = graph.overlay_importers_for_specs("src/target.ts", &["direct".into()]);
        assert_eq!(fallback, full_r);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_hidden_dirs_and_build_output_dirs() {
        let root = temp_dir("skip-hidden-out");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".alma-snapshots")).unwrap();
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::write(root.join("src/target.ts"), "export const x = 1;\n").unwrap();
        std::fs::write(
            root.join("src/real.ts"),
            "import { x } from './target';\nexport const r = x;\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".alma-snapshots/ghost.ts"),
            "import { x } from '../src/target';\nvoid x;\n",
        )
        .unwrap();
        std::fs::write(
            root.join("out/bundle.js"),
            "import { x } from '../src/target';\nvoid x;\n",
        )
        .unwrap();

        let graph = ImportGraph::build(&root);
        let importers = graph.importers_of("src/target.ts");
        assert_eq!(importers, HashSet::from(["src/real.ts".to_string()]));

        let _ = std::fs::remove_dir_all(&root);
    }
}
