use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use rayon::prelude::*;
use ub_runtime::{
    CacheDecoder, CacheEncoder, ChangedLines, FileStamp, load_cache_file, repo_cache_path,
    save_cache_file,
};

use crate::discover::RepoFile;
use crate::model::{CheckDirection, Finding, Severity};
use crate::parser::{
    end_line, is_rust_cfg_test, node_text, parse_units, preceding_rust_attrs, start_line,
};

const GUARD_CACHE_TOOL: &str = "ub-check-guard";
const GUARD_CACHE_VERSION: u32 = 1;
const MAX_CACHED_FILES: usize = 500_000;

#[derive(Debug, Clone)]
struct TestCaseInfo {
    name: String,
    start_line: usize,
    end_line: usize,
    assertion_count: usize,
    exempt_from_assert_check: bool,
}

#[derive(Debug, Clone)]
struct CachedGuardEntry {
    stamp: FileStamp,
    findings: Vec<Finding>,
}

/// Checks whether `line_1based` or its immediate predecessor has `// ub-guard-allow: <reason>` with at least 3 non-whitespace chars of reason.
pub fn has_inline_allow(lines: &[&str], line_1based: usize) -> bool {
    if line_1based == 0 || lines.is_empty() {
        return false;
    }
    let check_idx = |idx: usize| -> bool {
        let Some(raw) = lines.get(idx) else {
            return false;
        };
        let Some((_, after)) = raw.split_once("ub-guard-allow:") else {
            return false;
        };
        let cleaned = after
            .trim()
            .trim_end_matches("*/")
            .trim_end_matches("-->")
            .trim();
        cleaned.chars().filter(|c| !c.is_whitespace()).count() >= 3
    };
    let idx = line_1based - 1;
    check_idx(idx) || (idx > 0 && check_idx(idx - 1))
}

fn non_comment_named_children<'a>(node: tree_sitter::Node<'a>) -> Vec<tree_sitter::Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| {
            let k = child.kind();
            !k.contains("comment") && k != "empty_statement"
        })
        .collect()
}

struct ScanCtx<'a> {
    grammar: &'a str,
    data: &'a [u8],
    lines: &'a [&'a str],
    file: &'a str,
    supp_sev: Severity,
    out: Vec<Finding>,
    tests: Vec<TestCaseInfo>,
}

impl<'a> ScanCtx<'a> {
    fn push(&mut self, rule: &str, severity: Severity, line: usize, end: usize, message: String) {
        if has_inline_allow(self.lines, line) {
            return;
        }
        self.out.push(Finding {
            direction: CheckDirection::Guard,
            rule: rule.to_string(),
            severity,
            file: self.file.to_string(),
            line,
            end_line: end.max(line),
            message,
            related: Vec::new(),
        });
    }

    fn push_node(&mut self, rule: &str, severity: Severity, node: tree_sitter::Node<'_>, message: String) {
        self.push(rule, severity, start_line(node), end_line(node), message);
    }

    fn record_test(
        &mut self,
        name: String,
        node: tree_sitter::Node<'_>,
        assertion_count: usize,
        exempt: bool,
        empty_msg: String,
    ) {
        let s_line = start_line(node);
        let e_line = end_line(node);
        if !exempt && assertion_count == 0 {
            self.push(
                "guard.assertionless_test",
                self.supp_sev,
                s_line,
                e_line,
                empty_msg,
            );
        }
        self.tests.push(TestCaseInfo {
            name,
            start_line: s_line,
            end_line: e_line,
            assertion_count,
            exempt_from_assert_check: exempt,
        });
    }
}

fn check_comment_suppression(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    let text = node_text(ctx.data, node);
    let sev = ctx.supp_sev;

    if text.contains("@ts-ignore") {
        ctx.push_node(
            "guard.type_or_lint_suppression",
            sev,
            node,
            "suppresses TypeScript check with @ts-ignore".to_string(),
        );
        return;
    }
    if text.contains("@ts-nocheck") {
        ctx.push_node(
            "guard.type_or_lint_suppression",
            sev,
            node,
            "disables TypeScript checks for file with @ts-nocheck".to_string(),
        );
        return;
    }
    if let Some((_, after)) = text.split_once("@ts-expect-error") {
        let reason = after.trim().trim_end_matches("*/").trim();
        if reason.chars().filter(|c| !c.is_whitespace()).count() < 3 {
            ctx.push_node(
                "guard.type_or_lint_suppression",
                sev,
                node,
                "@ts-expect-error must include an explanation (>= 3 chars)".to_string(),
            );
            return;
        }
    }
    if text.contains("eslint-disable") {
        ctx.push_node(
            "guard.type_or_lint_suppression",
            sev,
            node,
            "suppresses lint rule with eslint-disable".to_string(),
        );
        return;
    }
    let stripped_hash = text.trim_start().trim_start_matches('#').trim_start();
    if stripped_hash.starts_with("type: ignore")
        || stripped_hash.starts_with("noqa")
        || stripped_hash.starts_with("pylint: disable")
    {
        ctx.push_node(
            "guard.type_or_lint_suppression",
            sev,
            node,
            format!("suppresses Python lint/type check: {}", text.trim()),
        );
        return;
    }
    let stripped_slash = text
        .trim_start()
        .trim_start_matches("//")
        .trim_start_matches("/*")
        .trim_start();
    if stripped_slash.starts_with("nolint") {
        ctx.push_node(
            "guard.type_or_lint_suppression",
            sev,
            node,
            "suppresses Go linter with //nolint".to_string(),
        );
    }
}

const JS_SWALLOW_LITERALS: &[&str] = &["null", "undefined", "false", "[]", "{}"];
const PYTHON_SWALLOW_LITERALS: &[&str] = &["None", "False", "0", "\"\"", "''", "[]", "{}"];

fn is_empty_literal_return(
    stmt: tree_sitter::Node<'_>,
    data: &[u8],
    allowed: &[&str],
) -> bool {
    if stmt.kind() != "return_statement" {
        return false;
    }
    let kids = non_comment_named_children(stmt);
    if kids.len() != 1 {
        return false;
    }
    let val = node_text(data, kids[0]).trim();
    allowed.contains(&val)
}

fn is_python_pass_or_ellipsis(stmt: tree_sitter::Node<'_>) -> bool {
    if stmt.kind() == "pass_statement" {
        return true;
    }
    if stmt.kind() == "expression_statement" {
        let kids = non_comment_named_children(stmt);
        return kids.len() == 1 && kids[0].kind() == "ellipsis";
    }
    false
}

fn is_go_err_nil_check(cond: tree_sitter::Node<'_>, data: &[u8]) -> bool {
    if cond.kind() != "binary_expression" {
        return false;
    }
    let Some(left) = cond.child_by_field_name("left") else {
        return false;
    };
    let Some(right) = cond.child_by_field_name("right") else {
        return false;
    };
    let Some(op) = cond.child_by_field_name("operator") else {
        return false;
    };
    if node_text(data, op) != "!=" {
        return false;
    }
    let l = node_text(data, left).trim();
    let r = node_text(data, right).trim();
    (l == "err" && r == "nil") || (l == "nil" && r == "err")
}

fn check_js_ts_catch(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    let mut cursor = node.walk();
    let Some(body) = node
        .named_children(&mut cursor)
        .find(|c| c.kind() == "statement_block")
    else {
        return;
    };
    let stmts = non_comment_named_children(body);
    if stmts.is_empty() {
        ctx.push_node(
            "guard.empty_error_handler",
            Severity::Error,
            node,
            "empty catch block silently swallows errors".to_string(),
        );
    } else if stmts.len() == 1 && is_empty_literal_return(stmts[0], ctx.data, JS_SWALLOW_LITERALS) {
        ctx.push_node(
            "guard.broad_error_swallow",
            Severity::Warning,
            node,
            "catch block swallows error and returns a fallback literal".to_string(),
        );
    }
}

fn check_python_except(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    let mut cursor = node.walk();
    let Some(body) = node
        .named_children(&mut cursor)
        .find(|c| c.kind() == "block")
    else {
        return;
    };
    let stmts = non_comment_named_children(body);
    if stmts.is_empty() || (stmts.len() == 1 && is_python_pass_or_ellipsis(stmts[0])) {
        ctx.push_node(
            "guard.empty_error_handler",
            Severity::Error,
            node,
            "empty except block silently swallows errors".to_string(),
        );
        return;
    }

    let header = node_text(ctx.data, node)
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    let is_broad = header.starts_with("except:")
        || header.starts_with("except Exception")
        || header.starts_with("except BaseException");
    if is_broad && stmts.len() == 1 && is_empty_literal_return(stmts[0], ctx.data, PYTHON_SWALLOW_LITERALS) {
        ctx.push_node(
            "guard.broad_error_swallow",
            Severity::Warning,
            node,
            "broad except handler swallows error and returns a fallback literal".to_string(),
        );
    }
}

fn check_rust_match_arm(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    let kids = non_comment_named_children(node);
    let Some(pattern) = kids.iter().find(|c| c.kind() == "match_pattern") else {
        return;
    };
    if !node_text(ctx.data, *pattern).contains("Err(") {
        return;
    }
    let Some(body) = kids.last() else {
        return;
    };
    if body.id() == pattern.id() {
        return;
    }
    let empty = match body.kind() {
        "unit_expression" => true,
        "block" => non_comment_named_children(*body).is_empty(),
        _ => false,
    };
    if empty {
        ctx.push_node(
            "guard.empty_error_handler",
            Severity::Error,
            node,
            "Err(_) match arm ignores the error with an empty body".to_string(),
        );
    }
}

fn check_go_if_err(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    let Some(cond) = node.child_by_field_name("condition") else {
        return;
    };
    if !is_go_err_nil_check(cond, ctx.data) {
        return;
    }
    let Some(conseq) = node.child_by_field_name("consequence") else {
        return;
    };
    let body_items = non_comment_named_children(conseq);
    let empty = if body_items.is_empty() {
        true
    } else if body_items.len() == 1 && body_items[0].kind() == "statement_list" {
        non_comment_named_children(body_items[0]).is_empty()
    } else {
        false
    };
    if empty {
        ctx.push_node(
            "guard.empty_error_handler",
            Severity::Error,
            node,
            "empty `if err != nil` block silently ignores error".to_string(),
        );
    }
}

fn check_java_or_swift_catch(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    if node.kind() == "catch_clause" {
        let mut cursor = node.walk();
        if let Some(block) = node
            .named_children(&mut cursor)
            .find(|c| c.kind() == "block")
            && non_comment_named_children(block).is_empty()
        {
            ctx.push_node(
                "guard.empty_error_handler",
                Severity::Error,
                node,
                "empty catch block silently swallows errors".to_string(),
            );
        }
        return;
    }
    if node.kind() == "catch_block" {
        let stmts: Vec<_> = non_comment_named_children(node)
            .into_iter()
            .filter(|c| c.kind() != "catch_keyword" && c.kind() != "pattern")
            .collect();
        let empty = stmts.is_empty()
            || (stmts.len() == 1
                && stmts[0].kind() == "statements"
                && non_comment_named_children(stmts[0]).is_empty());
        if empty {
            ctx.push_node(
                "guard.empty_error_handler",
                Severity::Error,
                node,
                "empty catch block silently swallows errors".to_string(),
            );
        }
    }
}

fn check_clojure_catch(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    if node.kind() != "list_lit" {
        return;
    }
    let kids = non_comment_named_children(node);
    if kids.len() < 3 || node_text(ctx.data, kids[0]) != "catch" {
        return;
    }
    let body = &kids[3..];
    let empty = body.is_empty() || (body.len() == 1 && node_text(ctx.data, body[0]) == "nil");
    if empty {
        ctx.push_node(
            "guard.empty_error_handler",
            Severity::Error,
            node,
            "empty Clojure (catch ...) form silently swallows errors".to_string(),
        );
    }
}

fn check_ts_unsafe_any(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    let sev = ctx.supp_sev;
    match node.kind() {
        "as_expression" => {
            let kids = non_comment_named_children(node);
            if kids.last().is_some_and(|k| {
                k.kind() == "predefined_type" && node_text(ctx.data, *k).trim() == "any"
            }) {
                ctx.push_node(
                    "guard.unsafe_type_escape",
                    sev,
                    node,
                    "casts expression to `any` (`as any`)".to_string(),
                );
            }
        }
        "type_annotation" => {
            let kids = non_comment_named_children(node);
            if kids.len() == 1
                && kids[0].kind() == "predefined_type"
                && node_text(ctx.data, kids[0]).trim() == "any"
            {
                ctx.push_node(
                    "guard.unsafe_type_escape",
                    sev,
                    node,
                    "uses explicit `: any` type annotation".to_string(),
                );
            }
        }
        _ => {}
    }
}

fn check_prod_node(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    let kind = node.kind();
    if kind.contains("comment") {
        check_comment_suppression(node, ctx);
        return;
    }
    let sev = ctx.supp_sev;
    match ctx.grammar {
        "javascript" | "typescript" | "tsx" => {
            if kind == "catch_clause" {
                check_js_ts_catch(node, ctx);
            } else if ctx.grammar != "javascript" {
                check_ts_unsafe_any(node, ctx);
            }
        }
        "python" => {
            if kind == "except_clause" {
                check_python_except(node, ctx);
            }
        }
        "rust" => {
            if matches!(kind, "attribute_item" | "inner_attribute_item") {
                let txt = node_text(ctx.data, node).trim();
                if txt.starts_with("#[allow(") || txt.starts_with("#![allow(") {
                    ctx.push_node(
                        "guard.type_or_lint_suppression",
                        sev,
                        node,
                        format!("suppresses Rust warning with {txt}"),
                    );
                }
            } else if kind == "match_arm" {
                check_rust_match_arm(node, ctx);
            }
        }
        "go" => {
            if kind == "if_statement" {
                check_go_if_err(node, ctx);
            }
        }
        "java" => {
            if kind == "catch_clause" {
                check_java_or_swift_catch(node, ctx);
            } else if matches!(kind, "annotation" | "marker_annotation")
                && node_text(ctx.data, node).trim().starts_with("@SuppressWarnings")
            {
                ctx.push_node(
                    "guard.type_or_lint_suppression",
                    sev,
                    node,
                    "suppresses Java warning with @SuppressWarnings".to_string(),
                );
            }
        }
        "swift" => {
            if kind == "catch_block" {
                check_java_or_swift_catch(node, ctx);
            }
        }
        "clojure" => check_clojure_catch(node, ctx),
        _ => {}
    }
}

fn is_assert_callee_text(callee: &str) -> bool {
    let lower = callee.to_ascii_lowercase();
    let trimmed = lower.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains("console.") || trimmed.contains("logger.") || trimmed.starts_with("log.") {
        return false;
    }
    const TOKENS: &[&str] = &[
        "assert",
        "expect",
        "should",
        "verify",
        "rejects",
        "resolves",
        "tothrow",
        "panic",
        "raises",
        "fail",
        "fatal",
        "require",
        "check",
        "matchsnapshot",
    ];
    if TOKENS.iter().any(|tok| trimmed.contains(tok)) {
        return true;
    }
    let last_seg = trimmed
        .rsplit(['.', ':', '/'])
        .next()
        .unwrap_or(trimmed);
    matches!(last_seg, "error" | "errorf")
}

fn count_assertions_in_subtree(root: tree_sitter::Node<'_>, grammar: &str, data: &[u8]) -> usize {
    let mut count = 0usize;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        let is_hit = match grammar {
            "rust" => {
                if kind == "macro_invocation" {
                    node.child_by_field_name("macro")
                        .is_some_and(|m| is_assert_callee_text(node_text(data, m)))
                } else if kind == "call_expression" {
                    node.child_by_field_name("function")
                        .is_some_and(|f| is_assert_callee_text(node_text(data, f)))
                } else {
                    false
                }
            }
            "python" => {
                if kind == "assert_statement" {
                    true
                } else if kind == "call" {
                    node.child_by_field_name("function")
                        .is_some_and(|f| is_assert_callee_text(node_text(data, f)))
                } else {
                    false
                }
            }
            "java" => {
                kind == "assert_statement"
                    || (kind == "method_invocation"
                        && node
                            .child_by_field_name("name")
                            .is_some_and(|n| is_assert_callee_text(node_text(data, n))))
            }
            _ => {
                kind == "call_expression"
                    && node
                        .child_by_field_name("function")
                        .is_some_and(|f| is_assert_callee_text(node_text(data, f)))
            }
        };
        if is_hit {
            count += 1;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    count
}

fn js_test_name_from_call(call: tree_sitter::Node<'_>, data: &[u8]) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let kids = non_comment_named_children(args);
    let has_cb = kids.iter().any(|k| {
        matches!(
            k.kind(),
            "arrow_function" | "function_expression" | "function"
        )
    });
    if !has_cb {
        return None;
    }
    let name = kids
        .first()
        .map(|n| node_text(data, *n).trim().trim_matches(['"', '\'', '`']))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("line:{}", start_line(call)));
    Some(name)
}

fn body_has_try_operator(node: tree_sitter::Node<'_>) -> bool {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "try_expression" {
            return true;
        }
        let mut cursor = cur.walk();
        for child in cur.children(&mut cursor) {
            stack.push(child);
        }
    }
    false
}

fn rust_test_info(fn_node: tree_sitter::Node<'_>, data: &[u8]) -> Option<TestCaseInfo> {
    let attrs = preceding_rust_attrs(data, fn_node);
    let is_test = attrs.iter().any(|(_, txt)| {
        let t = txt.trim();
        t == "#[test]" || (t.contains("::test") && !t.contains("cfg("))
    });
    if !is_test {
        return None;
    }
    let name = fn_node
        .child_by_field_name("name")
        .map(|n| node_text(data, n).to_string())
        .unwrap_or_else(|| format!("line:{}", start_line(fn_node)));
    let should_panic = attrs.iter().any(|(_, txt)| txt.contains("should_panic"));
    let returns_result = fn_node
        .child_by_field_name("return_type")
        .is_some_and(|rt| node_text(data, rt).contains("Result"));
    let has_try = fn_node
        .child_by_field_name("body")
        .is_some_and(body_has_try_operator);
    let assertion_count = count_assertions_in_subtree(fn_node, "rust", data);
    Some(TestCaseInfo {
        name,
        start_line: start_line(fn_node),
        end_line: end_line(fn_node),
        assertion_count,
        exempt_from_assert_check: should_panic || (returns_result && has_try),
    })
}

fn check_js_test_node(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    if node.kind() != "call_expression" {
        return;
    }
    let Some(callee) = node.child_by_field_name("function") else {
        return;
    };
    let callee_txt = node_text(ctx.data, callee).trim();
    if matches!(
        callee_txt,
        "it.skip"
            | "test.skip"
            | "describe.skip"
            | "xit"
            | "xtest"
            | "xdescribe"
            | "it.only"
            | "test.only"
            | "describe.only"
    ) {
        ctx.push_node(
            "guard.skipped_test",
            Severity::Error,
            node,
            format!("skipped or focused test call `{callee_txt}`"),
        );
        return;
    }
    if matches!(callee_txt, "it" | "test")
        && let Some(test_name) = js_test_name_from_call(node, ctx.data)
    {
        let count = count_assertions_in_subtree(node, ctx.grammar, ctx.data);
        let msg = format!("test `{test_name}` contains no assertions");
        ctx.record_test(test_name, node, count, false, msg);
    }
}

fn check_rust_test_node(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    if node.kind() != "function_item" {
        return;
    }
    let attrs = preceding_rust_attrs(ctx.data, node);
    for (attr_line, attr_txt) in &attrs {
        let t = attr_txt.trim();
        if t == "#[ignore]" || t.starts_with("#[ignore ") || t.starts_with("#[ignore=") {
            ctx.push(
                "guard.skipped_test",
                Severity::Error,
                *attr_line,
                start_line(node),
                "ignored Rust test with #[ignore]".to_string(),
            );
        }
    }
    if let Some(info) = rust_test_info(node, ctx.data) {
        let msg = format!("Rust test `{}` contains no assertions", info.name);
        ctx.record_test(
            info.name,
            node,
            info.assertion_count,
            info.exempt_from_assert_check,
            msg,
        );
    }
}

fn check_python_test_node(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    match node.kind() {
        "decorator" => {
            let txt = node_text(ctx.data, node);
            if txt.contains("pytest.mark.skip") || txt.contains("unittest.skip") {
                ctx.push_node(
                    "guard.skipped_test",
                    Severity::Error,
                    node,
                    format!("skipped Python test decorator `{}`", txt.trim()),
                );
            }
        }
        "call" => {
            if let Some(callee) = node.child_by_field_name("function") {
                let c = node_text(ctx.data, callee).trim();
                if matches!(c, "pytest.skip" | "self.skipTest" | "unittest.skip") {
                    ctx.push_node(
                        "guard.skipped_test",
                        Severity::Error,
                        node,
                        format!("skips Python test via `{c}`"),
                    );
                }
            }
        }
        "function_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(ctx.data, name_node);
                if name.starts_with("test_") {
                    let count = count_assertions_in_subtree(node, ctx.grammar, ctx.data);
                    let msg = format!("Python test `{name}` contains no assertions");
                    ctx.record_test(name.to_string(), node, count, false, msg);
                }
            }
        }
        _ => {}
    }
}

fn check_go_test_node(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    match node.kind() {
        "call_expression" => {
            if let Some(callee) = node.child_by_field_name("function") {
                let c = node_text(ctx.data, callee).trim();
                if matches!(c, "t.Skip" | "t.Skipf" | "t.SkipNow") {
                    ctx.push_node(
                        "guard.skipped_test",
                        Severity::Error,
                        node,
                        format!("skips Go test with `{c}`"),
                    );
                }
            }
        }
        "function_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(ctx.data, name_node);
                let is_go_test = name.starts_with("Test")
                    && node
                        .child_by_field_name("parameters")
                        .is_some_and(|p| node_text(ctx.data, p).contains("testing.T"));
                if is_go_test {
                    let count = count_assertions_in_subtree(node, ctx.grammar, ctx.data);
                    let msg = format!("Go test `{name}` contains no assertions");
                    ctx.record_test(name.to_string(), node, count, false, msg);
                }
            }
        }
        _ => {}
    }
}

fn check_java_test_node(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    if matches!(node.kind(), "marker_annotation" | "annotation") {
        let txt = node_text(ctx.data, node).trim();
        if txt.starts_with("@Disabled") || txt.starts_with("@Ignore") {
            ctx.push_node(
                "guard.skipped_test",
                Severity::Error,
                node,
                format!("skips Java test with `{txt}`"),
            );
        }
        return;
    }
    if node.kind() != "method_declaration" {
        return;
    }
    let mod_txt = node
        .named_children(&mut node.walk())
        .find(|c| c.kind() == "modifiers")
        .map(|m| node_text(ctx.data, m))
        .unwrap_or("");
    if mod_txt.contains("@Test") {
        let exempt = mod_txt.contains("expected");
        let name = node
            .child_by_field_name("name")
            .map(|n| node_text(ctx.data, n).to_string())
            .unwrap_or_else(|| format!("line:{}", start_line(node)));
        let count = count_assertions_in_subtree(node, ctx.grammar, ctx.data);
        let msg = format!("Java test `{name}` contains no assertions");
        ctx.record_test(name, node, count, exempt, msg);
    }
}

fn check_test_node(node: tree_sitter::Node<'_>, ctx: &mut ScanCtx<'_>) {
    match ctx.grammar {
        "javascript" | "typescript" | "tsx" => check_js_test_node(node, ctx),
        "rust" => check_rust_test_node(node, ctx),
        "python" => check_python_test_node(node, ctx),
        "go" => check_go_test_node(node, ctx),
        "java" => check_java_test_node(node, ctx),
        _ => {}
    }
}

fn walk_unit(node: tree_sitter::Node<'_>, in_test_ctx: bool, ctx: &mut ScanCtx<'_>) {
    let next_in_test = if !in_test_ctx && ctx.grammar == "rust" && node.kind() == "mod_item" {
        is_rust_cfg_test(ctx.data, node)
    } else {
        in_test_ctx
    };

    if next_in_test {
        check_test_node(node, ctx);
    } else {
        check_prod_node(node, ctx);
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_unit(child, next_in_test, ctx);
    }
}

fn scan_source(
    source: &str,
    rf: &RepoFile,
    is_incremental: bool,
) -> (Vec<Finding>, Vec<TestCaseInfo>) {
    let units = parse_units(source, rf.language, &rf.rel_posix);
    let data = source.as_bytes();
    let lines: Vec<&str> = source.lines().collect();
    let supp_sev = if is_incremental {
        Severity::Error
    } else {
        Severity::Warning
    };
    let mut findings = Vec::new();
    let mut tests = Vec::new();
    for unit in &units {
        let mut ctx = ScanCtx {
            grammar: unit.grammar,
            data,
            lines: &lines,
            file: &rf.rel_posix,
            supp_sev,
            out: std::mem::take(&mut findings),
            tests: std::mem::take(&mut tests),
        };
        walk_unit(unit.tree.root_node(), rf.is_test, &mut ctx);
        findings = ctx.out;
        tests = ctx.tests;
    }
    (findings, tests)
}

fn extract_tests_only(source: &str, rf: &RepoFile) -> Vec<TestCaseInfo> {
    let (_, tests) = scan_source(source, rf, true);
    tests
}

fn check_deleted_assertions(
    rf: &RepoFile,
    changed: &ChangedLines,
    base_source: &str,
    head_source: &str,
    head_tests: &[TestCaseInfo],
    out: &mut Vec<Finding>,
) {
    let head_lines: Vec<&str> = head_source.lines().collect();
    let base_tests = extract_tests_only(base_source, rf);
    let mut base_counts: HashMap<&str, usize> = HashMap::new();
    for t in &base_tests {
        let entry = base_counts.entry(t.name.as_str()).or_insert(0);
        *entry = (*entry).max(t.assertion_count);
    }
    for t in head_tests {
        let Some(&base_count) = base_counts.get(t.name.as_str()) else {
            continue;
        };
        if t.assertion_count < base_count
            && changed.overlaps(t.start_line, t.end_line)
            && !has_inline_allow(&head_lines, t.start_line)
        {
            out.push(Finding {
                direction: CheckDirection::Guard,
                rule: "guard.deleted_assertions".to_string(),
                severity: Severity::Error,
                file: rf.rel_posix.clone(),
                line: t.start_line,
                end_line: t.end_line.max(t.start_line),
                message: format!(
                    "test `{}` reduced assertions from {base_count} to {}",
                    t.name, t.assertion_count
                ),
                related: Vec::new(),
            });
        }
    }
}

/// Run `guard` in Incremental mode strictly over changed files (`O(changed_files)`).
pub fn run_incremental(
    changed_files: &[(RepoFile, ChangedLines)],
    base_contents: &HashMap<String, String>,
) -> (Vec<Finding>, usize) {
    let results: Vec<Vec<Finding>> = changed_files
        .par_iter()
        .map(|(rf, lines)| {
            let Ok(source) = std::fs::read_to_string(&rf.abs_path) else {
                return Vec::new();
            };
            let (mut findings, head_tests) = scan_source(&source, rf, true);
            findings.retain(|f| lines.overlaps(f.line, f.end_line));
            if let Some(base_src) = base_contents.get(&rf.rel_posix) {
                check_deleted_assertions(rf, lines, base_src, &source, &head_tests, &mut findings);
            }
            findings
        })
        .collect();

    let findings = results.into_iter().flatten().collect();
    (findings, changed_files.len())
}

fn encode_guard_cache(entries: &BTreeMap<String, CachedGuardEntry>) -> Vec<u8> {
    let mut enc = CacheEncoder::new();
    let count = entries.len().min(MAX_CACHED_FILES);
    enc.write_usize(count);
    for (rel, entry) in entries.iter().take(count) {
        enc.write_str(rel);
        enc.write_stamp(entry.stamp);
        enc.write_usize(entry.findings.len());
        for f in &entry.findings {
            enc.write_str(&f.rule);
            enc.write_u8(match f.severity {
                Severity::Error => 0,
                Severity::Warning => 1,
                Severity::Info => 2,
            });
            enc.write_usize(f.line);
            enc.write_usize(f.end_line);
            enc.write_raw_str(&f.message);
        }
    }
    enc.finish(GUARD_CACHE_VERSION)
}

fn decode_guard_cache(bytes: &[u8]) -> Option<HashMap<String, CachedGuardEntry>> {
    let mut dec = CacheDecoder::new(bytes, GUARD_CACHE_VERSION)?;
    let count = dec.read_usize()?;
    if count > MAX_CACHED_FILES {
        return None;
    }
    let mut out = HashMap::with_capacity(count.min(65_536));
    for _ in 0..count {
        let rel = dec.read_str()?.to_string();
        let stamp = dec.read_stamp()?;
        let n = dec.read_usize()?;
        if n > 50_000 {
            return None;
        }
        let mut findings = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            let rule = dec.read_str()?.to_string();
            let severity = match dec.read_u8()? {
                0 => Severity::Error,
                1 => Severity::Warning,
                2 => Severity::Info,
                _ => return None,
            };
            let line = dec.read_usize()?;
            let end_line = dec.read_usize()?;
            let message = dec.read_raw_str()?.to_string();
            findings.push(Finding {
                direction: CheckDirection::Guard,
                rule,
                severity,
                file: rel.clone(),
                line,
                end_line,
                message,
                related: Vec::new(),
            });
        }
        out.insert(rel, CachedGuardEntry { stamp, findings });
    }
    if !dec.is_eof() {
        return None;
    }
    Some(out)
}

/// Run `guard` across all repository files in parallel with optional `UBC1` per-file caching.
pub fn run_full(
    root: &Path,
    files: &[RepoFile],
    use_cache: bool,
) -> (Vec<Finding>, usize, usize) {
    let cache_path = use_cache.then(|| repo_cache_path(GUARD_CACHE_TOOL, GUARD_CACHE_VERSION, root));
    let prior = cache_path
        .as_deref()
        .and_then(load_cache_file)
        .and_then(|bytes| decode_guard_cache(&bytes))
        .unwrap_or_default();

    struct FileResult {
        rel: String,
        stamp: Option<FileStamp>,
        findings: Vec<Finding>,
        was_miss: bool,
    }

    let per_file: Vec<FileResult> = files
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
                return FileResult {
                    rel: rf.rel_posix.clone(),
                    stamp: Some(st),
                    findings: cached.findings.clone(),
                    was_miss: false,
                };
            }
            let findings = std::fs::read_to_string(&rf.abs_path)
                .map(|src| scan_source(&src, rf, false).0)
                .unwrap_or_default();
            FileResult {
                rel: rf.rel_posix.clone(),
                stamp,
                findings,
                was_miss: true,
            }
        })
        .collect();

    let hits = per_file.iter().filter(|r| !r.was_miss).count();
    let misses = per_file.len().saturating_sub(hits);
    let active_cacheable = per_file.iter().filter(|r| r.stamp.is_some()).count();

    let mut all_findings = Vec::new();
    if let Some(path) = cache_path
        && (misses > 0 || prior.len() != active_cacheable)
    {
        let mut next_entries = BTreeMap::new();
        for res in per_file {
            if let Some(st) = res.stamp {
                next_entries.insert(
                    res.rel,
                    CachedGuardEntry {
                        stamp: st,
                        findings: res.findings.clone(),
                    },
                );
            }
            all_findings.extend(res.findings);
        }
        save_cache_file(&path, &encode_guard_cache(&next_entries));
    } else {
        for res in per_file {
            all_findings.extend(res.findings);
        }
    }

    (all_findings, hits, misses)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn rf(rel: &str, language: &'static str, is_test: bool) -> RepoFile {
        RepoFile {
            abs_path: PathBuf::from(rel),
            rel_posix: rel.to_string(),
            language,
            is_test,
        }
    }

    #[test]
    fn inline_allow_requires_substantive_reason() {
        let lines = vec!["// ub-guard-allow: ok", "try {} catch (e) {}"];
        assert!(!has_inline_allow(&lines, 2));

        let bare = vec!["// ub-guard-allow:", "try {} catch (e) {}"];
        assert!(!has_inline_allow(&bare, 2));

        let valid = vec!["// ub-guard-allow: legacy handler", "try {} catch (e) {}"];
        assert!(has_inline_allow(&valid, 2));
    }

    #[test]
    fn detects_prod_rules_across_languages() {
        let ts_src = "export function f(x: any) {\n  // @ts-ignore\n  const y = x as any;\n  try { return y; } catch (e) {}\n}\n";
        let (ts_findings, _) = scan_source(ts_src, &rf("src/a.ts", "typescript", false), true);
        let rules: Vec<&str> = ts_findings.iter().map(|f| f.rule.as_str()).collect();
        assert!(rules.contains(&"guard.unsafe_type_escape"));
        assert!(rules.contains(&"guard.type_or_lint_suppression"));
        assert!(rules.contains(&"guard.empty_error_handler"));

        let py_src = "def f():\n    try:\n        return 1\n    except Exception:\n        return None\n\ndef g():\n    try:\n        return 2\n    except ValueError:\n        pass\n";
        let (py_findings, _) = scan_source(py_src, &rf("src/a.py", "python", false), true);
        let py_rules: Vec<&str> = py_findings.iter().map(|f| f.rule.as_str()).collect();
        assert!(py_rules.contains(&"guard.broad_error_swallow"));
        assert!(py_rules.contains(&"guard.empty_error_handler"));

        let go_src = "package p\nfunc f() {\n    if err != nil {}\n}\n";
        let (go_findings, _) = scan_source(go_src, &rf("src/a.go", "go", false), true);
        assert!(
            go_findings
                .iter()
                .any(|f| f.rule == "guard.empty_error_handler")
        );

        let swift_src = "func f() {\n    do { try g() } catch {}\n}\n";
        let (swift_findings, _) = scan_source(swift_src, &rf("Sources/a.swift", "swift", false), true);
        assert!(
            swift_findings
                .iter()
                .any(|f| f.rule == "guard.empty_error_handler")
        );

        let clj_src = "(defn f [] (try 1 (catch Exception e nil)))\n";
        let (clj_findings, _) = scan_source(clj_src, &rf("src/a.clj", "clojure", false), true);
        assert!(
            clj_findings
                .iter()
                .any(|f| f.rule == "guard.empty_error_handler")
        );
    }

    #[test]
    fn rust_cfg_test_switches_context_and_checks_tests() {
        let rs_src = r#"
#[allow(dead_code)]
fn prod_helper() {}

fn prod_err(r: Result<(), ()>) {
    match r {
        Ok(_) => {}
        Err(_) => {}
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore]
    fn skipped_case() {
        assert_eq!(1, 1);
    }

    #[test]
    fn empty_case() {
        let _ = 1 + 1;
    }

    #[test]
    fn result_case() -> Result<(), String> {
        let _ = Ok::<(), String>(())?;
        Ok(())
    }
}
"#;
        let (findings, _) = scan_source(rs_src, &rf("src/lib.rs", "rust", false), true);
        let rules: Vec<(&str, &str)> = findings
            .iter()
            .map(|f| (f.rule.as_str(), f.message.as_str()))
            .collect();
        assert!(
            rules
                .iter()
                .any(|(r, _)| *r == "guard.type_or_lint_suppression")
        );
        assert!(rules.iter().any(|(r, _)| *r == "guard.empty_error_handler"));
        assert!(rules.iter().any(|(r, _)| *r == "guard.skipped_test"));
        assert!(
            rules
                .iter()
                .any(|(r, m)| *r == "guard.assertionless_test" && m.contains("empty_case"))
        );
        assert!(
            !rules
                .iter()
                .any(|(r, m)| *r == "guard.assertionless_test" && m.contains("result_case"))
        );
    }

    #[test]
    fn detects_deleted_assertions_on_changed_lines() {
        let file = rf("tests/a.test.ts", "typescript", true);
        let base = "it('adds', () => {\n  expect(1 + 1).toBe(2);\n  expect(2 + 2).toBe(4);\n});\n";
        let head = "it('adds', () => {\n  expect(1 + 1).toBe(2);\n});\n";
        let (_, head_tests) = scan_source(head, &file, true);
        let mut out = Vec::new();
        check_deleted_assertions(
            &file,
            &ChangedLines::Ranges(vec![(2, 3)]),
            base,
            head,
            &head_tests,
            &mut out,
        );
        assert!(out.iter().any(|f| f.rule == "guard.deleted_assertions"));
    }
}
