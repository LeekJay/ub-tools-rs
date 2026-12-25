//! Lightweight tree-sitter hit-probe instrumentation for baseline per-test coverage routing.
//!
//! Instruments target source file(s) ONLY during the baseline run so Vitest captures exactly
//! which `(spec, testId)` cases execute each selected mutation site with near-zero runtime
//! overhead and 100% soundness (conservative fallback for any unprobed site).

use std::collections::{BTreeMap, HashMap};

use tree_sitter::{Node, Parser};

use crate::model::Site;
use crate::sites::grammar_for;

/// Probe instrumentation result for one target source file.
#[derive(Debug, Clone)]
pub struct ProbePlan {
    /// Instrumented source bytes to place in `worker-0` ONLY during baseline.
    pub instrumented: Vec<u8>,
    /// For each selected site index `i`, the probe ID that covers it (`None` = unprobed, must run all specs).
    pub site_probe_ids: Vec<Option<usize>>,
    /// For each selected site index `i`, whether baseline infection probing is sound (true only for wrapped schemata operators).
    pub site_infection_sound: Vec<bool>,
    /// Number of unique probe points injected.
    pub probe_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ProbeHost {
    /// Insert `;globalThis.__MUTATOR_HIT__?.(id);` immediately before `byte_offset`.
    BeforeStatement(usize),
    /// Wrap expression span `start..end` as `(globalThis.__MUTATOR_HIT__?.(id),(<expr>))`.
    WrapExpr(usize, usize),
}

pub(crate) fn ts_language(grammar: &str) -> Option<tree_sitter::Language> {
    match grammar {
        "typescript" => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "tsx" => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
        "javascript" => Some(tree_sitter_javascript::LANGUAGE.into()),
        _ => None,
    }
}

fn is_statement_container(kind: &str) -> bool {
    matches!(
        kind,
        "statement_block" | "program" | "switch_case" | "switch_default"
    )
}

fn is_skippable_statement_host(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "generator_function_declaration"
            | "class_declaration"
            | "abstract_class_declaration"
            | "import_statement"
            | "interface_declaration"
            | "type_alias_declaration"
            | "ambient_declaration"
            | "comment"
            | "{"
            | "}"
            | ";"
            | ":"
            | "case"
            | "default"
    )
}

/// Walk from `root` to the deepest node spanning `[start, end)`, collecting ancestors.
fn ancestor_chain<'a>(root: Node<'a>, start: usize, end: usize) -> Vec<Node<'a>> {
    let mut chain = Vec::new();
    let mut current = root;
    loop {
        if current.start_byte() > start || current.end_byte() < end {
            break;
        }
        chain.push(current);
        let mut next = None;
        let mut cursor = current.walk();
        for child in current.children(&mut cursor) {
            if child.start_byte() <= start && child.end_byte() >= end {
                next = Some(child);
                break;
            }
        }
        match next {
            Some(child) if child.id() != current.id() => current = child,
            _ => break,
        }
    }
    chain
}

fn match_concise_arrow(
    parent: Node<'_>,
    node: Node<'_>,
    site_start: usize,
    site_end: usize,
) -> Option<ProbeHost> {
    if parent.kind() != "arrow_function" {
        return None;
    }
    let body = parent.child_by_field_name("body")?;
    let is_expr_body = body.id() == node.id()
        && body.kind() != "statement_block"
        && body.start_byte() <= site_start
        && body.end_byte() >= site_end;
    is_expr_body.then(|| ProbeHost::WrapExpr(body.start_byte(), body.end_byte()))
}

fn wraps_hoisted_declaration(node: Node<'_>) -> bool {
    if node.kind() != "export_statement" {
        return false;
    }
    let mut cur = node.walk();
    node.children(&mut cur).any(|c| {
        matches!(
            c.kind(),
            "function_declaration"
                | "generator_function_declaration"
                | "class_declaration"
                | "abstract_class_declaration"
        )
    })
}

fn is_switch_case_value(parent: Node<'_>, node: Node<'_>) -> bool {
    parent.kind() == "switch_case"
        && parent
            .child_by_field_name("value")
            .is_some_and(|v| v.id() == node.id())
}

fn pick_probe_host(chain: &[Node<'_>], site_start: usize, site_end: usize) -> Option<ProbeHost> {
    if chain.len() < 2 {
        return None;
    }
    for idx in (1..chain.len()).rev() {
        let node = chain[idx];
        let parent = chain[idx - 1];
        if let Some(host) = match_concise_arrow(parent, node, site_start, site_end) {
            return Some(host);
        }
        if !is_statement_container(parent.kind())
            || is_skippable_statement_host(node.kind())
            || is_switch_case_value(parent, node)
        {
            continue;
        }
        if wraps_hoisted_declaration(node) {
            return None;
        }
        return Some(ProbeHost::BeforeStatement(node.start_byte()));
    }
    None
}

struct ProbeEditIndex {
    closes: BTreeMap<usize, Vec<usize>>,
    stmt_inserts: BTreeMap<usize, Vec<usize>>,
    opens: BTreeMap<usize, Vec<(usize, usize)>>,
}

impl ProbeEditIndex {
    fn from_hosts(hosts: &[(ProbeHost, usize)]) -> Self {
        let mut idx = Self {
            closes: BTreeMap::new(),
            stmt_inserts: BTreeMap::new(),
            opens: BTreeMap::new(),
        };
        for &(host, probe_id) in hosts {
            match host {
                ProbeHost::BeforeStatement(pos) => idx.stmt_inserts.entry(pos).or_default().push(probe_id),
                ProbeHost::WrapExpr(start, end) => {
                    idx.opens.entry(start).or_default().push((end, probe_id));
                    idx.closes.entry(end).or_default().push(start);
                }
            }
        }
        idx
    }

    fn cut_points(&self) -> Vec<usize> {
        let mut pts: Vec<usize> = self
            .closes
            .keys()
            .chain(self.stmt_inserts.keys())
            .chain(self.opens.keys())
            .copied()
            .collect();
        pts.sort_unstable();
        pts.dedup();
        pts
    }

    fn emit_at(&self, pos: usize, out: &mut Vec<u8>) {
        if let Some(starts) = self.closes.get(&pos) {
            for _ in starts {
                out.extend_from_slice(b"))");
            }
        }
        if let Some(ids) = self.stmt_inserts.get(&pos) {
            for id in ids {
                out.extend_from_slice(format!(";globalThis.__MUTATOR_HIT__?.({id});").as_bytes());
            }
        }
        if let Some(entries) = self.opens.get(&pos) {
            let mut sorted = entries.clone();
            sorted.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for (_, id) in sorted {
                out.extend_from_slice(format!("(globalThis.__MUTATOR_HIT__?.({id}),(").as_bytes());
            }
        }
    }
}

fn apply_probe_edits(source: &[u8], hosts: &[(ProbeHost, usize)]) -> Vec<u8> {
    let index = ProbeEditIndex::from_hosts(hosts);
    let mut out = Vec::with_capacity(source.len() + hosts.len() * 44);
    let mut cursor = 0usize;
    for pos in index.cut_points() {
        let clamped = pos.min(source.len());
        if clamped > cursor {
            out.extend_from_slice(&source[cursor..clamped]);
            cursor = clamped;
        }
        index.emit_at(pos, &mut out);
    }
    if cursor < source.len() {
        out.extend_from_slice(&source[cursor..]);
    }
    out
}

/// Target source file metadata for shared multi-file batch baseline probing.
#[derive(Debug, Clone)]
pub struct BatchProbeTarget {
    pub rel: String,
    pub original: Vec<u8>,
    pub language: &'static str,
    pub selected: Vec<Site>,
}

/// Multi-file batch probe plan assigning globally disjoint probe IDs across all files in a batch.
#[derive(Debug, Default, Clone)]
pub struct BatchProbePlan {
    pub plans: HashMap<String, ProbePlan>,
}

impl BatchProbePlan {
    /// Build disjoint probe plans for every instrumentable file in `targets`.
    pub fn build(targets: &[BatchProbeTarget]) -> Self {
        let mut plans = HashMap::new();
        let mut next_offset = 0usize;
        for target in targets {
            if let Some(plan) = instrument_source_for_probes_with_offset(
                &target.original,
                target.language,
                &target.rel,
                &target.selected,
                next_offset,
            ) {
                next_offset += plan.probe_count;
                plans.insert(target.rel.clone(), plan);
            }
        }
        Self { plans }
    }
}

fn parse_probe_trees(original: &[u8], language: &str, path: &str) -> Option<Vec<tree_sitter::Tree>> {
    let source_str = std::str::from_utf8(original).ok()?;
    if language == "vue" {
        let (data, blocks) = crapper_lib::languages::vue::extract_script_blocks(source_str);
        if blocks.is_empty() {
            return None;
        }
        let trees: Vec<_> = blocks
            .into_iter()
            .filter_map(|block| {
                crapper_lib::languages::treesitter::parse_range(&data, block.grammar, block.span).ok()
            })
            .collect();
        return (!trees.is_empty()).then_some(trees);
    }
    let grammar = grammar_for(language, path);
    let lang = ts_language(&grammar)?;
    let mut parser = Parser::new();
    parser.set_language(&lang).ok()?;
    Some(vec![parser.parse(original, None)?])
}

fn assign_probe_hosts(
    trees: &[tree_sitter::Tree],
    selected: &[Site],
    id_offset: usize,
) -> (Vec<(ProbeHost, usize)>, Vec<Option<usize>>) {
    let mut host_to_id: HashMap<ProbeHost, usize> = HashMap::new();
    let mut ordered_hosts: Vec<(ProbeHost, usize)> = Vec::new();
    let mut site_probe_ids: Vec<Option<usize>> = Vec::with_capacity(selected.len());

    for site in selected {
        let matched_host = trees.iter().find_map(|tree| {
            let root = tree.root_node();
            if root.start_byte() <= site.start && root.end_byte() >= site.end {
                let chain = ancestor_chain(root, site.start, site.end);
                pick_probe_host(&chain, site.start, site.end)
            } else {
                None
            }
        });
        let probe_id = matched_host.map(|host| {
            *host_to_id.entry(host).or_insert_with(|| {
                let next_id = id_offset + ordered_hosts.len();
                ordered_hosts.push((host, next_id));
                next_id
            })
        });
        site_probe_ids.push(probe_id);
    }
    (ordered_hosts, site_probe_ids)
}

/// Build an instrumented copy of `original` with hit probes starting at `id_offset`.
pub fn instrument_source_for_probes_with_offset(
    original: &[u8],
    language: &str,
    path: &str,
    selected: &[Site],
    id_offset: usize,
) -> Option<ProbePlan> {
    if selected.is_empty() || !matches!(language, "typescript" | "vue") {
        return None;
    }
    let trees = parse_probe_trees(original, language, path)?;
    let (ordered_hosts, site_probe_ids) = assign_probe_hosts(&trees, selected, id_offset);
    if ordered_hosts.is_empty() {
        return None;
    }
    let instrumented = apply_probe_edits(original, &ordered_hosts);
    let site_infection_sound = vec![false; site_probe_ids.len()];
    Some(ProbePlan {
        instrumented,
        site_probe_ids,
        site_infection_sound,
        probe_count: ordered_hosts.len(),
    })
}

/// Build an instrumented copy of `original` with hit probes covering `selected` sites.
/// Returns `None` if `language` is not JS/TS/Vue or parsing fails.
pub fn instrument_source_for_probes(
    original: &[u8],
    language: &str,
    path: &str,
    selected: &[Site],
) -> Option<ProbePlan> {
    instrument_source_for_probes_with_offset(original, language, path, selected, 0)
}

/// Embedded Vitest setupFile content injected ONLY during baseline probe runs.
pub const PROBE_SETUP_SCRIPT: &str = r#"import { beforeEach, afterEach, onTestFinished } from 'vitest';

const g = globalThis;
const moduleHits = new Set();
const moduleInfects = new Set();
let testHits = null;
let testInfects = null;

g.__MUTATOR_HIT__ = (id) => {
  if (testHits !== null) {
    testHits.add(id);
  } else {
    moduleHits.add(id);
  }
};

g.__MUTATOR_INFECT__ = (id) => {
  if (testInfects !== null) {
    testInfects.add(id);
  } else {
    moduleInfects.add(id);
  }
};

function mergeMetaIds(meta, key, set) {
  if (!set || set.size === 0) return;
  const prev = Array.isArray(meta[key]) ? meta[key] : [];
  const merged = new Set(prev);
  for (const id of set) merged.add(id);
  meta[key] = Array.from(merged);
}

function flushHits(ctx) {
  const hits = testHits;
  const infects = testInfects;
  testHits = null;
  testInfects = null;
  if (ctx && ctx.task && ctx.task.meta) {
    ctx.task.meta.__mutProbeRan = true;
    mergeMetaIds(ctx.task.meta, '__mutHits', hits);
    mergeMetaIds(ctx.task.meta, '__mutInfects', infects);
    mergeMetaIds(ctx.task.meta, '__mutModuleHits', moduleHits);
    mergeMetaIds(ctx.task.meta, '__mutModuleInfects', moduleInfects);
  }
}

let hasOnTestFinished = typeof onTestFinished === 'function';

beforeEach((ctx) => {
  testHits = new Set();
  testInfects = new Set();
  if (hasOnTestFinished) {
    onTestFinished((finishedCtx) => flushHits(finishedCtx || ctx));
  }
});

if (!hasOnTestFinished) {
  afterEach((ctx) => {
    if (testHits !== null || testInfects !== null) {
      flushHits(ctx);
    }
  });
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sites::discover_raw;

    fn sites_from_raw(source: &str, lang: &str, path: &str) -> Vec<Site> {
        discover_raw(source, lang, path)
            .unwrap()
            .into_iter()
            .enumerate()
            .map(|(i, raw)| Site {
                file: path.to_string(),
                namespace: "ns".to_string(),
                form_id: "defn/f".to_string(),
                name: "f".to_string(),
                line: raw.line,
                start: raw.start,
                end: raw.end,
                original: raw.original,
                mutant: raw.mutant,
                category: raw.category,
                mutation_id: format!("m{i}"),
                anchor_line: raw.anchor_line,
            })
            .collect()
    }

    #[test]
    fn instruments_ts_statements_and_concise_arrows_without_syntax_errors() {
        let src = r#"export const FLAG = true
export function check(items: number[], min: number): number[] {
  if (min <= 0) return []
  return items.filter(x => x > min && x !== 1)
}
"#;
        let sites = sites_from_raw(src, "typescript", "src/check.ts");
        assert!(sites.len() >= 5);
        let plan = instrument_source_for_probes(src.as_bytes(), "typescript", "src/check.ts", &sites)
            .expect("probe plan");
        assert!(plan.site_probe_ids.iter().all(Option::is_some));
        let text = String::from_utf8(plan.instrumented).unwrap();
        assert!(text.contains("__MUTATOR_HIT__"));

        // Verify tree-sitter re-parses the instrumented TypeScript with zero syntax errors.
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .unwrap();
        let tree = parser.parse(&text, None).unwrap();
        assert!(!tree.root_node().has_error(), "instrumented TS had syntax error:\n{text}");
    }

    #[test]
    fn instruments_vue_sfc_script_setup_cleanly() {
        let vue = r#"<template>
  <div>{{ show }}</div>
</template>
<script setup lang="ts">
import { computed, ref } from 'vue'
const count = ref(0)
const show = computed(() => count.value > 0 && count.value !== 1)
function inc(flag: boolean): number {
  if (!flag) return 0
  return count.value + 1
}
</script>
"#;
        let sites = sites_from_raw(vue, "vue", "src/Modal.vue");
        assert!(sites.len() >= 5);
        let plan = instrument_source_for_probes(vue.as_bytes(), "vue", "src/Modal.vue", &sites)
            .expect("vue probe plan");
        assert!(plan.site_probe_ids.iter().all(Option::is_some));
        let text = String::from_utf8(plan.instrumented).unwrap();
        assert!(text.starts_with("<template>"));
        assert!(text.contains("__MUTATOR_HIT__"));

        let (data, blocks) = crapper_lib::languages::vue::extract_script_blocks(&text);
        assert_eq!(blocks.len(), 1);
        let tree =
            crapper_lib::languages::treesitter::parse_range(&data, blocks[0].grammar, blocks[0].span)
                .unwrap();
        assert!(!tree.root_node().has_error(), "instrumented Vue script had syntax error:\n{text}");
    }

    #[test]
    fn batch_probe_plan_assigns_disjoint_probe_ids_across_files() {
        let src_a = "export function a(x: number) { return x > 0 }\n";
        let src_b = "export function b(y: number) { return y + 1 }\n";
        let targets = vec![
            BatchProbeTarget {
                rel: "src/a.ts".into(),
                original: src_a.as_bytes().to_vec(),
                language: "typescript",
                selected: sites_from_raw(src_a, "typescript", "src/a.ts"),
            },
            BatchProbeTarget {
                rel: "src/b.ts".into(),
                original: src_b.as_bytes().to_vec(),
                language: "typescript",
                selected: sites_from_raw(src_b, "typescript", "src/b.ts"),
            },
        ];
        let batch = BatchProbePlan::build(&targets);
        let plan_a = batch.plans.get("src/a.ts").expect("plan a");
        let plan_b = batch.plans.get("src/b.ts").expect("plan b");
        let ids_a: std::collections::HashSet<usize> = plan_a.site_probe_ids.iter().flatten().copied().collect();
        let ids_b: std::collections::HashSet<usize> = plan_b.site_probe_ids.iter().flatten().copied().collect();
        assert!(!ids_a.is_empty() && !ids_b.is_empty());
        assert!(ids_a.is_disjoint(&ids_b), "batch probe IDs must be disjoint: {ids_a:?} vs {ids_b:?}");
    }
}
