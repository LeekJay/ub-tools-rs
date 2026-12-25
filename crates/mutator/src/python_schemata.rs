//! In-memory AST Mutant Schemata compiler for Python files.
//!
//! Compiles eligible mutation sites inside deferred function/lambda bodies into ONE
//! schematized Python source string whose runtime helpers are appended at EOF so
//! source line numbers above are never shifted.
//!
//! Runtime helpers read `builtins.__UB_MUTATOR_ACTIVE__` (an `int` or collection
//! such as `set`/`frozenset`) plus optional `builtins.__UB_MUTATOR_HIT__` and
//! `builtins.__UB_MUTATOR_INFECT__` hooks during baseline probing.
//!
//! Sites that cannot safely run via runtime switching are classified cleanly:
//! - `FallbackInMemory`: top-level/module-init expressions, class bodies, function
//!   defaults/decorators, `and`/`or` containing `await`/`yield`/`:=`/`super()`,
//!   comprehension short-circuit edge cases, or duplicate/overlapping spans.
//! - `FallbackSubprocess`: type annotations, `match` patterns, chained comparisons,
//!   or unsupported operators (such as `not in` / `is not`).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser};

use crate::model::Site;

/// Runtime helpers appended at EOF of transformed Python modules so line numbers stay exact.
pub const PYTHON_SCHEMATA_RUNTIME_HELPERS: &str = r#"
import builtins as _ub_builtins
import math as _ub_math

_UB_MUT_PRIM = (int, float, bool, str, bytes, type(None))


def _ub_mut_is_active(i):
    a = getattr(_ub_builtins, "__UB_MUTATOR_ACTIVE__", 0)
    if type(a) is int:
        return a == i
    return bool(a) and (i in a)


def _ub_mut_hit(i):
    h = getattr(_ub_builtins, "__UB_MUTATOR_HIT__", None)
    if h is not None:
        h(i)
    return _ub_mut_is_active(i)


def _ub_mut_infect(i):
    f = getattr(_ub_builtins, "__UB_MUTATOR_INFECT__", None)
    if f is not None:
        f(i)


def _ub_mut_same(a, b):
    if type(a) is not type(b):
        return False
    if type(a) is float:
        if a != a and b != b:
            return True
        if a == 0.0 and b == 0.0:
            return _ub_math.copysign(1.0, a) == _ub_math.copysign(1.0, b)
    return a == b


def _ub_mut_bin(i, l, r, orig_fn, mut_fn):
    if _ub_mut_hit(i):
        return mut_fn(l, r)
    if getattr(_ub_builtins, "__UB_MUTATOR_INFECT__", None) is not None:
        if type(l) not in _UB_MUT_PRIM or type(r) not in _UB_MUT_PRIM:
            _ub_mut_infect(i)
        else:
            try:
                orig = orig_fn(l, r)
            except Exception:
                _ub_mut_infect(i)
                raise
            try:
                mut = mut_fn(l, r)
            except Exception:
                _ub_mut_infect(i)
                return orig
            if not _ub_mut_same(orig, mut):
                _ub_mut_infect(i)
            return orig
    return orig_fn(l, r)


def _ub_mut_add(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a + b, lambda a, b: a - b)


def _ub_mut_sub(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a - b, lambda a, b: a + b)


def _ub_mut_mul(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a * b, lambda a, b: a / b)


def _ub_mut_div(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a / b, lambda a, b: a * b)


def _ub_mut_gt(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a > b, lambda a, b: a >= b)


def _ub_mut_gte(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a >= b, lambda a, b: a > b)


def _ub_mut_lt(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a < b, lambda a, b: a <= b)


def _ub_mut_lte(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a <= b, lambda a, b: a < b)


def _ub_mut_eq(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a == b, lambda a, b: a != b)


def _ub_mut_neq(i, l, r):
    return _ub_mut_bin(i, l, r, lambda a, b: a != b, lambda a, b: a == b)


def _ub_mut_and(i, l, r_fn):
    if _ub_mut_hit(i):
        return l or r_fn()
    _ub_mut_infect(i)
    return l and r_fn()


def _ub_mut_or(i, l, r_fn):
    if _ub_mut_hit(i):
        return l and r_fn()
    _ub_mut_infect(i)
    return l or r_fn()


def _ub_mut_not(i, v):
    if _ub_mut_hit(i):
        return v
    _ub_mut_infect(i)
    return not v


def _ub_mut_neg(i, v):
    if _ub_mut_hit(i):
        return v
    if getattr(_ub_builtins, "__UB_MUTATOR_INFECT__", None) is not None:
        if type(v) not in _UB_MUT_PRIM:
            _ub_mut_infect(i)
        else:
            try:
                orig = -v
            except Exception:
                _ub_mut_infect(i)
                raise
            if not _ub_mut_same(orig, v):
                _ub_mut_infect(i)
            return orig
    return -v


def _ub_mut_lit(i, orig, mut):
    return mut if _ub_mut_hit(i) else orig
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PythonSchemataSiteMode {
    Schematized,
    FallbackInMemory,
    FallbackSubprocess,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PythonSchemataSitePlan {
    /// 1-based runtime mutant ID (0 is reserved for baseline).
    pub site_index: usize,
    pub mutation_id: String,
    pub mode: PythonSchemataSiteMode,
    pub infection_sound: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PythonSchemataPlan {
    pub transformed_source: String,
    pub site_plans: Vec<PythonSchemataSitePlan>,
    pub schematized_count: usize,
    pub fallback_count: usize,
}

#[derive(Debug, Clone, Copy)]
struct ScopeFlags {
    in_deferred: bool,
    in_comprehension: bool,
    in_type_annotation: bool,
    in_pattern: bool,
}

impl ScopeFlags {
    const ROOT: Self = Self {
        in_deferred: false,
        in_comprehension: false,
        in_type_annotation: false,
        in_pattern: false,
    };
}

const BINARY_HELPERS: &[(&str, &str, &str)] = &[
    ("+", "-", "_ub_mut_add"),
    ("-", "+", "_ub_mut_sub"),
    ("*", "/", "_ub_mut_mul"),
    ("/", "*", "_ub_mut_div"),
    (">", ">=", "_ub_mut_gt"),
    (">=", ">", "_ub_mut_gte"),
    ("<", "<=", "_ub_mut_lt"),
    ("<=", "<", "_ub_mut_lte"),
    ("==", "!=", "_ub_mut_eq"),
    ("!=", "==", "_ub_mut_neq"),
];

const BOOLEAN_HELPERS: &[(&str, &str, &str)] = &[
    ("and", "or", "_ub_mut_and"),
    ("or", "and", "_ub_mut_or"),
];

const COMPREHENSION_KINDS: &[&str] = &[
    "list_comprehension",
    "set_comprehension",
    "dictionary_comprehension",
    "generator_expression",
];

fn lookup_helper(
    table: &'static [(&'static str, &'static str, &'static str)],
    orig: &str,
    mutant: &str,
) -> Option<&'static str> {
    table
        .iter()
        .find(|&&(o, m, _)| o == orig && m == mutant)
        .map(|&(_, _, h)| h)
}

fn node_text<'a>(source: &'a str, node: Node<'_>) -> &'a str {
    source
        .get(node.start_byte()..node.end_byte())
        .unwrap_or_default()
}

fn is_comprehension_kind(kind: &str) -> bool {
    COMPREHENSION_KINDS.contains(&kind)
}

fn child_is_field(parent: Node<'_>, child: Node<'_>, field: &str) -> bool {
    parent
        .child_by_field_name(field)
        .is_some_and(|node| node.id() == child.id())
}

fn child_scope_flags(parent: Node<'_>, child: Node<'_>, flags: ScopeFlags) -> ScopeFlags {
    let pk = parent.kind();
    let in_type = flags.in_type_annotation
        || pk == "type"
        || pk == "type_alias_statement"
        || child_is_field(parent, child, "return_type")
        || child_is_field(parent, child, "type");
    let in_pattern = flags.in_pattern || pk == "case_pattern" || pk == "as_pattern_target";
    let in_comprehension = flags.in_comprehension || is_comprehension_kind(pk);
    let in_deferred = match pk {
        "function_definition" | "lambda" => child_is_field(parent, child, "body"),
        "class_definition" => false,
        "decorated_definition" => false,
        _ => flags.in_deferred,
    };
    ScopeFlags {
        in_deferred,
        in_comprehension,
        in_type_annotation: in_type,
        in_pattern,
    }
}

fn has_lambda_incompatible_node(node: Node<'_>, source: &str) -> bool {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        let kind = cur.kind();
        if matches!(kind, "await" | "yield" | "named_expression") {
            return true;
        }
        if kind == "call"
            && cur
                .child_by_field_name("function")
                .is_some_and(|f| node_text(source, f) == "super")
        {
            return true;
        }
        let mut cursor = cur.walk();
        for child in cur.children(&mut cursor) {
            stack.push(child);
        }
    }
    false
}

fn comparison_parts<'tree>(node: Node<'tree>) -> Option<(Node<'tree>, Node<'tree>, Node<'tree>)> {
    if node.kind() != "comparison_operator" {
        return None;
    }
    let mut cursor = node.walk();
    let children: Vec<Node<'tree>> = node
        .children(&mut cursor)
        .filter(|c| !c.is_extra())
        .collect();
    if children.len() != 3 {
        return None;
    }
    Some((children[0], children[1], children[2]))
}

struct FallbackEntry {
    mode: PythonSchemataSiteMode,
    reason: String,
}

struct IndexedSite<'a> {
    id: usize,
    site: &'a Site,
}

struct PyRewriteCtx<'a> {
    source: &'a str,
    by_span: HashMap<(usize, usize), IndexedSite<'a>>,
    active_ids: HashSet<usize>,
    fallbacks: HashMap<usize, FallbackEntry>,
    infection_sound_ids: HashSet<usize>,
    used_ids: HashSet<usize>,
    sorted_spans: Vec<(usize, usize, usize)>,
}

impl<'a> PyRewriteCtx<'a> {
    fn new(source: &'a str, sites: &'a [Site]) -> Self {
        let mut by_span = HashMap::with_capacity(sites.len());
        let mut active_ids = HashSet::with_capacity(sites.len());
        let mut fallbacks = HashMap::new();
        let mut accepted_spans: Vec<(usize, usize)> = Vec::new();
        let mut order: Vec<(usize, &Site)> = sites.iter().enumerate().collect();
        order.sort_by_key(|(_, s)| (s.start, s.end));

        for (idx, site) in order {
            let id = idx + 1;
            let span = (site.start, site.end);
            let bad_bounds = site.start >= site.end
                || site.end > source.len()
                || source.get(site.start..site.end) != Some(site.original.as_str());
            if bad_bounds {
                fallbacks.insert(
                    id,
                    FallbackEntry {
                        mode: PythonSchemataSiteMode::FallbackSubprocess,
                        reason: "span_mismatch".to_string(),
                    },
                );
                continue;
            }
            let overlaps = accepted_spans
                .iter()
                .any(|&(s, e)| site.start < e && site.end > s);
            if overlaps || by_span.contains_key(&span) {
                fallbacks.insert(
                    id,
                    FallbackEntry {
                        mode: PythonSchemataSiteMode::FallbackInMemory,
                        reason: "overlapping_span".to_string(),
                    },
                );
                continue;
            }
            accepted_spans.push(span);
            by_span.insert(span, IndexedSite { id, site });
            active_ids.insert(id);
        }

        let mut ctx = Self {
            source,
            by_span,
            active_ids,
            fallbacks,
            infection_sound_ids: HashSet::new(),
            used_ids: HashSet::new(),
            sorted_spans: Vec::new(),
        };
        ctx.rebuild_sorted_spans();
        ctx
    }

    fn rebuild_sorted_spans(&mut self) {
        self.sorted_spans = self
            .by_span
            .iter()
            .filter(|(_, entry)| self.active_ids.contains(&entry.id))
            .map(|(&(s, e), entry)| (s, e, entry.id))
            .collect();
        self.sorted_spans.sort_unstable();
    }

    fn mark_fallback(&mut self, id: usize, mode: PythonSchemataSiteMode, reason: &str) {
        self.active_ids.remove(&id);
        self.fallbacks.entry(id).or_insert_with(|| FallbackEntry {
            mode,
            reason: reason.to_string(),
        });
    }

    fn has_active_site_in(&self, start: usize, end: usize) -> bool {
        let pos = self.sorted_spans.partition_point(|&(s, _, _)| s < start);
        for &(s, e, _) in &self.sorted_spans[pos..] {
            if s >= end {
                break;
            }
            if e <= end {
                return true;
            }
        }
        false
    }

    fn active_site_at(&self, node: Node<'_>) -> Option<(usize, &'a Site)> {
        let entry = self.by_span.get(&(node.start_byte(), node.end_byte()))?;
        self.active_ids
            .contains(&entry.id)
            .then_some((entry.id, entry.site))
    }

    fn classify_site_scope(&mut self, id: usize, flags: ScopeFlags) {
        if flags.in_type_annotation {
            self.mark_fallback(id, PythonSchemataSiteMode::FallbackSubprocess, "type_annotation");
        } else if flags.in_pattern {
            self.mark_fallback(id, PythonSchemataSiteMode::FallbackSubprocess, "match_pattern");
        } else if !flags.in_deferred {
            self.mark_fallback(
                id,
                PythonSchemataSiteMode::FallbackInMemory,
                "top_level_module_init",
            );
        }
    }

    fn classify_comparison_fallback(&mut self, node: Node<'_>) {
        if node.kind() != "comparison_operator" {
            return;
        }
        let valid_parts = comparison_parts(node);
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.is_named() || child.is_extra() {
                continue;
            }
            let Some((id, site)) = self.active_site_at(child) else {
                continue;
            };
            let is_single_cmp_op = valid_parts
                .as_ref()
                .is_some_and(|(_, op, _)| op.id() == child.id())
                && lookup_helper(BINARY_HELPERS, &site.original, &site.mutant).is_some();
            if !is_single_cmp_op {
                self.mark_fallback(
                    id,
                    PythonSchemataSiteMode::FallbackSubprocess,
                    "unsupported_comparison",
                );
            }
        }
    }

    fn classify_boolean_fallback(&mut self, node: Node<'_>, flags: ScopeFlags) {
        if node.kind() != "boolean_operator" {
            return;
        }
        let Some(op) = node.child_by_field_name("operator") else {
            return;
        };
        let Some((id, site)) = self.active_site_at(op) else {
            return;
        };
        if lookup_helper(BOOLEAN_HELPERS, &site.original, &site.mutant).is_none() {
            self.mark_fallback(
                id,
                PythonSchemataSiteMode::FallbackSubprocess,
                "unsupported_boolean_op",
            );
            return;
        }
        if flags.in_comprehension {
            self.mark_fallback(
                id,
                PythonSchemataSiteMode::FallbackInMemory,
                "comprehension_edge_case",
            );
            return;
        }
        let rhs_unsafe = node
            .child_by_field_name("right")
            .is_some_and(|rhs| has_lambda_incompatible_node(rhs, self.source));
        if rhs_unsafe {
            self.mark_fallback(
                id,
                PythonSchemataSiteMode::FallbackInMemory,
                "short_circuit_lambda_incompatible",
            );
        }
    }

    fn classify_fallbacks(&mut self, root: Node<'_>) {
        let mut stack = vec![(root, ScopeFlags::ROOT)];
        while let Some((node, flags)) = stack.pop() {
            if !self.has_active_site_in(node.start_byte(), node.end_byte()) {
                continue;
            }
            if let Some((id, _)) = self.active_site_at(node) {
                self.classify_site_scope(id, flags);
            }
            self.classify_comparison_fallback(node);
            self.classify_boolean_fallback(node, flags);
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                stack.push((child, child_scope_flags(node, child, flags)));
            }
        }
        self.rebuild_sorted_spans();
    }

    fn splice_range(
        &self,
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
            out.push_str(&self.source[cursor..start]);
            out.push_str(&replacement);
            cursor = end;
        }
        out.push_str(&self.source[cursor..range_end]);
        out
    }

    fn rewrite_children(&mut self, node: Node<'_>) -> String {
        let mut edits = Vec::new();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if self.has_active_site_in(child.start_byte(), child.end_byte()) {
                edits.push((child.start_byte(), child.end_byte(), self.rewrite_node(child)));
            }
        }
        self.splice_range(node.start_byte(), node.end_byte(), edits)
    }

    fn rewrite_binary_pair(
        &mut self,
        left: Node<'_>,
        right: Node<'_>,
        id: usize,
        helper: &str,
    ) -> String {
        let lhs = self.rewrite_node(left);
        let rhs = self.rewrite_node(right);
        self.used_ids.insert(id);
        self.infection_sound_ids.insert(id);
        format!("({helper}({id}, {lhs}, {rhs}))")
    }

    fn rewrite_boolean(&mut self, node: Node<'_>) -> Option<String> {
        let op = node.child_by_field_name("operator")?;
        let left = node.child_by_field_name("left")?;
        let right = node.child_by_field_name("right")?;
        let (id, site) = self.active_site_at(op)?;
        let helper = lookup_helper(BOOLEAN_HELPERS, &site.original, &site.mutant)?;
        let lhs = self.rewrite_node(left);
        let rhs = self.rewrite_node(right);
        self.used_ids.insert(id);
        self.infection_sound_ids.insert(id);
        Some(format!("({helper}({id}, {lhs}, lambda: ({rhs})))"))
    }

    fn rewrite_unary(&mut self, node: Node<'_>) -> Option<String> {
        let arg = node.child_by_field_name("argument")?;
        let mut cursor = node.walk();
        let op = node
            .children(&mut cursor)
            .find(|c| c.end_byte() <= arg.start_byte() && !c.is_extra())?;
        let (id, site) = self.active_site_at(op)?;
        let helper = match (node.kind(), site.original.as_str(), site.mutant.as_str()) {
            ("not_operator", "not", "") => "_ub_mut_not",
            ("unary_operator", "-", "") => "_ub_mut_neg",
            _ => return None,
        };
        let operand = self.rewrite_node(arg);
        self.used_ids.insert(id);
        self.infection_sound_ids.insert(id);
        Some(format!("({helper}({id}, {operand}))"))
    }

    fn rewrite_literal(&mut self, node: Node<'_>) -> Option<String> {
        let (id, site) = self.active_site_at(node)?;
        let valid = matches!(
            (node.kind(), site.original.as_str(), site.mutant.as_str()),
            ("true", "True", "False")
                | ("false", "False", "True")
                | ("integer", "0", "1")
                | ("integer", "1", "0")
        );
        if !valid {
            return None;
        }
        self.used_ids.insert(id);
        Some(format!("(_ub_mut_lit({id}, {}, {}))", site.original, site.mutant))
    }

    fn rewrite_node(&mut self, node: Node<'_>) -> String {
        if !self.has_active_site_in(node.start_byte(), node.end_byte()) {
            return node_text(self.source, node).to_string();
        }
        let rewritten = match node.kind() {
            "binary_operator" => (|| {
                let op = node.child_by_field_name("operator")?;
                let left = node.child_by_field_name("left")?;
                let right = node.child_by_field_name("right")?;
                let (id, site) = self.active_site_at(op)?;
                let helper = lookup_helper(BINARY_HELPERS, &site.original, &site.mutant)?;
                Some(self.rewrite_binary_pair(left, right, id, helper))
            })(),
            "comparison_operator" => comparison_parts(node).and_then(|(left, op, right)| {
                let (id, site) = self.active_site_at(op)?;
                let helper = lookup_helper(BINARY_HELPERS, &site.original, &site.mutant)?;
                Some(self.rewrite_binary_pair(left, right, id, helper))
            }),
            "boolean_operator" => self.rewrite_boolean(node),
            "not_operator" | "unary_operator" => self.rewrite_unary(node),
            "true" | "false" | "integer" => self.rewrite_literal(node),
            _ => None,
        };
        rewritten.unwrap_or_else(|| self.rewrite_children(node))
    }
}

fn build_site_plans(sites: &[Site], ctx: &PyRewriteCtx<'_>) -> (Vec<PythonSchemataSitePlan>, usize, usize) {
    let mut site_plans = Vec::with_capacity(sites.len());
    let mut schematized_count = 0usize;
    let mut fallback_count = 0usize;

    for (idx, site) in sites.iter().enumerate() {
        let id = idx + 1;
        if ctx.used_ids.contains(&id) {
            schematized_count += 1;
            site_plans.push(PythonSchemataSitePlan {
                site_index: id,
                mutation_id: site.mutation_id.clone(),
                mode: PythonSchemataSiteMode::Schematized,
                infection_sound: ctx.infection_sound_ids.contains(&id),
                reason: None,
            });
            continue;
        }
        fallback_count += 1;
        let (mode, reason) = match ctx.fallbacks.get(&id) {
            Some(entry) => (entry.mode, entry.reason.clone()),
            None => (
                PythonSchemataSiteMode::FallbackSubprocess,
                "unsupported_python_syntax".to_string(),
            ),
        };
        site_plans.push(PythonSchemataSitePlan {
            site_index: id,
            mutation_id: site.mutation_id.clone(),
            mode,
            infection_sound: false,
            reason: Some(reason),
        });
    }

    (site_plans, schematized_count, fallback_count)
}

/// Compile selected Python mutation sites into a single schematized source string.
pub fn compile_python_schemata(source: &str, sites: &[Site]) -> Result<PythonSchemataPlan, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .map_err(|e| format!("failed to load tree-sitter-python: {e}"))?;
    let tree = parser
        .parse(source.as_bytes(), None)
        .ok_or_else(|| "tree-sitter-python parse returned None".to_string())?;

    let mut ctx = PyRewriteCtx::new(source, sites);
    ctx.classify_fallbacks(tree.root_node());
    let mut transformed = ctx.rewrite_children(tree.root_node());
    let (site_plans, schematized_count, fallback_count) = build_site_plans(sites, &ctx);

    if schematized_count > 0 {
        if !transformed.ends_with('\n') {
            transformed.push('\n');
        }
        transformed.push_str(PYTHON_SCHEMATA_RUNTIME_HELPERS);
    }

    Ok(PythonSchemataPlan {
        transformed_source: transformed,
        site_plans,
        schematized_count,
        fallback_count,
    })
}
