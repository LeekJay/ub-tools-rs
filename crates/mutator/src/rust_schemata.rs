//! Compile-once AST Mutant Schemata compiler for Rust source files.
//!
//! Rewrites selected mutation sites in a single `.rs` file into runtime-switched
//! `(if __ub_mut_hit(id) { ... } else { ... })` expressions using zero-dependency `std`
//! helpers appended at EOF (preserving line numbers above).
//!
//! Mutually exclusive `if`/`else` arms preserve Rust move semantics, borrow checking,
//! short-circuiting, `.await`, and `?`. Sites inside const-evaluated contexts, patterns,
//! macro token trees, attributes, and Rust 2024 `let` chains are cleanly marked
//! `FallbackSubprocess`.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser, Tree};

use crate::model::Site;
use crate::schemata::{SpanIndex, binary_operator_node, node_text, operator_between};

const MAX_ARM_BUDGET_BYTES: usize = 8 * 1024;

/// Zero-dependency `std` runtime helpers appended at EOF of a schematized Rust file.
pub const RUST_SCHEMATA_HELPERS: &str = r#"
#[allow(dead_code, missing_docs)]
fn __ub_mut_active() -> usize {
    static ACTIVE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *ACTIVE.get_or_init(|| {
        std::env::var("UB_MUTATOR_ACTIVE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0)
    })
}

#[allow(dead_code, missing_docs)]
fn __ub_mut_hit(id: usize) -> bool {
    static PROBE_FILE: std::sync::OnceLock<Option<std::path::PathBuf>> =
        std::sync::OnceLock::new();
    static SEEN: std::sync::OnceLock<std::sync::Mutex<Vec<bool>>> = std::sync::OnceLock::new();
    let probe = PROBE_FILE.get_or_init(|| {
        std::env::var_os("UB_MUTATOR_PROBE_FILE")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
    });
    if let Some(path) = probe.as_ref() {
        let mut seen = SEEN
            .get_or_init(|| std::sync::Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if seen.len() <= id {
            seen.resize(id + 1, false);
        }
        if !seen[id] {
            seen[id] = true;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = std::io::Write::write_all(&mut file, format!("{id}\n").as_bytes());
            }
        }
    }
    __ub_mut_active() == id
}
"#;

const SUPPORTED_BINARY_OPS: &[&str] = &[
    ">", ">=", "<", "<=", "==", "!=", "&&", "||", "+", "-", "*", "/",
];

/// Execution mode assigned to a mutation site by the Rust Schemata compiler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RustSchemataSiteMode {
    Schematized,
    FallbackSubprocess,
}

/// Per-site compilation plan returned by [`compile_rust_schemata_excluding`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RustSchemataSitePlan {
    /// 1-based runtime mutant ID (`0` is reserved for baseline).
    pub site_index: usize,
    pub mutation_id: String,
    pub line: usize,
    pub mode: RustSchemataSiteMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Byte span inside `transformed_source` where a schematized site was emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteOutputSpan {
    pub site_index: usize,
    pub out_start: usize,
    pub out_end: usize,
    pub line: usize,
}

/// Compiler diagnostic span extracted from `cargo test --no-run --message-format=json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustErrorSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub line_start: usize,
    pub line_end: usize,
}

/// Output of compiling selected Rust mutation sites into one schematized source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RustSchemataPlan {
    pub transformed_source: String,
    pub site_plans: Vec<RustSchemataSitePlan>,
    pub out_spans: Vec<SiteOutputSpan>,
    pub schematized_count: usize,
    pub fallback_count: usize,
}

#[derive(Debug, Clone)]
struct CandidateSite<'a> {
    id: usize,
    site: &'a Site,
}

struct Constraints {
    fallback_reasons: HashMap<usize, String>,
    site_mod_depth: HashMap<usize, usize>,
    binary_ops: HashMap<(usize, usize), usize>,
    unary_ops: HashMap<(usize, usize), usize>,
    leaves: HashMap<(usize, usize), usize>,
    active_ids: HashSet<usize>,
    pending_spans: Vec<(usize, usize, usize)>,
    span_index: SpanIndex,
}

struct WalkFrame<'tree> {
    node: Node<'tree>,
    exclude: Option<&'static str>,
    mod_depth: usize,
}

fn parse_rust(source: &str) -> Result<Tree, String> {
    let mut parser = Parser::new();
    let lang = tree_sitter_rust::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|e| format!("set_language failed: {e}"))?;
    parser
        .parse(source.as_bytes(), None)
        .ok_or_else(|| "tree-sitter-rust parse returned None".to_string())
}

fn is_const_fn(node: Node<'_>, source: &str) -> bool {
    if !matches!(node.kind(), "function_item" | "function_signature_item") {
        return false;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "const" {
            return true;
        }
        if child.kind() == "function_modifiers" {
            let mut inner = child.walk();
            if child
                .children(&mut inner)
                .any(|c| c.kind() == "const" || node_text(source, c) == "const")
            {
                return true;
            }
        }
    }
    false
}

const EXCLUDED_NODE_KINDS: &[(&str, &str)] = &[
    ("const_item", "const_item"),
    ("static_item", "static_item"),
    ("const_block", "const_block"),
    ("array_type", "array_type_length"),
    ("macro_invocation", "macro_invocation"),
    ("attribute_item", "attribute"),
    ("inner_attribute_item", "attribute"),
    ("type_arguments", "type_or_const_arg"),
    ("const_parameter", "type_or_const_arg"),
];

fn node_self_exclusion(node: Node<'_>, source: &str) -> Option<&'static str> {
    let kind = node.kind();
    if let Some(&(_, reason)) = EXCLUDED_NODE_KINDS.iter().find(|&&(k, _)| k == kind) {
        return Some(reason);
    }
    if kind.ends_with("_pattern") {
        return Some("pattern");
    }
    is_const_fn(node, source).then_some("const_fn")
}

fn child_exclusion<'tree>(
    parent: Node<'tree>,
    child: Node<'tree>,
    parent_exclude: Option<&'static str>,
    after_semi_in_array: bool,
    source: &str,
) -> Option<&'static str> {
    if parent_exclude.is_some() {
        return parent_exclude;
    }
    if let Some(reason) = node_self_exclusion(child, source) {
        return Some(reason);
    }
    if after_semi_in_array {
        return Some("array_repeat_length");
    }
    if parent.kind() == "enum_variant"
        && parent
            .child_by_field_name("value")
            .is_some_and(|v| v.id() == child.id())
    {
        return Some("enum_discriminant");
    }
    if matches!(
        parent.kind(),
        "match_arm" | "let_declaration" | "let_condition" | "for_expression" | "parameter"
    ) && parent
        .child_by_field_name("pattern")
        .is_some_and(|p| p.id() == child.id())
    {
        return Some("pattern");
    }
    None
}

fn contains_let_condition(node: Node<'_>) -> bool {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "let_condition" {
            return true;
        }
        if cur.kind() != "binary_expression" && cur.kind() != "parenthesized_expression" {
            continue;
        }
        let mut cursor = cur.walk();
        for child in cur.children(&mut cursor) {
            stack.push(child);
        }
    }
    false
}

fn is_let_chain_binary(node: Node<'_>, op_text: &str) -> bool {
    if op_text != "&&" {
        return false;
    }
    let left_has = node
        .child_by_field_name("left")
        .is_some_and(contains_let_condition);
    let right_has = node
        .child_by_field_name("right")
        .is_some_and(contains_let_condition);
    left_has || right_has
}

fn index_sites<'a>(
    source: &str,
    sites: &'a [Site],
    excluded_ids: &HashSet<usize>,
) -> (HashMap<(usize, usize), CandidateSite<'a>>, HashMap<usize, String>) {
    let mut by_span = HashMap::with_capacity(sites.len());
    let mut fallback = HashMap::new();
    for (idx, site) in sites.iter().enumerate() {
        let id = idx + 1;
        if excluded_ids.contains(&id) {
            fallback.insert(id, "excluded_compile_error".to_string());
            continue;
        }
        let slice_ok = source
            .get(site.start..site.end)
            .is_some_and(|s| s == site.original);
        if !slice_ok {
            fallback.insert(id, "source_bytes_moved".to_string());
            continue;
        }
        let span = (site.start, site.end);
        if by_span.contains_key(&span) {
            fallback.insert(id, "duplicate_span".to_string());
            continue;
        }
        by_span.insert(span, CandidateSite { id, site });
    }
    (by_span, fallback)
}

fn classify_node(
    node: Node<'_>,
    source: &str,
    exclude: Option<&'static str>,
    mod_depth: usize,
    by_span: &HashMap<(usize, usize), CandidateSite<'_>>,
    constraints: &mut Constraints,
) {
    if node.kind() == "binary_expression" {
        classify_binary(node, source, exclude, mod_depth, by_span, constraints);
        return;
    }
    if node.kind() == "unary_expression" {
        classify_unary(node, exclude, mod_depth, by_span, constraints);
        return;
    }
    if matches!(node.kind(), "true" | "false" | "integer_literal") {
        classify_leaf(node, exclude, mod_depth, by_span, constraints);
    }
}

fn unary_argument_node<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    node.child_by_field_name("value")
        .or_else(|| node.child_by_field_name("argument"))
        .or_else(|| node.named_child(0))
}

fn unary_operator_node<'tree>(node: Node<'tree>) -> Option<Node<'tree>> {
    let arg = unary_argument_node(node)?;
    operator_between(node, 0, arg.start_byte())
}

enum SiteKind {
    Binary,
    Unary,
    Leaf,
}

impl Constraints {
    fn record_match(
        &mut self,
        candidate: &CandidateSite<'_>,
        exclude: Option<&'static str>,
        mod_depth: usize,
        node_span: (usize, usize),
        kind: SiteKind,
    ) {
        if let Some(reason) = exclude {
            self.fallback_reasons
                .insert(candidate.id, reason.to_string());
            return;
        }
        match kind {
            SiteKind::Binary => {
                self.binary_ops.insert(node_span, candidate.id);
            }
            SiteKind::Unary => {
                self.unary_ops.insert(node_span, candidate.id);
            }
            SiteKind::Leaf => {
                self.leaves.insert(node_span, candidate.id);
            }
        }
        self.site_mod_depth.insert(candidate.id, mod_depth);
        self.active_ids.insert(candidate.id);
        self.pending_spans
            .push((node_span.0, node_span.1, candidate.id));
    }
}

fn classify_binary(
    node: Node<'_>,
    source: &str,
    exclude: Option<&'static str>,
    mod_depth: usize,
    by_span: &HashMap<(usize, usize), CandidateSite<'_>>,
    c: &mut Constraints,
) {
    let Some(op) = binary_operator_node(node) else {
        return;
    };
    let Some(cand) = by_span.get(&(op.start_byte(), op.end_byte())) else {
        return;
    };
    let op_text = node_text(source, op);
    let reason = exclude.or_else(|| {
        if !SUPPORTED_BINARY_OPS.contains(&op_text) {
            Some("unsupported_binary_op")
        } else if is_let_chain_binary(node, op_text) {
            Some("let_chain")
        } else {
            None
        }
    });
    c.record_match(
        cand,
        reason,
        mod_depth,
        (node.start_byte(), node.end_byte()),
        SiteKind::Binary,
    );
}

fn classify_unary(
    node: Node<'_>,
    exclude: Option<&'static str>,
    mod_depth: usize,
    by_span: &HashMap<(usize, usize), CandidateSite<'_>>,
    c: &mut Constraints,
) {
    let Some(op) = unary_operator_node(node) else {
        return;
    };
    let Some(cand) = by_span.get(&(op.start_byte(), op.end_byte())) else {
        return;
    };
    let unsupported =
        !matches!(cand.site.original.as_str(), "!" | "-") || !cand.site.mutant.is_empty();
    let reason = exclude.or(unsupported.then_some("unsupported_unary_op"));
    c.record_match(
        cand,
        reason,
        mod_depth,
        (node.start_byte(), node.end_byte()),
        SiteKind::Unary,
    );
}

fn classify_leaf(
    node: Node<'_>,
    exclude: Option<&'static str>,
    mod_depth: usize,
    by_span: &HashMap<(usize, usize), CandidateSite<'_>>,
    c: &mut Constraints,
) {
    let span = (node.start_byte(), node.end_byte());
    let Some(cand) = by_span.get(&span) else {
        return;
    };
    let valid_lit = matches!(
        (cand.site.original.as_str(), cand.site.mutant.as_str()),
        ("true", "false") | ("false", "true") | ("0", "1") | ("1", "0")
    );
    let reason = exclude.or_else(|| (!valid_lit).then_some("unsupported_literal"));
    c.record_match(cand, reason, mod_depth, span, SiteKind::Leaf);
}

fn collect_constraints(
    root: Node<'_>,
    source: &str,
    by_span: &HashMap<(usize, usize), CandidateSite<'_>>,
    fallback_reasons: HashMap<usize, String>,
) -> Constraints {
    let mut constraints = Constraints {
        fallback_reasons,
        site_mod_depth: HashMap::new(),
        binary_ops: HashMap::new(),
        unary_ops: HashMap::new(),
        leaves: HashMap::new(),
        active_ids: HashSet::new(),
        pending_spans: Vec::new(),
        span_index: SpanIndex::default(),
    };
    let mut stack = vec![WalkFrame {
        node: root,
        exclude: node_self_exclusion(root, source),
        mod_depth: 0,
    }];
    while let Some(frame) = stack.pop() {
        let cur = frame.node;
        classify_node(
            cur,
            source,
            frame.exclude,
            frame.mod_depth,
            by_span,
            &mut constraints,
        );
        let enters_inline_mod = cur.kind() == "mod_item" && cur.child_by_field_name("body").is_some();
        let next_depth = frame.mod_depth + usize::from(enters_inline_mod);
        let is_array_expr = cur.kind() == "array_expression";
        let mut cursor = cur.walk();
        let children: Vec<_> = cur.children(&mut cursor).collect();
        let semi_pos = is_array_expr
            .then(|| children.iter().position(|ch| ch.kind() == ";"))
            .flatten();
        for (idx, child) in children.into_iter().enumerate().rev() {
            let after_semi = semi_pos.is_some_and(|p| idx > p);
            let child_excl = child_exclusion(cur, child, frame.exclude, after_semi, source);
            stack.push(WalkFrame {
                node: child,
                exclude: child_excl,
                mod_depth: next_depth,
            });
        }
    }
    let pending = std::mem::take(&mut constraints.pending_spans);
    constraints.span_index.rebuild(pending);
    constraints
}

fn hit_fn_path(mod_depth: usize) -> String {
    if mod_depth == 0 {
        return "__ub_mut_hit".to_string();
    }
    let mut prefix = String::with_capacity(mod_depth * 7 + 12);
    for _ in 0..mod_depth {
        prefix.push_str("super::");
    }
    prefix.push_str("__ub_mut_hit");
    prefix
}

struct RenderedChunk {
    text: String,
    spans: Vec<SiteOutputSpan>,
}

impl RenderedChunk {
    fn from_slice(text: &str) -> Self {
        Self {
            text: text.to_string(),
            spans: Vec::new(),
        }
    }

    fn push_str(&mut self, s: &str) {
        self.text.push_str(s);
    }

    fn push_chunk(&mut self, other: &RenderedChunk) {
        let offset = self.text.len();
        self.text.push_str(&other.text);
        for span in &other.spans {
            self.spans.push(SiteOutputSpan {
                site_index: span.site_index,
                out_start: span.out_start + offset,
                out_end: span.out_end + offset,
                line: span.line,
            });
        }
    }
}

struct Emitter<'a> {
    source: &'a str,
    sites: &'a [Site],
    constraints: &'a mut Constraints,
    emitted_ids: HashSet<usize>,
}

impl<'a> Emitter<'a> {
    fn emit_node(&mut self, node: Node<'_>) -> RenderedChunk {
        let span = (node.start_byte(), node.end_byte());
        if !self.constraints.span_index.has_active_site_in(span.0, span.1) {
            return RenderedChunk::from_slice(node_text(self.source, node));
        }
        if let Some(&id) = self.constraints.leaves.get(&span) {
            return self.emit_leaf(id);
        }
        if let Some(&id) = self.constraints.binary_ops.get(&span) {
            return self.emit_binary(node, id);
        }
        if let Some(&id) = self.constraints.unary_ops.get(&span) {
            return self.emit_unary(node, id);
        }
        self.emit_children(node)
    }

    fn emit_children(&mut self, node: Node<'_>) -> RenderedChunk {
        let mut out = RenderedChunk {
            text: String::new(),
            spans: Vec::new(),
        };
        let mut cursor_byte = node.start_byte();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            let cs = child.start_byte();
            let ce = child.end_byte();
            if cs > cursor_byte {
                out.push_str(self.source.get(cursor_byte..cs).unwrap_or_default());
            }
            if self.constraints.span_index.has_active_site_in(cs, ce) {
                let sub = self.emit_node(child);
                out.push_chunk(&sub);
            } else {
                out.push_str(self.source.get(cs..ce).unwrap_or_default());
            }
            cursor_byte = ce;
        }
        if cursor_byte < node.end_byte() {
            out.push_str(
                self.source
                    .get(cursor_byte..node.end_byte())
                    .unwrap_or_default(),
            );
        }
        out
    }

    fn wrap_conditional(
        &mut self,
        id: usize,
        mut_arm: impl FnOnce(&mut RenderedChunk),
        orig_arm: impl FnOnce(&mut RenderedChunk),
    ) -> RenderedChunk {
        let depth = self.constraints.site_mod_depth.get(&id).copied().unwrap_or(0);
        let line = self.sites[id - 1].line;
        let mut out = RenderedChunk {
            text: String::new(),
            spans: Vec::new(),
        };
        out.push_str(&format!("(if {}({id}) {{ ", hit_fn_path(depth)));
        mut_arm(&mut out);
        out.push_str(" } else { ");
        orig_arm(&mut out);
        out.push_str(" })");
        let end = out.text.len();
        out.spans.push(SiteOutputSpan {
            site_index: id,
            out_start: 0,
            out_end: end,
            line,
        });
        self.emitted_ids.insert(id);
        out
    }

    fn emit_leaf(&mut self, id: usize) -> RenderedChunk {
        let site = &self.sites[id - 1];
        let mutant = site.mutant.as_str();
        let original = site.original.as_str();
        self.wrap_conditional(
            id,
            |out| out.push_str(mutant),
            |out| out.push_str(original),
        )
    }

    fn emit_binary(&mut self, node: Node<'_>, id: usize) -> RenderedChunk {
        let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ) else {
            return self.emit_children(node);
        };
        let lhs = self.emit_node(left);
        let rhs = self.emit_node(right);
        if lhs.text.len() + rhs.text.len() > MAX_ARM_BUDGET_BYTES {
            self.constraints.active_ids.remove(&id);
            self.constraints
                .fallback_reasons
                .insert(id, "arm_budget_exceeded".to_string());
            let mut plain = RenderedChunk {
                text: String::new(),
                spans: Vec::new(),
            };
            plain.push_chunk(&lhs);
            plain.push_str(
                self.source
                    .get(left.end_byte()..right.start_byte())
                    .unwrap_or_default(),
            );
            plain.push_chunk(&rhs);
            return plain;
        }
        let orig_op = self.sites[id - 1].original.clone();
        let mut_op = self.sites[id - 1].mutant.clone();
        self.wrap_conditional(
            id,
            |out| {
                out.push_str("(");
                out.push_chunk(&lhs);
                out.push_str(&format!(") {mut_op} ("));
                out.push_chunk(&rhs);
                out.push_str(")");
            },
            |out| {
                out.push_str("(");
                out.push_chunk(&lhs);
                out.push_str(&format!(") {orig_op} ("));
                out.push_chunk(&rhs);
                out.push_str(")");
            },
        )
    }

    fn emit_unary(&mut self, node: Node<'_>, id: usize) -> RenderedChunk {
        let Some(arg_node) = unary_argument_node(node) else {
            return self.emit_children(node);
        };
        let arg = self.emit_node(arg_node);
        let orig_op = self.sites[id - 1].original.clone();
        let raw_literal = arg.spans.is_empty()
            && matches!(arg_node.kind(), "integer_literal" | "float_literal");
        self.wrap_conditional(
            id,
            |out| {
                out.push_str("(");
                out.push_chunk(&arg);
                out.push_str(")");
            },
            |out| {
                out.push_str(&orig_op);
                if raw_literal {
                    out.push_chunk(&arg);
                } else {
                    out.push_str("(");
                    out.push_chunk(&arg);
                    out.push_str(")");
                }
            },
        )
    }
}

fn build_site_plans(
    sites: &[Site],
    emitted_ids: &HashSet<usize>,
    fallback_reasons: &HashMap<usize, String>,
) -> (Vec<RustSchemataSitePlan>, usize, usize) {
    let mut plans = Vec::with_capacity(sites.len());
    let mut schematized = 0usize;
    let mut fallback = 0usize;
    for (idx, site) in sites.iter().enumerate() {
        let id = idx + 1;
        if emitted_ids.contains(&id) {
            schematized += 1;
            plans.push(RustSchemataSitePlan {
                site_index: id,
                mutation_id: site.mutation_id.clone(),
                line: site.line,
                mode: RustSchemataSiteMode::Schematized,
                reason: None,
            });
        } else {
            fallback += 1;
            let reason = fallback_reasons
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "unsupported_construct".to_string());
            plans.push(RustSchemataSitePlan {
                site_index: id,
                mutation_id: site.mutation_id.clone(),
                line: site.line,
                mode: RustSchemataSiteMode::FallbackSubprocess,
                reason: Some(reason),
            });
        }
    }
    (plans, schematized, fallback)
}

fn all_fallback_plan(source: &str, sites: &[Site], reason: &str) -> RustSchemataPlan {
    let site_plans = sites
        .iter()
        .enumerate()
        .map(|(idx, site)| RustSchemataSitePlan {
            site_index: idx + 1,
            mutation_id: site.mutation_id.clone(),
            line: site.line,
            mode: RustSchemataSiteMode::FallbackSubprocess,
            reason: Some(reason.to_string()),
        })
        .collect();
    RustSchemataPlan {
        transformed_source: source.to_string(),
        site_plans,
        out_spans: Vec::new(),
        schematized_count: 0,
        fallback_count: sites.len(),
    }
}

/// Compile all eligible Rust mutation sites in `source` into one schematized file.
pub fn compile_rust_schemata(source: &str, sites: &[Site]) -> RustSchemataPlan {
    compile_rust_schemata_excluding(source, sites, &HashSet::new())
}

/// Compile eligible Rust mutation sites, excluding any 1-based site IDs in `excluded_ids`.
pub fn compile_rust_schemata_excluding(
    source: &str,
    sites: &[Site],
    excluded_ids: &HashSet<usize>,
) -> RustSchemataPlan {
    if sites.is_empty() {
        return all_fallback_plan(source, sites, "empty");
    }
    let Ok(tree) = parse_rust(source) else {
        return all_fallback_plan(source, sites, "parse_error");
    };
    let (by_span, fallback) = index_sites(source, sites, excluded_ids);
    let mut constraints = collect_constraints(tree.root_node(), source, &by_span, fallback);
    if constraints.active_ids.is_empty() {
        let (site_plans, schematized_count, fallback_count) =
            build_site_plans(sites, &HashSet::new(), &constraints.fallback_reasons);
        return RustSchemataPlan {
            transformed_source: source.to_string(),
            site_plans,
            out_spans: Vec::new(),
            schematized_count,
            fallback_count,
        };
    }

    let mut emitter = Emitter {
        source,
        sites,
        constraints: &mut constraints,
        emitted_ids: HashSet::new(),
    };
    let mut rendered = emitter.emit_node(tree.root_node());
    let emitted_ids = emitter.emitted_ids;
    if !emitted_ids.is_empty() {
        if !rendered.text.ends_with('\n') {
            rendered.text.push('\n');
        }
        rendered.text.push_str(RUST_SCHEMATA_HELPERS);
    } else {
        rendered.text = source.to_string();
        rendered.spans.clear();
    }
    let (site_plans, schematized_count, fallback_count) =
        build_site_plans(sites, &emitted_ids, &constraints.fallback_reasons);
    RustSchemataPlan {
        transformed_source: rendered.text,
        site_plans,
        out_spans: rendered.spans,
        schematized_count,
        fallback_count,
    }
}

fn innermost_containing_site(plan: &RustSchemataPlan, span: &RustErrorSpan) -> Option<usize> {
    plan.out_spans
        .iter()
        .filter(|s| s.out_start <= span.byte_start && span.byte_end <= s.out_end)
        .min_by_key(|s| s.out_end - s.out_start)
        .map(|s| s.site_index)
}

fn overlapping_sites(plan: &RustSchemataPlan, span: &RustErrorSpan) -> Vec<usize> {
    plan.out_spans
        .iter()
        .filter(|s| s.out_start < span.byte_end && span.byte_start < s.out_end)
        .map(|s| s.site_index)
        .collect()
}

fn line_matching_sites(plan: &RustSchemataPlan, span: &RustErrorSpan) -> Vec<usize> {
    plan.site_plans
        .iter()
        .filter(|p| {
            p.mode == RustSchemataSiteMode::Schematized
                && p.line >= span.line_start
                && p.line <= span.line_end
        })
        .map(|p| p.site_index)
        .collect()
}

/// Map `rustc` compiler-message error spans in the schematized file to 1-based site IDs.
pub fn map_error_spans_to_site_ids(
    plan: &RustSchemataPlan,
    spans: &[RustErrorSpan],
) -> Vec<usize> {
    let mut found = HashSet::new();
    for span in spans {
        if span.byte_end > span.byte_start {
            if let Some(id) = innermost_containing_site(plan, span) {
                found.insert(id);
                continue;
            }
            let overlaps = overlapping_sites(plan, span);
            if !overlaps.is_empty() {
                found.extend(overlaps);
                continue;
            }
        }
        if span.line_start > 0 {
            found.extend(line_matching_sites(plan, span));
        }
    }
    let mut ids: Vec<usize> = found.into_iter().collect();
    ids.sort_unstable();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_site(line: usize, start: usize, end: usize, orig: &str, mutant: &str, id: &str) -> Site {
        Site {
            file: "src/lib.rs".to_string(),
            namespace: "demo".to_string(),
            form_id: "fn/f".to_string(),
            name: "f".to_string(),
            line,
            start,
            end,
            original: orig.to_string(),
            mutant: mutant.to_string(),
            category: "arithmetic".to_string(),
            mutation_id: id.to_string(),
            anchor_line: line,
        }
    }

    #[test]
    fn line_matching_sites_handles_line_only_and_non_overlapping_spans() {
        let source = "pub fn f(a: i32) -> i32 {\n    let x = a + 1;\n    x - 1\n}\n";
        let plus = source.find('+').expect("plus");
        let minus = source.rfind('-').expect("minus");
        let sites = vec![
            test_site(2, plus, plus + 1, "+", "-", "m-1"),
            test_site(3, minus, minus + 1, "-", "+", "m-2"),
        ];
        let plan = compile_rust_schemata(source, &sites);
        assert_eq!(plan.schematized_count, 2);

        let line_only = RustErrorSpan {
            byte_start: 0,
            byte_end: 0,
            line_start: 2,
            line_end: 2,
        };
        assert_eq!(map_error_spans_to_site_ids(&plan, &[line_only]), vec![1]);

        let outside_bytes_same_line = RustErrorSpan {
            byte_start: plan.transformed_source.len(),
            byte_end: plan.transformed_source.len() + 4,
            line_start: 3,
            line_end: 3,
        };
        assert_eq!(
            map_error_spans_to_site_ids(&plan, &[outside_bytes_same_line]),
            vec![2]
        );
    }

    #[test]
    fn excludes_asymmetric_let_chains_on_left_and_right() {
        for (name, source) in [
            (
                "lhs_let_condition",
                "pub fn f(opt: Option<i32>, flag: bool) -> bool {\n    if let Some(a) = opt && flag { a > 0 } else { false }\n}\n",
            ),
            (
                "rhs_let_condition",
                "pub fn f(opt: Option<i32>, flag: bool) -> bool {\n    if flag && let Some(a) = opt { a > 0 } else { false }\n}\n",
            ),
        ] {
            let amp = source.find("&&").expect("&&");
            let sites = vec![test_site(2, amp, amp + 2, "&&", "||", "m-let")];
            let plan = compile_rust_schemata(source, &sites);
            assert_eq!(
                plan.site_plans[0].mode,
                RustSchemataSiteMode::FallbackSubprocess,
                "{name} must fall back"
            );
            assert!(
                matches!(
                    plan.site_plans[0].reason.as_deref(),
                    Some("let_chain" | "unsupported_construct")
                ),
                "{name} got unexpected reason: {:?}",
                plan.site_plans[0].reason
            );
        }

        let plain = "pub fn f(a: bool, b: bool) -> bool {\n    if a && b { true } else { false }\n}\n";
        let amp = plain.find("&&").expect("&&");
        let plan = compile_rust_schemata(plain, &[test_site(2, amp, amp + 2, "&&", "||", "m-and")]);
        assert_eq!(plan.site_plans[0].mode, RustSchemataSiteMode::Schematized);
    }
}
