use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use rayon::prelude::*;
use ub_runtime::{
    CacheDecoder, CacheEncoder, FileStamp, load_cache_file, repo_cache_path, save_cache_file,
};

use crate::discover::RepoFile;
use crate::exports::extract_exports_from_units;
use crate::imports::{ProjectResolver, ResolvedImport, extract_imports_from_units};
use crate::model::{ExportedSymbol, IndexedFile, RawImport, SymbolKind};
use crate::parser::parse_units;

const INDEX_CACHE_TOOL: &str = "ub-check-index";
const INDEX_CACHE_VERSION: u32 = 1;
const MAX_CACHED_FILES: usize = 500_000;
const MAX_ITEMS_PER_FILE: usize = 50_000;

/// Resolved outgoing dependency edge from one repository file to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEdge {
    pub target: String,
    pub line: usize,
    pub is_type_only: bool,
}

/// Shared multi-language import/export index backed by a single `UBC1` repository cache.
#[derive(Debug, Clone)]
pub struct RepoIndex {
    pub files: BTreeMap<String, RepoFile>,
    pub indexed: HashMap<String, IndexedFile>,
    pub forward: HashMap<String, Vec<ResolvedEdge>>,
    pub reverse: HashMap<String, Vec<String>>,
    pub unresolved: HashMap<String, Vec<(String, usize)>>,
    pub resolver: ProjectResolver,
    pub cache_hits: usize,
    pub cache_misses: usize,
}

fn encode_index_cache(entries: &BTreeMap<String, IndexedFile>) -> Vec<u8> {
    let mut enc = CacheEncoder::new();
    let count = entries.len().min(MAX_CACHED_FILES);
    enc.write_usize(count);
    for (rel, item) in entries.iter().take(count) {
        enc.write_str(rel);
        enc.write_str(&item.language);
        enc.write_bool(item.is_test);
        enc.write_stamp(item.stamp);

        enc.write_usize(item.raw_imports.len());
        for imp in &item.raw_imports {
            enc.write_str(&imp.specifier);
            enc.write_usize(imp.line);
            enc.write_bool(imp.is_type_only);
            enc.write_bool(imp.is_mod_decl);
        }

        enc.write_usize(item.exports.len());
        for sym in &item.exports {
            enc.write_str(&sym.name);
            enc.write_u8(sym.kind.as_u8());
            enc.write_usize(sym.line);
            enc.write_opt_usize(sym.arity);
            enc.write_raw_str(&sym.signature);
        }
    }
    enc.finish(INDEX_CACHE_VERSION)
}

fn decode_index_cache(bytes: &[u8]) -> Option<HashMap<String, IndexedFile>> {
    let mut dec = CacheDecoder::new(bytes, INDEX_CACHE_VERSION)?;
    let count = dec.read_usize()?;
    if count > MAX_CACHED_FILES {
        return None;
    }
    let mut out = HashMap::with_capacity(count.min(65_536));
    for _ in 0..count {
        let rel_posix = dec.read_str()?.to_string();
        let language = dec.read_str()?.to_string();
        let is_test = dec.read_bool()?;
        let stamp = dec.read_stamp()?;

        let imp_count = dec.read_usize()?;
        if imp_count > MAX_ITEMS_PER_FILE {
            return None;
        }
        let mut raw_imports = Vec::with_capacity(imp_count.min(256));
        for _ in 0..imp_count {
            let specifier = dec.read_str()?.to_string();
            let line = dec.read_usize()?;
            let is_type_only = dec.read_bool()?;
            let is_mod_decl = dec.read_bool()?;
            raw_imports.push(RawImport {
                specifier,
                line,
                is_type_only,
                is_mod_decl,
            });
        }

        let exp_count = dec.read_usize()?;
        if exp_count > MAX_ITEMS_PER_FILE {
            return None;
        }
        let mut exports = Vec::with_capacity(exp_count.min(256));
        for _ in 0..exp_count {
            let name = dec.read_str()?.to_string();
            let kind = SymbolKind::from_u8(dec.read_u8()?)?;
            let line = dec.read_usize()?;
            let arity = dec.read_opt_usize()?;
            let signature = dec.read_raw_str()?.to_string();
            exports.push(ExportedSymbol {
                name,
                kind,
                line,
                arity,
                signature,
            });
        }

        out.insert(
            rel_posix.clone(),
            IndexedFile {
                rel_posix,
                language,
                is_test,
                stamp,
                raw_imports,
                exports,
            },
        );
    }
    if !dec.is_eof() {
        return None;
    }
    Some(out)
}

impl RepoIndex {
    /// Build a full repository import/export index using `UBC1` caching when `use_cache` is true.
    pub fn build(root: &Path, files: Vec<RepoFile>, use_cache: bool) -> Self {
        let resolver = ProjectResolver::load(root, &files);
        let cache_path =
            use_cache.then(|| repo_cache_path(INDEX_CACHE_TOOL, INDEX_CACHE_VERSION, root));
        let prior = cache_path
            .as_deref()
            .and_then(load_cache_file)
            .and_then(|bytes| decode_index_cache(&bytes))
            .unwrap_or_default();

        struct ParsedItem {
            indexed: IndexedFile,
            was_miss: bool,
        }

        let parsed: Vec<ParsedItem> = files
            .par_iter()
            .map(|rf| {
                let stamp = if use_cache {
                    FileStamp::from_paths(&rf.abs_path, 0, 0)
                } else {
                    None
                };
                if use_cache
                    && let Some(st) = stamp
                    && let Some(cached) = prior.get(&rf.rel_posix)
                    && cached.stamp == st
                {
                    return ParsedItem {
                        indexed: cached.clone(),
                        was_miss: false,
                    };
                }
                let source = std::fs::read_to_string(&rf.abs_path).unwrap_or_default();
                let units = parse_units(&source, rf.language, &rf.rel_posix);
                let raw_imports = extract_imports_from_units(&units, &source);
                let exports = extract_exports_from_units(&units, &source);
                ParsedItem {
                    indexed: IndexedFile {
                        rel_posix: rf.rel_posix.clone(),
                        language: rf.language.to_string(),
                        is_test: rf.is_test,
                        stamp: stamp.unwrap_or(FileStamp {
                            mtime_ns: 0,
                            size: 0,
                            extra_mtime_ns: 0,
                            extra_size: 0,
                        }),
                        raw_imports,
                        exports,
                    },
                    was_miss: true,
                }
            })
            .collect();

        let cache_hits = parsed.iter().filter(|p| !p.was_miss).count();
        let cache_misses = parsed.len().saturating_sub(cache_hits);

        let mut file_map = BTreeMap::new();
        for rf in files {
            file_map.insert(rf.rel_posix.clone(), rf);
        }

        let mut indexed = HashMap::with_capacity(parsed.len());
        let mut cache_map = BTreeMap::new();
        for item in parsed {
            if use_cache {
                cache_map.insert(item.indexed.rel_posix.clone(), item.indexed.clone());
            }
            indexed.insert(item.indexed.rel_posix.clone(), item.indexed);
        }

        if let Some(path) = cache_path
            && (cache_misses > 0 || prior.len() != cache_map.len())
        {
            save_cache_file(&path, &encode_index_cache(&cache_map));
        }

        let mut forward: HashMap<String, Vec<ResolvedEdge>> = HashMap::new();
        let mut reverse_sets: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut unresolved: HashMap<String, Vec<(String, usize)>> = HashMap::new();

        for rel in file_map.keys() {
            let Some(item) = indexed.get(rel) else {
                continue;
            };
            let mut edges = Vec::new();
            let mut bad = Vec::new();
            for raw in &item.raw_imports {
                match resolver.resolve_import(&item.rel_posix, &item.language, raw) {
                    ResolvedImport::Internal(target) => {
                        if target != item.rel_posix {
                            reverse_sets
                                .entry(target.clone())
                                .or_default()
                                .insert(item.rel_posix.clone());
                            edges.push(ResolvedEdge {
                                target,
                                line: raw.line,
                                is_type_only: raw.is_type_only,
                            });
                        }
                    }
                    ResolvedImport::External => {}
                    ResolvedImport::UnresolvedLocal(spec) => {
                        bad.push((spec, raw.line));
                    }
                }
            }
            if !edges.is_empty() {
                forward.insert(item.rel_posix.clone(), edges);
            }
            if !bad.is_empty() {
                unresolved.insert(item.rel_posix.clone(), bad);
            }
        }

        let reverse = reverse_sets
            .into_iter()
            .map(|(k, set)| (k, set.into_iter().collect()))
            .collect();

        Self {
            files: file_map,
            indexed,
            forward,
            reverse,
            unresolved,
            resolver,
            cache_hits,
            cache_misses,
        }
    }

    pub fn importers_of(&self, rel: &str) -> Vec<String> {
        self.reverse.get(rel).cloned().unwrap_or_default()
    }

    pub fn transitive_importers_of(&self, rel: &str) -> Vec<String> {
        let mut visited: HashSet<String> = HashSet::new();
        let mut stack = vec![rel.to_string()];
        while let Some(cur) = stack.pop() {
            let Some(importers) = self.reverse.get(&cur) else {
                continue;
            };
            for imp in importers {
                if imp != rel && visited.insert(imp.clone()) {
                    stack.push(imp.clone());
                }
            }
        }
        let mut sorted: Vec<String> = visited.into_iter().collect();
        sorted.sort();
        sorted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover::walk_repo_files;

    #[test]
    fn builds_and_reuses_ubc1_cache_with_zero_misses_on_warm_hit() {
        let dir = std::env::temp_dir().join(format!(
            "ub_check_index_cache_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.ts"), "export function alpha(x: number) { return x; }\n").unwrap();
        std::fs::write(dir.join("src/b.ts"), "import { alpha } from './a';\nexport const beta = alpha(1);\n").unwrap();

        let files = walk_repo_files(&dir, &[]);
        let cold = RepoIndex::build(&dir, files.clone(), true);
        assert_eq!(cold.cache_misses, 2);
        assert_eq!(cold.importers_of("src/a.ts"), vec!["src/b.ts".to_string()]);

        let warm = RepoIndex::build(&dir, files, true);
        assert_eq!(warm.cache_hits, 2);
        assert_eq!(warm.cache_misses, 0);
        assert_eq!(warm.importers_of("src/a.ts"), vec!["src/b.ts".to_string()]);

        let cache_file = repo_cache_path(INDEX_CACHE_TOOL, INDEX_CACHE_VERSION, &dir);
        let _ = std::fs::remove_file(cache_file);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
