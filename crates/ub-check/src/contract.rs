use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use crate::discover::RepoFile;
use crate::exports::extract_exports;
use crate::imports::ResolvedImport;
use crate::index::RepoIndex;
use crate::model::{CheckDirection, ExportedSymbol, Finding, Severity, SymbolKind};

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// True when `source` mentions `ident` at word boundaries (using method tail for `Type.Method`).
pub fn file_mentions_identifier(source: &str, ident: &str) -> bool {
    let needle = ident.rsplit('.').next().unwrap_or(ident);
    if needle.is_empty() {
        return false;
    }
    let bytes = source.as_bytes();
    for (idx, _) in source.match_indices(needle) {
        let left_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let right = idx + needle.len();
        let right_ok = right >= bytes.len() || !is_ident_byte(bytes[right]);
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

/// Heuristic for repository/crate/package entrypoints whose exports are externally consumed.
pub fn is_entrypoint_file(rel: &str) -> bool {
    if !rel.contains('/') {
        return true;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let stem = name.split('.').next().unwrap_or(name);
    matches!(
        name,
        "lib.rs" | "mod.rs" | "__init__.py"
    ) || matches!(stem, "main" | "index" | "cli" | "app" | "server")
}

fn push_unresolved_findings(index: &RepoIndex, rel: &str, out: &mut Vec<Finding>) {
    let Some(bad) = index.unresolved.get(rel) else {
        return;
    };
    for (spec, line) in bad {
        out.push(Finding {
            direction: CheckDirection::Contract,
            rule: "contract.broken_import".to_string(),
            severity: Severity::Error,
            file: rel.to_string(),
            line: *line,
            end_line: *line,
            message: format!("local import `{spec}` does not resolve to any repository file"),
            related: Vec::new(),
        });
    }
}

fn find_referencing_importers(
    root: &Path,
    importers: &[String],
    changed_set: &HashSet<&str>,
    symbol_name: &str,
    reader_cache: &mut HashMap<String, String>,
) -> Vec<String> {
    let mut hits = Vec::new();
    for imp_rel in importers {
        if changed_set.contains(imp_rel.as_str()) {
            continue;
        }
        let text = reader_cache
            .entry(imp_rel.clone())
            .or_insert_with(|| std::fs::read_to_string(root.join(imp_rel)).unwrap_or_default());
        if file_mentions_identifier(text, symbol_name) {
            hits.push(imp_rel.clone());
        }
    }
    hits
}

struct ImpactContext<'a> {
    root: &'a Path,
    direct_importers: &'a [String],
    changed_set: &'a HashSet<&'a str>,
    reader_cache: &'a mut HashMap<String, String>,
}

fn resolve_impact(ctx: &mut ImpactContext<'_>, symbol_name: &str) -> (Severity, Vec<String>) {
    let refs = find_referencing_importers(
        ctx.root,
        ctx.direct_importers,
        ctx.changed_set,
        symbol_name,
        ctx.reader_cache,
    );
    if refs.is_empty() {
        (Severity::Warning, ctx.direct_importers.to_vec())
    } else {
        (Severity::Error, refs)
    }
}

fn check_modified_file_exports(
    rf: &RepoFile,
    base_src: &str,
    head_item: &crate::model::IndexedFile,
    ctx: &mut ImpactContext<'_>,
    out: &mut Vec<Finding>,
) {
    let base_exports = extract_exports(base_src, rf.language, &rf.rel_posix);
    if base_exports.is_empty() {
        return;
    }
    let head_by_key: HashMap<(&str, SymbolKind), &ExportedSymbol> = head_item
        .exports
        .iter()
        .map(|s| ((s.name.as_str(), s.kind), s))
        .collect();
    let head_names: HashSet<&str> = head_item.exports.iter().map(|s| s.name.as_str()).collect();

    for base_sym in &base_exports {
        let key = (base_sym.name.as_str(), base_sym.kind);
        if let Some(head_sym) = head_by_key.get(&key) {
            if let (Some(b_arity), Some(h_arity)) = (base_sym.arity, head_sym.arity)
                && b_arity != h_arity
            {
                let (severity, related) = resolve_impact(ctx, &base_sym.name);
                out.push(Finding {
                    direction: CheckDirection::Contract,
                    rule: "contract.arity_changed".to_string(),
                    severity,
                    file: rf.rel_posix.clone(),
                    line: head_sym.line,
                    end_line: head_sym.line,
                    message: format!(
                        "exported {} `{}` changed parameter count from {b_arity} to {h_arity}",
                        base_sym.kind.label(),
                        base_sym.name
                    ),
                    related,
                });
            } else if base_sym.signature != head_sym.signature {
                out.push(Finding {
                    direction: CheckDirection::Contract,
                    rule: "contract.signature_changed".to_string(),
                    severity: Severity::Warning,
                    file: rf.rel_posix.clone(),
                    line: head_sym.line,
                    end_line: head_sym.line,
                    message: format!(
                        "exported {} `{}` changed signature (`{}` -> `{}`)",
                        base_sym.kind.label(),
                        base_sym.name,
                        base_sym.signature,
                        head_sym.signature
                    ),
                    related: ctx.direct_importers.to_vec(),
                });
            }
        } else if !head_names.contains(base_sym.name.as_str()) {
            let (severity, related) = resolve_impact(ctx, &base_sym.name);
            out.push(Finding {
                direction: CheckDirection::Contract,
                rule: "contract.removed_export".to_string(),
                severity,
                file: rf.rel_posix.clone(),
                line: base_sym.line,
                end_line: base_sym.line,
                message: format!(
                    "removed exported {} `{}`",
                    base_sym.kind.label(),
                    base_sym.name
                ),
                related,
            });
        }
    }
}

fn collect_deleted_importers(
    index: &RepoIndex,
    deleted_files: &[RepoFile],
    deleted_set: &HashSet<&str>,
) -> HashMap<String, Vec<String>> {
    if deleted_files.is_empty() {
        return HashMap::new();
    }
    let del_resolver = index.resolver.with_extra_files(deleted_files);
    let mut by_deleted: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (rel, item) in &index.indexed {
        if deleted_set.contains(rel.as_str()) {
            continue;
        }
        for raw in &item.raw_imports {
            if let ResolvedImport::Internal(target) =
                del_resolver.resolve_import(rel, &item.language, raw)
                && deleted_set.contains(target.as_str())
            {
                by_deleted.entry(target).or_default().insert(rel.clone());
            }
        }
    }
    by_deleted
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect()
}

/// Run `contract` in Incremental mode over changed and deleted files.
pub fn run_incremental(
    root: &Path,
    index: &RepoIndex,
    changed_files: &[RepoFile],
    deleted_files: &[RepoFile],
    base_contents: &HashMap<String, String>,
) -> (Vec<Finding>, usize) {
    let mut out = Vec::new();
    let changed_set: HashSet<&str> = changed_files.iter().map(|f| f.rel_posix.as_str()).collect();
    let deleted_set: HashSet<&str> = deleted_files.iter().map(|f| f.rel_posix.as_str()).collect();
    let mut reader_cache: HashMap<String, String> = HashMap::new();
    let mut scanned = 0usize;

    for rf in changed_files {
        scanned += 1;
        push_unresolved_findings(index, &rf.rel_posix, &mut out);
        if rf.is_test {
            continue;
        }
        let (Some(base_src), Some(head_item)) = (
            base_contents.get(&rf.rel_posix),
            index.indexed.get(&rf.rel_posix),
        ) else {
            continue;
        };
        let direct_importers: Vec<String> = index
            .importers_of(&rf.rel_posix)
            .into_iter()
            .filter(|imp| !deleted_set.contains(imp.as_str()))
            .collect();
        let mut ctx = ImpactContext {
            root,
            direct_importers: &direct_importers,
            changed_set: &changed_set,
            reader_cache: &mut reader_cache,
        };
        check_modified_file_exports(rf, base_src, head_item, &mut ctx, &mut out);
    }

    let deleted_importers = collect_deleted_importers(index, deleted_files, &deleted_set);

    for del in deleted_files {
        if del.is_test {
            continue;
        }
        scanned += 1;
        let Some(base_src) = base_contents.get(&del.rel_posix) else {
            continue;
        };
        let base_exports = extract_exports(base_src, del.language, &del.rel_posix);
        if base_exports.is_empty() {
            continue;
        }
        let mut live_importers: BTreeSet<String> = index
            .importers_of(&del.rel_posix)
            .into_iter()
            .filter(|imp| !deleted_set.contains(imp.as_str()))
            .collect();
        if let Some(extra) = deleted_importers.get(&del.rel_posix) {
            live_importers.extend(extra.iter().cloned());
        }
        let live_importers: Vec<String> = live_importers.into_iter().collect();
        let severity = if live_importers.is_empty() {
            Severity::Warning
        } else {
            Severity::Error
        };
        out.push(Finding {
            direction: CheckDirection::Contract,
            rule: "contract.deleted_export_file".to_string(),
            severity,
            file: del.rel_posix.clone(),
            line: 1,
            end_line: 1,
            message: format!(
                "deleted file exported {} symbol(s); {} live importer(s) found",
                base_exports.len(),
                live_importers.len()
            ),
            related: live_importers,
        });
    }

    (out, scanned)
}

/// Run `contract` across the entire repository index.
pub fn run_full(index: &RepoIndex) -> (Vec<Finding>, usize) {
    let mut out = Vec::new();
    let mut scanned = 0usize;

    for (rel, rf) in &index.files {
        scanned += 1;
        push_unresolved_findings(index, rel, &mut out);
        if rf.is_test || is_entrypoint_file(rel) {
            continue;
        }
        let has_importers = index
            .reverse
            .get(rel)
            .is_some_and(|imps| !imps.is_empty());
        if has_importers {
            continue;
        }
        let Some(item) = index.indexed.get(rel) else {
            continue;
        };
        for sym in &item.exports {
            out.push(Finding {
                direction: CheckDirection::Contract,
                rule: "contract.unreferenced_export".to_string(),
                severity: Severity::Warning,
                file: rel.clone(),
                line: sym.line,
                end_line: sym.line,
                message: format!(
                    "exported {} `{}` has 0 internal importers in repository",
                    sym.kind.label(),
                    sym.name
                ),
                related: Vec::new(),
            });
        }
    }

    (out, scanned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_boundary_identifier_check_ignores_substrings() {
        assert!(!file_mentions_identifier("const valid = true;", "id"));
        assert!(file_mentions_identifier("const x = id(1);", "id"));
        assert!(file_mentions_identifier("svc.Run(ctx)", "Service.Run"));
    }
}
