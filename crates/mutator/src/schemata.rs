//! In-memory AST Mutant Schemata compiler for TypeScript, JavaScript, and Vue SFC files.
//!
//! Compiles all selected mutation sites in a single source file into ONE transformed module
//! whose expressions dynamically branch on `globalThis.__vitest_worker__.providedContext.__mutator_active__`
//! (falling back to `globalThis.__MUTATOR_ACTIVE__ ?? 0`).
//!
//! Sites that cannot safely run via runtime switching are cleanly marked `FallbackInMemory` so the
//! Vite transform plugin serves exact byte-patched source in memory for just those sites:
//! - ES2020 compile-time syntax conflicts (e.g. unparenthesized `??` -> `||` inside a `??` chain)
//! - `const enum` members
//! - Top-level module-initialization expressions (evaluated once at module load outside any
//!   deferred function/method/arrow/getter/lifecycle body, plus top-level IIFEs, static blocks,
//!   static class fields, eager top-level array callbacks, and Vue `defineOptions(...)`)

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser};

use crate::model::Site;
use crate::probe::ts_language;
use crate::sites::grammar_for;

const MAX_CHAIN_ARM_BUDGET_BYTES: usize = 32 * 1024;
const MAX_AWAIT_SHORT_CIRCUIT_DEPTH: usize = 4;

const EAGER_CALLBACK_METHODS: &[&str] = &[
    "map",
    "filter",
    "reduce",
    "reduceRight",
    "forEach",
    "find",
    "findIndex",
    "some",
    "every",
    "flatMap",
    "sort",
];

/// Hoisted runtime helpers appended at the end of the transformed file / `<script>` block
/// so source line numbers above are never shifted.
pub const SCHEMATA_RUNTIME_HELPERS: &str = concat!(
    "\n;function __mut_id(){const w=globalThis.__vitest_worker__;return w&&w.providedContext&&w.providedContext.__mutator_active__!==void 0?w.providedContext.__mutator_active__:(globalThis.__MUTATOR_ACTIVE__??0);}",
    "function __mut_on(i){if(__mut_id()===i)return true;const w=globalThis.__vitest_worker__,p=w&&w.providedContext&&w.providedContext.__mutator_active_ids__;if(Array.isArray(p))return p.includes(i);const s=globalThis.__MUTATOR_ACTIVE_SET__;return !!s&&(s.has?s.has(i):!!s[i]);}",
    "function __mut_hit(i){const h=globalThis.__MUTATOR_HIT__;if(h)h(i);return __mut_on(i);}",
    "function __mut_prim(v){return v===null||(typeof v!=='object'&&typeof v!=='function');}",
    "function __mut_inf(i){const f=globalThis.__MUTATOR_INFECT__;if(f)f(i);}",
    "function __mut_bin(i,l,r,o,m){const a=__mut_hit(i),v=a?m(l,r):o(l,r);if(!a){const f=globalThis.__MUTATOR_INFECT__;if(f){let d=true;if(__mut_prim(l)&&__mut_prim(r)){try{d=!Object.is(v,m(l,r));}catch{d=true;}}if(d)f(i);}}return v;}",
    "function __mut_not(i,v){const a=__mut_hit(i);if(!a)__mut_inf(i);return a?v:!v;}",
    "function __mut_neg(i,v){const a=__mut_hit(i);if(a)return v;const o=-v;const f=globalThis.__MUTATOR_INFECT__;if(f&&(!__mut_prim(v)||!Object.is(o,v)))f(i);return o;}",
    "function __mut_and(i,l,r){const a=__mut_hit(i);if(!a)__mut_inf(i);return a?(l||r()):(l&&r());}",
    "function __mut_or(i,l,r){const a=__mut_hit(i);if(!a)__mut_inf(i);return a?(l&&r()):(l||r());}",
    "function __mut_nul(i,l,r){const a=__mut_hit(i);if(!a&&l!==null&&l!==undefined&&!l)__mut_inf(i);return a?(l||r()):(l??r());}",
    "function __mut_add(i,l,r){return __mut_bin(i,l,r,(x,y)=>x+y,(x,y)=>x-y);}",
    "function __mut_sub(i,l,r){return __mut_bin(i,l,r,(x,y)=>x-y,(x,y)=>x+y);}",
    "function __mut_mul(i,l,r){return __mut_bin(i,l,r,(x,y)=>x*y,(x,y)=>x/y);}",
    "function __mut_div(i,l,r){return __mut_bin(i,l,r,(x,y)=>x/y,(x,y)=>x*y);}",
    "function __mut_gt(i,l,r){return __mut_bin(i,l,r,(x,y)=>x>y,(x,y)=>x>=y);}",
    "function __mut_gte(i,l,r){return __mut_bin(i,l,r,(x,y)=>x>=y,(x,y)=>x>y);}",
    "function __mut_lt(i,l,r){return __mut_bin(i,l,r,(x,y)=>x<y,(x,y)=>x<=y);}",
    "function __mut_lte(i,l,r){return __mut_bin(i,l,r,(x,y)=>x<=y,(x,y)=>x<y);}",
    "function __mut_eq(i,l,r){return __mut_bin(i,l,r,(x,y)=>x==y,(x,y)=>x!=y);}",
    "function __mut_neq(i,l,r){return __mut_bin(i,l,r,(x,y)=>x!=y,(x,y)=>x==y);}",
    "function __mut_seq(i,l,r){const a=__mut_hit(i);if(!a)__mut_inf(i);return a?l!==r:l===r;}",
    "function __mut_sneq(i,l,r){const a=__mut_hit(i);if(!a)__mut_inf(i);return a?l===r:l!==r;}\n",
);

/// True when the Mutant Schemata compiler supports `language`.
pub fn supports_language(language: &str) -> bool {
    matches!(language, "typescript" | "javascript" | "vue")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SchemataSiteMode {
    Schematized,
    FallbackInMemory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemataSitePlan {
    /// 1-based runtime mutant ID (0 is reserved for baseline).
    pub site_index: usize,
    pub mutation_id: String,
    pub mode: SchemataSiteMode,
    #[serde(default)]
    pub infection_sound: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemataPlan {
    pub transformed_source: String,
    pub site_plans: Vec<SchemataSitePlan>,
    pub schematized_count: usize,
    pub fallback_count: usize,
}

#[derive(Debug, Clone)]
struct IndexedSite<'a> {
    id: usize,
    site: &'a Site,
}

pub(crate) fn node_text<'a>(source: &'a str, node: Node<'_>) -> &'a str {
    source
        .get(node.start_byte()..node.end_byte())
        .unwrap_or_default()
}

pub(crate) fn operator_between<'tree>(
    node: Node<'tree>,
    min_start: usize,
    max_end: usize,
) -> Option<Node<'tree>> {
    if let Some(op) = node.child_by_field_name("operator") {
        return Some(op);
    }
    let mut cursor = node.walk();
    node.children(&mut cursor).find(|&child| {
        child.start_byte() >= min_start && child.end_byte() <= max_end && !child.is_extra()
    })
}

fn operator_between_fields<'tree>(
    node: Node<'tree>,
    start_field: Option<&str>,
    end_field: &str,
) -> Option<Node<'tree>> {
    let min_start = match start_field {
        Some(field) => node.child_by_field_name(field)?.end_byte(),
        None => 0,
    };
    let max_end = node.child_by_field_name(end_field)?.start_byte();
    operator_between(node, min_start, max_end)
}

pub(crate) fn binary_operator_node<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    operator_between_fields(node, Some("left"), "right")
}

pub(crate) fn unary_operator_node<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    operator_between_fields(node, None, "argument")
}

fn is_const_enum(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "enum_declaration" {
        return false;
    }
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| node_text(source, child) == "const")
}

fn is_nullish_or_logical_binary(node: Node<'_>, source: &str) -> bool {
    node.kind() == "binary_expression"
        && binary_operator_node(node)
            .is_some_and(|op| matches!(node_text(source, op), "??" | "||" | "&&"))
}

fn unwrap_transparent_ancestors<'tree>(mut node: Node<'tree>) -> Node<'tree> {
    while let Some(parent) = node.parent() {
        if matches!(
            parent.kind(),
            "parenthesized_expression"
                | "as_expression"
                | "satisfies_expression"
                | "non_null_expression"
        ) {
            node = parent;
        } else {
            break;
        }
    }
    node
}

fn is_immediately_invoked(node: Node<'_>) -> bool {
    let wrapped = unwrap_transparent_ancestors(node);
    let Some(parent) = wrapped.parent() else {
        return false;
    };
    parent.kind() == "call_expression"
        && parent
            .child_by_field_name("function")
            .is_some_and(|f| f.id() == wrapped.id())
}

fn is_eager_callback_arg(node: Node<'_>, source: &str) -> bool {
    let wrapped = unwrap_transparent_ancestors(node);
    let Some(args) = wrapped.parent() else {
        return false;
    };
    if args.kind() != "arguments" {
        return false;
    }
    let Some(call) = args.parent() else {
        return false;
    };
    if call.kind() != "call_expression" {
        return false;
    }
    let Some(callee) = call.child_by_field_name("function") else {
        return false;
    };
    if callee.kind() != "member_expression" {
        return false;
    }
    callee
        .child_by_field_name("property")
        .is_some_and(|p| EAGER_CALLBACK_METHODS.contains(&node_text(source, p)))
}

fn is_static_field(node: Node<'_>, source: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|c| node_text(source, c) == "static")
}

pub(crate) fn is_named_call(
    node: Node<'_>,
    source: &str,
    call_kind: &str,
    callee: &str,
) -> bool {
    node.kind() == call_kind
        && node
            .child_by_field_name("function")
            .is_some_and(|f| node_text(source, f) == callee)
}

fn is_define_options_call(node: Node<'_>, source: &str) -> bool {
    is_named_call(node, source, "call_expression", "defineOptions")
}

fn is_deferred_member_child(parent: Node<'_>, child: Node<'_>, source: &str) -> bool {
    match parent.kind() {
        "method_definition" => parent
            .child_by_field_name("name")
            .is_none_or(|name| name.id() != child.id()),
        "public_field_definition" | "field_definition" => {
            !is_static_field(parent, source)
                && parent
                    .child_by_field_name("value")
                    .is_some_and(|v| v.id() == child.id())
        }
        _ => false,
    }
}

fn child_deferred_state(
    parent: Node<'_>,
    child: Node<'_>,
    parent_deferred: bool,
    source: &str,
    is_vue_setup: bool,
) -> bool {
    if is_vue_setup && is_define_options_call(parent, source) {
        return false;
    }
    if parent_deferred {
        return true;
    }
    match parent.kind() {
        "function_declaration" | "generator_function_declaration" => true,
        "arrow_function" | "function_expression" | "generator_function" => {
            !is_immediately_invoked(parent) && !is_eager_callback_arg(parent, source)
        }
        _ => is_deferred_member_child(parent, child, source),
    }
}

const FUNCTION_BOUNDARY_KINDS: &[&str] = &[
    "arrow_function",
    "function_expression",
    "function_declaration",
    "generator_function",
    "generator_function_declaration",
    "method_definition",
];

fn contains_await_or_yield(node: Node<'_>) -> bool {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        let kind = cur.kind();
        if matches!(kind, "await_expression" | "yield_expression") {
            return true;
        }
        if cur != node && FUNCTION_BOUNDARY_KINDS.contains(&kind) {
            continue;
        }
        let mut cursor = cur.walk();
        for child in cur.children(&mut cursor) {
            stack.push(child);
        }
    }
    false
}

fn is_chain_node(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "member_expression" | "subscript_expression" | "call_expression" | "non_null_expression"
    )
}

fn chain_base_child<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    match node.kind() {
        "member_expression" | "subscript_expression" => node.child_by_field_name("object"),
        "call_expression" => node.child_by_field_name("function"),
        "non_null_expression" => node.named_child(0),
        _ => None,
    }
}

/// Find the direct `?.` token inside a single chain link (not inside its base, arguments, or index).
fn direct_optional_token<'tree>(node: Node<'tree>, source: &str) -> Option<Node<'tree>> {
    let base = chain_base_child(node);
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if base.is_some_and(|b| b.id() == child.id()) {
            continue;
        }
        if child.kind() == "optional_chain" {
            let mut inner = child.walk();
            for gc in child.children(&mut inner) {
                if node_text(source, gc) == "?." {
                    return Some(gc);
                }
            }
            if node_text(source, child) == "?." {
                return Some(child);
            }
        } else if node_text(source, child) == "?." {
            return Some(child);
        }
    }
    None
}

const NON_SHORT_CIRCUIT_OPS: &[(&str, &str, &str)] = &[
    ("+", "-", "__mut_add"),
    ("-", "+", "__mut_sub"),
    ("*", "/", "__mut_mul"),
    ("/", "*", "__mut_div"),
    (">", ">=", "__mut_gt"),
    (">=", ">", "__mut_gte"),
    ("<", "<=", "__mut_lt"),
    ("<=", "<", "__mut_lte"),
    ("==", "!=", "__mut_eq"),
    ("!=", "==", "__mut_neq"),
    ("===", "!==", "__mut_seq"),
    ("!==", "===", "__mut_sneq"),
];

const SHORT_CIRCUIT_OPS: &[(&str, &str, &str)] = &[
    ("&&", "||", "__mut_and"),
    ("||", "&&", "__mut_or"),
    ("??", "||", "__mut_nul"),
];

pub(crate) fn lookup_op_helper(
    table: &'static [(&'static str, &'static str, &'static str)],
    op: &str,
    mutant: &str,
) -> Option<&'static str> {
    table
        .iter()
        .find(|&&(o, m, _)| o == op && m == mutant)
        .map(|&(_, _, helper)| helper)
}

#[derive(Debug, Default)]
pub(crate) struct SpanIndex {
    sorted: Vec<(usize, usize, usize)>,
}

impl SpanIndex {
    pub(crate) fn rebuild<I>(&mut self, entries: I)
    where
        I: IntoIterator<Item = (usize, usize, usize)>,
    {
        self.sorted = entries.into_iter().collect();
        self.sorted.sort_unstable();
    }

    pub(crate) fn rebuild_active<T>(
        &mut self,
        by_span: &HashMap<(usize, usize), T>,
        active_ids: &HashSet<usize>,
        id_of: impl Fn(&T) -> usize,
    ) {
        self.rebuild(by_span.iter().filter_map(|(&(s, e), entry)| {
            let id = id_of(entry);
            active_ids.contains(&id).then_some((s, e, id))
        }));
    }

    pub(crate) fn has_active_site_in(&self, start: usize, end: usize) -> bool {
        let pos = self.sorted.partition_point(|&(s, _, _)| s < start);
        for &(s, e, _) in &self.sorted[pos..] {
            if s >= end {
                break;
            }
            if e <= end {
                return true;
            }
        }
        false
    }
}

pub(crate) fn splice_range(
    source: &str,
    range_start: usize,
    range_end: usize,
    mut edits: Vec<(usize, usize, String)>,
) -> String {
    edits.sort_by_key(|(s, e, _)| (*s, *e));
    let mut out = String::with_capacity((range_end - range_start) + 64);
    let mut cursor = range_start;
    for (start, end, replacement) in edits {
        if start < cursor || end > range_end {
            continue;
        }
        out.push_str(&source[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
    }
    out.push_str(&source[cursor..range_end]);
    out
}

fn non_short_circuit_helper(op: &str, mutant: &str) -> Option<&'static str> {
    lookup_op_helper(NON_SHORT_CIRCUIT_OPS, op, mutant)
}

fn short_circuit_helper(op: &str, mutant: &str) -> Option<&'static str> {
    lookup_op_helper(SHORT_CIRCUIT_OPS, op, mutant)
}

fn has_nullish_mix_conflict(node: Node<'_>, source: &str) -> bool {
    let parent_hit = node
        .parent()
        .is_some_and(|p| is_nullish_or_logical_binary(p, source));
    let left_hit = node
        .child_by_field_name("left")
        .is_some_and(|l| is_nullish_or_logical_binary(l, source));
    let right_hit = node
        .child_by_field_name("right")
        .is_some_and(|r| is_nullish_or_logical_binary(r, source));
    parent_hit || left_hit || right_hit
}

type OptChainSite = (usize, usize, usize, String);
type ChainSpine<'tree> = (Vec<Node<'tree>>, Vec<OptChainSite>);

struct RewriteCtx<'a> {
    source: &'a str,
    by_span: HashMap<(usize, usize), IndexedSite<'a>>,
    active_ids: HashSet<usize>,
    fallback_reasons: HashMap<usize, String>,
    span_index: SpanIndex,
    used_ids: HashSet<usize>,
    sound_ids: HashSet<usize>,
}

impl<'a> RewriteCtx<'a> {
    fn new(source: &'a str, sites: &'a [Site], id_offset: usize) -> Self {
        let mut by_span = HashMap::with_capacity(sites.len());
        let mut active_ids = HashSet::with_capacity(sites.len());
        let mut fallback_reasons = HashMap::new();
        for (idx, site) in sites.iter().enumerate() {
            let id = id_offset + idx + 1;
            let span = (site.start, site.end);
            if by_span.contains_key(&span) {
                fallback_reasons.insert(id, "duplicate_span".to_string());
                continue;
            }
            by_span.insert(span, IndexedSite { id, site });
            active_ids.insert(id);
        }
        let mut ctx = Self {
            source,
            by_span,
            active_ids,
            fallback_reasons,
            span_index: SpanIndex::default(),
            used_ids: HashSet::new(),
            sound_ids: HashSet::new(),
        };
        ctx.rebuild_sorted_spans();
        ctx
    }

    fn mark_fallback(&mut self, id: usize, reason: &str) {
        self.active_ids.remove(&id);
        self.fallback_reasons
            .entry(id)
            .or_insert_with(|| reason.to_string());
    }

    fn rebuild_sorted_spans(&mut self) {
        self.span_index
            .rebuild_active(&self.by_span, &self.active_ids, |entry| entry.id);
    }

    fn has_active_site_in(&self, start: usize, end: usize) -> bool {
        self.span_index.has_active_site_in(start, end)
    }

    fn active_site_at(&self, node: Node<'_>) -> Option<&IndexedSite<'a>> {
        let entry = self.by_span.get(&(node.start_byte(), node.end_byte()))?;
        self.active_ids.contains(&entry.id).then_some(entry)
    }

    fn check_binary_fallback(&mut self, node: Node<'_>, await_sc_depth: usize) -> usize {
        if node.kind() != "binary_expression" {
            return await_sc_depth;
        }
        let Some(op) = binary_operator_node(node) else {
            return await_sc_depth;
        };
        let Some(entry) = self.active_site_at(op).cloned() else {
            return await_sc_depth;
        };
        let orig = entry.site.original.as_str();
        let mut_str = entry.site.mutant.as_str();
        if orig == "??" && mut_str == "||" && has_nullish_mix_conflict(node, self.source) {
            self.mark_fallback(entry.id, "unparenthesized_nullish_mix");
        }
        if short_circuit_helper(orig, mut_str).is_some()
            && node
                .child_by_field_name("right")
                .is_some_and(contains_await_or_yield)
        {
            let next_depth = await_sc_depth + 1;
            if next_depth > MAX_AWAIT_SHORT_CIRCUIT_DEPTH {
                self.mark_fallback(entry.id, "deep_await_short_circuit");
            }
            return next_depth;
        }
        await_sc_depth
    }

    /// Pre-pass identifying compile-time syntax conflicts, `const enum`s, and top-level
    /// module-initialization expressions (evaluated once at module load).
    fn classify_fallbacks(&mut self, root: Node<'_>, is_vue_setup: bool) {
        let mut stack = vec![(root, false, is_vue_setup, 0usize)];
        while let Some((node, in_const_enum, in_deferred, await_sc_depth)) = stack.pop() {
            if !self.has_active_site_in(node.start_byte(), node.end_byte()) {
                continue;
            }
            let now_const_enum = in_const_enum || is_const_enum(node, self.source);
            if let Some(entry) = self.active_site_at(node) {
                let id = entry.id;
                if now_const_enum {
                    self.mark_fallback(id, "const_enum");
                } else if !in_deferred {
                    self.mark_fallback(id, "top_level_module_init");
                }
            }
            let next_await_depth = self.check_binary_fallback(node, await_sc_depth);
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                let child_deferred =
                    child_deferred_state(node, child, in_deferred, self.source, is_vue_setup);
                stack.push((child, now_const_enum, child_deferred, next_await_depth));
            }
        }
        self.rebuild_sorted_spans();
    }

    fn splice_range(
        &self,
        range_start: usize,
        range_end: usize,
        edits: Vec<(usize, usize, String)>,
    ) -> String {
        splice_range(self.source, range_start, range_end, edits)
    }

    fn rewrite_children_verbatim(&mut self, node: Node<'_>) -> String {
        let mut edits = Vec::new();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if self.has_active_site_in(child.start_byte(), child.end_byte()) {
                let rewritten = self.rewrite_node(child);
                edits.push((child.start_byte(), child.end_byte(), rewritten));
            }
        }
        self.splice_range(node.start_byte(), node.end_byte(), edits)
    }

    fn collect_chain_spine<'tree>(&self, root: Node<'tree>) -> ChainSpine<'tree> {
        let mut links = Vec::new();
        let mut opt_sites = Vec::new();
        let mut cur = root;
        while is_chain_node(cur) {
            links.push(cur);
            if let Some(tok) = direct_optional_token(cur, self.source)
                && let Some(entry) = self.active_site_at(tok)
                && entry.site.original == "?."
            {
                opt_sites.push((
                    entry.id,
                    tok.start_byte(),
                    tok.end_byte(),
                    entry.site.mutant.clone(),
                ));
            }
            let Some(next) = chain_base_child(cur) else {
                break;
            };
            cur = next;
        }
        (links, opt_sites)
    }

    fn should_skip_chain_child(
        &self,
        link: Node<'_>,
        child: Node<'_>,
        link_ids: &HashSet<usize>,
        base_node: Option<Node<'_>>,
        opt_spans: &HashSet<(usize, usize)>,
    ) -> bool {
        if link_ids.contains(&child.id())
            || base_node.is_some_and(|b| b.id() == child.id())
            || opt_spans.contains(&(child.start_byte(), child.end_byte()))
        {
            return true;
        }
        child.kind() == "optional_chain"
            && direct_optional_token(link, self.source)
                .is_some_and(|t| opt_spans.contains(&(t.start_byte(), t.end_byte())))
    }

    fn collect_non_spine_edits(
        &mut self,
        links: &[Node<'_>],
        base_node: Option<Node<'_>>,
        opt_spans: &HashSet<(usize, usize)>,
    ) -> Vec<(usize, usize, String)> {
        let mut edits = Vec::new();
        let link_ids: HashSet<usize> = links.iter().map(Node::id).collect();
        if let Some(base) = base_node
            && self.has_active_site_in(base.start_byte(), base.end_byte())
        {
            edits.push((base.start_byte(), base.end_byte(), self.rewrite_node(base)));
        }
        for &link in links {
            let mut cursor = link.walk();
            for child in link.children(&mut cursor) {
                if !self.should_skip_chain_child(link, child, &link_ids, base_node, opt_spans)
                    && self.has_active_site_in(child.start_byte(), child.end_byte())
                {
                    edits.push((
                        child.start_byte(),
                        child.end_byte(),
                        self.rewrite_node(child),
                    ));
                }
            }
        }
        edits
    }

    fn render_optional_chain_arms(
        &mut self,
        root: Node<'_>,
        base_rendered: &str,
        non_spine_edits: &[(usize, usize, String)],
        opt_sites: &[(usize, usize, usize, String)],
        wrap_delete: bool,
    ) -> String {
        let mut out = String::with_capacity(base_rendered.len() * (opt_sites.len() + 1) + 64);
        let prefix = if wrap_delete { "delete " } else { "" };
        out.push('(');
        for (id, tok_start, tok_end, mutant) in opt_sites {
            self.used_ids.insert(*id);
            let mut arm_edits = non_spine_edits.to_vec();
            arm_edits.push((*tok_start, *tok_end, mutant.clone()));
            let arm = self.splice_range(root.start_byte(), root.end_byte(), arm_edits);
            out.push_str(&format!("__mut_hit({id})?({prefix}{arm}):"));
        }
        out.push_str(&format!("({prefix}{base_rendered}))"));
        out
    }

    fn rewrite_optional_chain(&mut self, root: Node<'_>, wrap_delete: bool) -> Option<String> {
        let (links, opt_sites) = self.collect_chain_spine(root);
        if opt_sites.is_empty() {
            return None;
        }
        let base_node = chain_base_child(*links.last()?);
        let opt_spans: HashSet<(usize, usize)> =
            opt_sites.iter().map(|(_, s, e, _)| (*s, *e)).collect();
        let non_spine_edits = self.collect_non_spine_edits(&links, base_node, &opt_spans);
        let base_rendered =
            self.splice_range(root.start_byte(), root.end_byte(), non_spine_edits.clone());
        let total_est = base_rendered.len().saturating_mul(opt_sites.len() + 1);
        if total_est > MAX_CHAIN_ARM_BUDGET_BYTES {
            for (id, _, _, _) in &opt_sites {
                self.mark_fallback(*id, "chain_budget");
            }
            self.rebuild_sorted_spans();
            return Some(if wrap_delete {
                format!("delete {base_rendered}")
            } else {
                base_rendered
            });
        }
        Some(self.render_optional_chain_arms(
            root,
            &base_rendered,
            &non_spine_edits,
            &opt_sites,
            wrap_delete,
        ))
    }

    fn is_computed_key_position(&self, node: Node<'_>) -> bool {
        let Some(parent) = node.parent() else {
            return false;
        };
        match parent.kind() {
            "pair" => parent
                .child_by_field_name("key")
                .is_some_and(|k| k.id() == node.id()),
            "public_field_definition" | "field_definition" | "method_definition" => parent
                .child_by_field_name("name")
                .is_some_and(|n| n.id() == node.id()),
            _ => false,
        }
    }

    fn rewrite_leaf_site(&mut self, node: Node<'_>) -> Option<String> {
        if node.child_count() != 0 {
            return None;
        }
        let entry = self.active_site_at(node).cloned()?;
        self.used_ids.insert(entry.id);
        let expr = format!(
            "(__mut_hit({})?{}:{})",
            entry.id, entry.site.mutant, entry.site.original
        );
        Some(if self.is_computed_key_position(node) {
            format!("[{expr}]")
        } else {
            expr
        })
    }

    fn rewrite_unary_site(&mut self, node: Node<'_>) -> Option<String> {
        if node.kind() != "unary_expression" {
            return None;
        }
        let op = unary_operator_node(node)?;
        let arg_node = node.child_by_field_name("argument")?;
        if node_text(self.source, op) == "delete" && is_chain_node(arg_node) {
            return self.rewrite_optional_chain(arg_node, true);
        }
        let entry = self.active_site_at(op).cloned()?;
        let helper = unary_helper_for(entry.site.original.as_str())?;
        self.used_ids.insert(entry.id);
        self.sound_ids.insert(entry.id);
        let arg = self.rewrite_node(arg_node);
        Some(format!("{helper}({},({arg}))", entry.id))
    }

    fn rewrite_binary_site(&mut self, node: Node<'_>) -> Option<String> {
        if node.kind() != "binary_expression" {
            return None;
        }
        let op = binary_operator_node(node)?;
        let entry = self.active_site_at(op).cloned()?;
        let left_node = node.child_by_field_name("left")?;
        let right_node = node.child_by_field_name("right")?;
        let orig = entry.site.original.as_str();
        let mut_str = entry.site.mutant.as_str();
        if let Some(helper) = non_short_circuit_helper(orig, mut_str) {
            self.used_ids.insert(entry.id);
            self.sound_ids.insert(entry.id);
            let left = self.rewrite_node(left_node);
            let right = self.rewrite_node(right_node);
            return Some(format!("{helper}({},({left}),({right}))", entry.id));
        }
        let helper = short_circuit_helper(orig, mut_str)?;
        self.used_ids.insert(entry.id);
        let left = self.rewrite_node(left_node);
        let right = self.rewrite_node(right_node);
        if contains_await_or_yield(right_node) {
            return Some(format!(
                "(__mut_hit({})?((({left})){mut_str}(({right}))):((({left})){orig}(({right}))))",
                entry.id
            ));
        }
        self.sound_ids.insert(entry.id);
        Some(format!("{helper}({},({left}),()=>({right}))", entry.id))
    }

    fn rewrite_node(&mut self, node: Node<'_>) -> String {
        if !self.has_active_site_in(node.start_byte(), node.end_byte()) {
            return node_text(self.source, node).to_string();
        }
        if let Some(s) = self.rewrite_leaf_site(node) {
            return s;
        }
        if let Some(s) = self.rewrite_unary_site(node) {
            return s;
        }
        if is_chain_node(node)
            && let Some(s) = self.rewrite_optional_chain(node, false)
        {
            return s;
        }
        if let Some(s) = self.rewrite_binary_site(node) {
            return s;
        }
        self.rewrite_children_verbatim(node)
    }
}

const UNARY_HELPERS: &[(&str, &str)] = &[("!", "__mut_not"), ("-", "__mut_neg")];

fn unary_helper_for(op: &str) -> Option<&'static str> {
    UNARY_HELPERS
        .iter()
        .find_map(|&(token, helper)| (token == op).then_some(helper))
}

fn finalize_plan(
    sites: &[Site],
    id_offset: usize,
    transformed_source: String,
    ctx: &RewriteCtx<'_>,
) -> SchemataPlan {
    let mut site_plans = Vec::with_capacity(sites.len());
    let mut schematized_count = 0usize;
    let mut fallback_count = 0usize;
    for (idx, site) in sites.iter().enumerate() {
        let id = id_offset + idx + 1;
        if ctx.used_ids.contains(&id) {
            schematized_count += 1;
            site_plans.push(SchemataSitePlan {
                site_index: id,
                mutation_id: site.mutation_id.clone(),
                mode: SchemataSiteMode::Schematized,
                infection_sound: ctx.sound_ids.contains(&id),
                reason: None,
            });
        } else {
            fallback_count += 1;
            let reason = ctx
                .fallback_reasons
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "unmatched_ast_site".to_string());
            site_plans.push(SchemataSitePlan {
                site_index: id,
                mutation_id: site.mutation_id.clone(),
                mode: SchemataSiteMode::FallbackInMemory,
                infection_sound: false,
                reason: Some(reason),
            });
        }
    }
    SchemataPlan {
        transformed_source,
        site_plans,
        schematized_count,
        fallback_count,
    }
}

fn rewrite_vue_block(
    ctx: &mut RewriteCtx<'_>,
    source: &str,
    start: usize,
    end: usize,
    root: Node<'_>,
) -> (String, bool) {
    let has_sites = ctx.has_active_site_in(start, end);
    if !has_sites {
        return (source[start..end].to_string(), false);
    }
    let rewritten_root = ctx.rewrite_node(root);
    let body = ctx.splice_range(
        start,
        end,
        vec![(root.start_byte(), root.end_byte(), rewritten_root)],
    );
    (body, true)
}

fn parse_vue_script_blocks(
    data: &[u8],
    blocks: &[crapper_lib::languages::vue::ScriptBlock],
    ctx: &mut RewriteCtx<'_>,
) -> Vec<(crapper_lib::languages::vue::ScriptBlock, tree_sitter::Tree)> {
    let mut parsed = Vec::with_capacity(blocks.len());
    for block in blocks {
        if let Ok(tree) =
            crapper_lib::languages::treesitter::parse_range(data, block.grammar, block.span)
        {
            ctx.classify_fallbacks(tree.root_node(), block.is_setup);
            parsed.push((block.clone(), tree));
        }
    }
    parsed
}

fn collect_vue_block_edits(
    rewritten: Vec<(usize, usize, String, bool)>,
    has_any: bool,
    helper_idx: Option<usize>,
) -> Vec<(usize, usize, String)> {
    rewritten
        .into_iter()
        .enumerate()
        .filter_map(|(idx, (start, end, mut body, has_sites))| {
            let needs_helpers = has_any && helper_idx == Some(idx);
            if needs_helpers {
                body.push_str(SCHEMATA_RUNTIME_HELPERS);
            }
            (needs_helpers || has_sites).then_some((start, end, body))
        })
        .collect()
}

fn compile_vue_schemata(
    source: &str,
    sites: &[Site],
    id_offset: usize,
) -> Result<SchemataPlan, String> {
    let (data, blocks) = crapper_lib::languages::vue::extract_script_blocks(source);
    let mut ctx = RewriteCtx::new(source, sites, id_offset);
    if blocks.is_empty() {
        return Ok(finalize_plan(sites, id_offset, source.to_string(), &ctx));
    }

    let parsed_blocks = parse_vue_script_blocks(&data, &blocks, &mut ctx);
    let mut helper_idx = parsed_blocks.iter().position(|(b, _)| !b.is_setup);
    let mut rewritten = Vec::with_capacity(parsed_blocks.len());
    for (idx, (block, tree)) in parsed_blocks.iter().enumerate() {
        let (start, end) = (block.span.start_byte, block.span.end_byte);
        let (body, has_sites) = rewrite_vue_block(&mut ctx, source, start, end, tree.root_node());
        if has_sites && helper_idx.is_none() {
            helper_idx = Some(idx);
        }
        rewritten.push((start, end, body, has_sites));
    }

    let block_edits = collect_vue_block_edits(rewritten, !ctx.used_ids.is_empty(), helper_idx);
    let transformed = if block_edits.is_empty() {
        source.to_string()
    } else {
        ctx.splice_range(0, source.len(), block_edits)
    };
    Ok(finalize_plan(sites, id_offset, transformed, &ctx))
}

/// Compile a TS/JS/Vue file and its selected mutation sites into an in-memory Mutant Schemata module,
/// assigning 1-based runtime IDs starting after `id_offset` (so multi-file batches stay disjoint).
pub fn compile_schemata_with_offset(
    source: &str,
    language: &str,
    path: &str,
    sites: &[Site],
    id_offset: usize,
) -> Result<SchemataPlan, String> {
    if sites.is_empty() {
        return Ok(SchemataPlan {
            transformed_source: source.to_string(),
            site_plans: Vec::new(),
            schematized_count: 0,
            fallback_count: 0,
        });
    }
    if language == "vue" {
        return compile_vue_schemata(source, sites, id_offset);
    }
    let grammar = grammar_for(language, path);
    let Some(lang) = ts_language(&grammar) else {
        return Err(format!("schemata unsupported grammar: {grammar}"));
    };
    let mut parser = Parser::new();
    parser
        .set_language(&lang)
        .map_err(|e| format!("set_language failed: {e}"))?;
    let tree = parser
        .parse(source.as_bytes(), None)
        .ok_or_else(|| "tree-sitter parse returned None".to_string())?;

    let mut ctx = RewriteCtx::new(source, sites, id_offset);
    ctx.classify_fallbacks(tree.root_node(), false);
    let root = tree.root_node();
    let rewritten_root = ctx.rewrite_node(root);
    let mut transformed = ctx.splice_range(
        0,
        source.len(),
        vec![(root.start_byte(), root.end_byte(), rewritten_root)],
    );
    if !ctx.used_ids.is_empty() {
        transformed.push_str(SCHEMATA_RUNTIME_HELPERS);
    }
    Ok(finalize_plan(sites, id_offset, transformed, &ctx))
}

/// Compile a TS/JS/Vue file and its selected mutation sites into an in-memory Mutant Schemata module.
pub fn compile_schemata(
    source: &str,
    language: &str,
    path: &str,
    sites: &[Site],
) -> Result<SchemataPlan, String> {
    compile_schemata_with_offset(source, language, path, sites, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::sites_in_file;
    use crate::sites::discover_raw;
    use crate::workers::apply_site;
    use std::path::Path;
    use std::process::Command;

    fn raw_sites_to_sites(source: &str, language: &str, path: &str) -> Vec<Site> {
        discover_raw(source, language, path)
            .expect("discover_raw")
            .into_iter()
            .enumerate()
            .map(|(i, raw)| Site {
                file: path.to_string(),
                namespace: "test".to_string(),
                form_id: format!("defn/s{i}"),
                name: format!("s{i}"),
                line: raw.line,
                start: raw.start,
                end: raw.end,
                original: raw.original,
                mutant: raw.mutant,
                category: raw.category,
                mutation_id: format!("m-{i}"),
                anchor_line: raw.anchor_line,
            })
            .collect()
    }

    #[test]
    fn compiles_nested_expressions_optional_chaining_and_short_circuit_in_js() {
        let source = r#"
export function evaluate(a, b, cs, qa, items) {
  const ok = !(a > 0 && b <= 1);
  const label = cs.platform?.trim() || 'unknown';
  const ans = qa.answers?.[0];
  const sum = -a + (b * 1);
  const flag = items.length === 0 ? false : true;
  return { ok, label, ans, sum, flag };
}
"#;
        let path = Path::new("src/demo.js");
        let root = Path::new(".");
        let sites = sites_in_file(source, path, root, "src/demo.js");
        assert!(sites.len() >= 10, "expected >=10 sites, got {}", sites.len());

        let plan = compile_schemata(source, "javascript", "src/demo.js", &sites).unwrap();
        assert_eq!(plan.fallback_count, 0, "unexpected fallbacks: {:?}", plan.site_plans);
        assert_eq!(plan.schematized_count, sites.len());

        let tmp = std::env::temp_dir().join(format!("schemata_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let schemata_file = tmp.join("schemata.mjs");
        std::fs::write(&schemata_file, &plan.transformed_source).unwrap();

        let mut cases = Vec::new();
        for (idx, site) in sites.iter().enumerate() {
            let patched = apply_site(source, site.start, site.end, &site.mutant).unwrap();
            let pfile = tmp.join(format!("direct_{idx}.mjs"));
            std::fs::write(&pfile, patched).unwrap();
            cases.push((idx + 1, pfile.to_string_lossy().replace('\\', "/")));
        }

        let harness = format!(
            r#"
import {{ pathToFileURL }} from 'node:url';
const sch = await import(pathToFileURL({:?}).href);
const inputs = [
  [1, 1, {{ platform: '  tb ' }}, {{ answers: ['yes'] }}, [1]],
  [0, 2, {{ platform: null }}, {{ answers: null }}, []],
  [-1, 0, {{}}, {{}}, [1, 2]],
];
function runAll(mod) {{
  return inputs.map((args) => {{
    try {{ return ['ok', mod.evaluate(...args)]; }}
    catch (e) {{ return ['err', e.name]; }}
  }});
}}
globalThis.__MUTATOR_ACTIVE__ = 0;
const baseDirect = await import(pathToFileURL({:?}).href);
const origBase = runAll(baseDirect);
if (JSON.stringify(runAll(sch)) !== JSON.stringify(origBase)) {{
  throw new Error('baseline mismatch');
}}
const cases = {};
for (const [id, file] of cases) {{
  const direct = await import(pathToFileURL(file).href);
  globalThis.__MUTATOR_ACTIVE__ = id;
  const a = JSON.stringify(runAll(sch));
  const b = JSON.stringify(runAll(direct));
  if (a !== b) {{
    throw new Error('mutant ' + id + ' mismatch: ' + a + ' vs ' + b);
  }}
}}
console.log('ALL_MATCH:' + cases.length);
"#,
            schemata_file.to_string_lossy().replace('\\', "/"),
            {
                let orig_file = tmp.join("orig.mjs");
                std::fs::write(&orig_file, source).unwrap();
                orig_file.to_string_lossy().replace('\\', "/")
            },
            serde_json::to_string(&cases).unwrap()
        );
        let harness_path = tmp.join("run.mjs");
        std::fs::write(&harness_path, harness).unwrap();

        let out = Command::new("node").arg(&harness_path).output().unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(
            out.status.success(),
            "node differential check failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("ALL_MATCH:"));
    }

    #[test]
    fn marks_unparenthesized_nullish_mix_as_fallback_in_memory() {
        let source = r#"
export function resolveQAAnswer(qa: { answer?: string; answers?: string[] }): string {
  return qa.answer ?? qa.answers?.[0] ?? '';
}
"#;
        let path = Path::new("src/qa.ts");
        let root = Path::new(".");
        let sites = sites_in_file(source, path, root, "src/qa.ts");
        let plan = compile_schemata(source, "typescript", "src/qa.ts", &sites).unwrap();
        let fallbacks: Vec<&SchemataSitePlan> = plan
            .site_plans
            .iter()
            .filter(|p| p.mode == SchemataSiteMode::FallbackInMemory)
            .collect();
        assert_eq!(fallbacks.len(), 2, "both ?? -> || sites must be fallback: {fallbacks:?}");
        assert!(fallbacks
            .iter()
            .all(|p| p.reason.as_deref() == Some("unparenthesized_nullish_mix")));
        assert!(plan.schematized_count >= 2, "?. and 0 should still schematize");
    }

    #[test]
    fn marks_top_level_module_init_sites_as_fallback_while_schematizing_functions() {
        let source = r#"
export const FLAG = true;
const X = globalThis.a || globalThis.b;
const EAGER_IIFE = (() => globalThis.a && globalThis.b)();
const EAGER_MAP = [1, 2].map((n) => n > 0);
class Config {
  static ENABLED = true;
  static {
    this.ENABLED = !false;
  }
  instanceField = 1 + 0;
  isValid(n: number) {
    return n > 0 && true;
  }
}
export function helper(a: number, b: number) {
  return a + b;
}
export const arrow = (x: number) => x === 1;
"#;
        let sites = raw_sites_to_sites(source, "typescript", "src/top.ts");
        let plan = compile_schemata(source, "typescript", "src/top.ts", &sites).unwrap();

        for (site, sp) in sites.iter().zip(&plan.site_plans) {
            let line_text = source.lines().nth(site.line - 1).unwrap_or("");
            let expect_fallback = line_text.contains("FLAG = true")
                || line_text.contains("const X =")
                || line_text.contains("EAGER_IIFE")
                || line_text.contains("EAGER_MAP")
                || line_text.contains("static ENABLED")
                || line_text.contains("this.ENABLED = !false");
            if expect_fallback {
                assert_eq!(
                    sp.mode,
                    SchemataSiteMode::FallbackInMemory,
                    "top-level init line {} (`{}`) must be FallbackInMemory",
                    site.line,
                    line_text.trim()
                );
                assert_eq!(
                    sp.reason.as_deref(),
                    Some("top_level_module_init"),
                    "line {} reason mismatch",
                    site.line
                );
            } else {
                assert_eq!(
                    sp.mode,
                    SchemataSiteMode::Schematized,
                    "deferred line {} (`{}`) should be Schematized, got {:?}",
                    site.line,
                    line_text.trim(),
                    sp
                );
            }
        }
        assert!(plan.fallback_count >= 6);
        assert!(plan.schematized_count >= 6);
    }

    #[test]
    fn compiles_vue_sfc_distinguishing_script_top_level_and_script_setup() {
        let source = r#"<template>
  <div>{{ count }}</div>
</template>

<script lang="ts">
export const MODULE_DEFAULT = true;
export function normalize(n: number) {
  return n > 0;
}
</script>

<script setup lang="ts">
defineOptions({ inheritAttrs: false });
const count = 1;
function submit(items: { name?: string }[]) {
  return items.length > 0 && !items[0]?.name;
}
</script>
"#;
        let sites = raw_sites_to_sites(source, "vue", "src/Modal.vue");
        assert!(sites.len() >= 6, "expected >=6 vue sites, got {}", sites.len());

        let plan = compile_schemata(source, "vue", "src/Modal.vue", &sites).unwrap();
        assert!(plan.transformed_source.contains("<template>"));
        assert!(plan.transformed_source.contains("function __mut_id()"));

        for (site, sp) in sites.iter().zip(&plan.site_plans) {
            let line_text = source.lines().nth(site.line - 1).unwrap_or("");
            if line_text.contains("MODULE_DEFAULT") || line_text.contains("defineOptions") {
                assert_eq!(
                    sp.mode,
                    SchemataSiteMode::FallbackInMemory,
                    "Vue module-level line {} (`{}`) must be FallbackInMemory",
                    site.line,
                    line_text.trim()
                );
                assert_eq!(sp.reason.as_deref(), Some("top_level_module_init"));
            } else {
                assert_eq!(
                    sp.mode,
                    SchemataSiteMode::Schematized,
                    "Vue setup/function line {} (`{}`) should be Schematized, got {:?}",
                    site.line,
                    line_text.trim(),
                    sp
                );
            }
        }
    }

    #[test]
    fn preserves_await_short_circuit_without_sync_thunk() {
        let source = r#"
export async function check(a: boolean, fetchVal: () => Promise<boolean>) {
  return a && (await fetchVal());
}
"#;
        let path = Path::new("src/async_demo.ts");
        let root = Path::new(".");
        let sites = sites_in_file(source, path, root, "src/async_demo.ts");
        let plan = compile_schemata(source, "typescript", "src/async_demo.ts", &sites).unwrap();
        assert_eq!(plan.schematized_count, 1);
        let body = plan
            .transformed_source
            .split(";function __mut_id()")
            .next()
            .unwrap();
        assert!(
            !body.contains("__mut_and("),
            "must not wrap await in non-async arrow thunk: {body}"
        );
        assert!(body.contains("await fetchVal()"));
    }

    #[test]
    fn supports_language_matches_js_ts_vue_only() {
        assert!(supports_language("typescript"));
        assert!(supports_language("javascript"));
        assert!(supports_language("vue"));
        assert!(!supports_language("rust"));
        assert!(!supports_language("python"));
    }

    #[test]
    fn compile_schemata_with_offset_assigns_disjoint_ids_and_reports_baseline_hits() {
        let source = "export function f(x) { return x > 0 && x !== 2; }\n";
        let path = Path::new("src/off.js");
        let root = Path::new(".");
        let sites = sites_in_file(source, path, root, "src/off.js");
        assert!(sites.len() >= 4);

        let plan = compile_schemata_with_offset(source, "javascript", "src/off.js", &sites, 100)
            .unwrap();
        assert_eq!(plan.site_plans[0].site_index, 101);
        assert_eq!(plan.site_plans[1].site_index, 102);

        let tmp = std::env::temp_dir().join(format!("schemata_hit_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mod_path = tmp.join("off.mjs");
        std::fs::write(&mod_path, &plan.transformed_source).unwrap();
        let harness = format!(
            r#"
import {{ pathToFileURL }} from 'node:url';
const m = await import(pathToFileURL({:?}).href);
const hits = [];
globalThis.__MUTATOR_ACTIVE__ = 0;
globalThis.__MUTATOR_HIT__ = (id) => hits.push(id);
if (m.f(1) !== true) throw new Error('expected true');
if (!hits.includes(101) || !hits.includes(102)) throw new Error('missing baseline hits: ' + JSON.stringify(hits));
globalThis.__MUTATOR_HIT__ = undefined;
const before = hits.length;
globalThis.__MUTATOR_ACTIVE__ = 101;
if (m.f(0) !== true) throw new Error('expected > to mutate to >=');
if (hits.length !== before) throw new Error('unexpected hit when probe disabled');
console.log('HIT_OK:' + hits.join(','));
"#,
            mod_path.to_string_lossy().replace('\\', "/")
        );
        let run_path = tmp.join("run.mjs");
        std::fs::write(&run_path, harness).unwrap();
        let out = Command::new("node").arg(&run_path).output().unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(
            out.status.success(),
            "node hit check failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("HIT_OK:"));
    }

    #[test]
    fn infection_helpers_short_circuit_primitives_avoid_double_eval_and_support_active_set() {
        let source = r#"
export function gtCheck(a, b) { return a > b; }
export function nulCheck(l, mkR) { return l ?? mkR(); }
export function negCheck(v) { return -v; }
export function addCheck(a, b) { return a + b; }
export function seqCheck(a, b) { return a === b; }
export const litFlag = () => true;
"#;
        let path = Path::new("src/infect.js");
        let root = Path::new(".");
        let sites = sites_in_file(source, path, root, "src/infect.js");
        let plan = compile_schemata(source, "javascript", "src/infect.js", &sites).unwrap();

        let id_for = |orig: &str| {
            sites
                .iter()
                .zip(&plan.site_plans)
                .find(|(s, _)| s.original == orig)
                .map(|(_, sp)| (sp.site_index, sp.infection_sound))
                .unwrap_or_else(|| panic!("missing site for {orig}"))
        };
        let (gt_id, gt_sound) = id_for(">");
        let (nul_id, nul_sound) = id_for("??");
        let (neg_id, neg_sound) = id_for("-");
        let (add_id, add_sound) = id_for("+");
        let (seq_id, seq_sound) = id_for("===");
        let (_lit_id, lit_sound) = id_for("true");
        assert!(gt_sound && nul_sound && neg_sound && add_sound && seq_sound);
        assert!(!lit_sound, "literal rewrite must NOT be marked infection_sound");

        let tmp = std::env::temp_dir().join(format!("schemata_inf_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mod_path = tmp.join("infect.mjs");
        std::fs::write(&mod_path, &plan.transformed_source).unwrap();
        let harness = format!(
            r#"
import {{ pathToFileURL }} from 'node:url';
const m = await import(pathToFileURL({:?}).href);
const inf = new Set();
globalThis.__MUTATOR_ACTIVE__ = 0;
globalThis.__MUTATOR_INFECT__ = (id) => inf.add(id);

// Pure primitive > -> >=: 5 > 3 is identical; 5 > 5 infects; NaN > 5 identical.
if (m.gtCheck(5, 3) !== true || inf.has({gt_id})) throw new Error('gt 5>3 should not infect');
if (m.gtCheck(NaN, 5) !== false || inf.has({gt_id})) throw new Error('gt NaN should not infect');
if (m.gtCheck(5, 5) !== false || !inf.has({gt_id})) throw new Error('gt 5>5 must infect');
inf.clear();

// Object with side-effect valueOf: called ONLY ONCE and conservatively infected!
let calls = 0;
const box = {{ valueOf() {{ calls += 1; return 10; }} }};
if (m.gtCheck(box, 3) !== true) throw new Error('box gt failed');
if (calls !== 1) throw new Error('gt double-evaluated valueOf: ' + calls);
if (!inf.has({gt_id})) throw new Error('box gt must conservatively infect');
inf.clear();

calls = 0;
if (m.addCheck(box, 1) !== 11 || calls !== 1 || !inf.has({add_id})) throw new Error('box add failed');
inf.clear();
calls = 0;
if (m.negCheck(box) !== -10 || calls !== 1 || !inf.has({neg_id})) throw new Error('box neg failed');
inf.clear();

// Unary neg on NaN does not infect; on 0 infects (-0 vs 0).
if (!Number.isNaN(m.negCheck(NaN)) || inf.has({neg_id})) throw new Error('neg NaN should not infect');
if (!Object.is(m.negCheck(0), -0) || !inf.has({neg_id})) throw new Error('neg 0 must infect');
inf.clear();

// ?? -> ||: null/undefined/truthy never infect & r() called at most once; falsy infects!
let rCalls = 0;
const mkR = () => {{ rCalls += 1; return 'fallback'; }};
if (m.nulCheck(null, mkR) !== 'fallback' || rCalls !== 1 || inf.has({nul_id})) throw new Error('nul null failed');
rCalls = 0;
if (m.nulCheck(undefined, mkR) !== 'fallback' || rCalls !== 1 || inf.has({nul_id})) throw new Error('nul undef failed');
rCalls = 0;
if (m.nulCheck('ok', mkR) !== 'ok' || rCalls !== 0 || inf.has({nul_id})) throw new Error('nul truthy failed');
rCalls = 0;
if (m.nulCheck(0, mkR) !== 0 || rCalls !== 0 || !inf.has({nul_id})) throw new Error('nul falsy must infect');
inf.clear();

// Conservative === always infects on hit.
if (m.seqCheck(1, 2) !== false || !inf.has({seq_id})) throw new Error('seq must infect');

// __MUTATOR_ACTIVE_SET__ activates multiple disjoint sites simultaneously!
globalThis.__MUTATOR_INFECT__ = undefined;
globalThis.__MUTATOR_ACTIVE_SET__ = new Set([{gt_id}, {nul_id}]);
if (m.gtCheck(5, 5) !== true) throw new Error('active set gt failed');
if (m.nulCheck(0, () => 'alt') !== 'alt') throw new Error('active set nul failed');
if (m.addCheck(2, 3) !== 5) throw new Error('inactive add must stay original');
globalThis.__MUTATOR_ACTIVE_SET__ = undefined;
globalThis.__vitest_worker__ = {{ providedContext: {{ __mutator_active_ids__: [{gt_id}, {nul_id}] }} }};
if (m.gtCheck(5, 5) !== true) throw new Error('provided active ids gt failed');
if (m.nulCheck(0, () => 'alt') !== 'alt') throw new Error('provided active ids nul failed');
if (m.addCheck(2, 3) !== 5) throw new Error('inactive provided add must stay original');
globalThis.__vitest_worker__ = undefined;
console.log('INFECT_OK');
"#,
            mod_path.to_string_lossy().replace('\\', "/")
        );
        let run_path = tmp.join("run.mjs");
        std::fs::write(&run_path, harness).unwrap();
        let out = Command::new("node").arg(&run_path).output().unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(
            out.status.success(),
            "node infect check failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("INFECT_OK"));
    }
}
