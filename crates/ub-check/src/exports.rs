use std::collections::HashSet;

use crate::model::{ExportedSymbol, SymbolKind};
use crate::parser::{ParsedUnit, is_rust_cfg_test, node_text, parse_units, start_line};

fn normalize_ws(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn named_children_vec<'a>(node: tree_sitter::Node<'a>) -> Vec<tree_sitter::Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

fn js_formal_param_count(fn_node: tree_sitter::Node<'_>) -> Option<usize> {
    let params = fn_node.child_by_field_name("parameters")?;
    let count = named_children_vec(params)
        .into_iter()
        .filter(|c| !c.kind().contains("comment"))
        .count();
    Some(count)
}

fn js_fn_signature(fn_node: tree_sitter::Node<'_>, data: &[u8]) -> String {
    let params = fn_node
        .child_by_field_name("parameters")
        .map(|n| normalize_ws(node_text(data, n)))
        .unwrap_or_else(|| "()".to_string());
    let ret = fn_node
        .child_by_field_name("return_type")
        .map(|n| normalize_ws(node_text(data, n)))
        .unwrap_or_default();
    if ret.is_empty() {
        params
    } else {
        format!("{params}{ret}")
    }
}

fn extract_js_var_decl_exports(
    decl_node: tree_sitter::Node<'_>,
    data: &[u8],
    out: &mut Vec<ExportedSymbol>,
) {
    let is_const = node_text(data, decl_node).trim_start().starts_with("const");
    for child in named_children_vec(decl_node) {
        if child.kind() != "variable_declarator" {
            continue;
        }
        let Some(name_node) = child.child_by_field_name("name") else {
            continue;
        };
        let name = node_text(data, name_node).trim().to_string();
        if let Some(val) = child.child_by_field_name("value")
            && matches!(val.kind(), "arrow_function" | "function_expression")
        {
            out.push(ExportedSymbol {
                name,
                kind: SymbolKind::Function,
                line: start_line(child),
                arity: js_formal_param_count(val),
                signature: js_fn_signature(val, data),
            });
            continue;
        }
        let type_sig = child
            .child_by_field_name("type")
            .map(|t| normalize_ws(node_text(data, t)))
            .unwrap_or_default();
        out.push(ExportedSymbol {
            name,
            kind: if is_const {
                SymbolKind::Const
            } else {
                SymbolKind::Variable
            },
            line: start_line(child),
            arity: None,
            signature: type_sig,
        });
    }
}

fn extract_js_decl_export(
    decl_node: tree_sitter::Node<'_>,
    data: &[u8],
    out: &mut Vec<ExportedSymbol>,
) {
    match decl_node.kind() {
        "function_declaration" | "generator_function_declaration" => {
            let name = decl_node
                .child_by_field_name("name")
                .map(|n| node_text(data, n).trim().to_string())
                .unwrap_or_else(|| "default".to_string());
            out.push(ExportedSymbol {
                name,
                kind: SymbolKind::Function,
                line: start_line(decl_node),
                arity: js_formal_param_count(decl_node),
                signature: js_fn_signature(decl_node, data),
            });
        }
        "lexical_declaration" | "variable_declaration" => {
            extract_js_var_decl_exports(decl_node, data, out);
        }
        "class_declaration" => {
            let name = decl_node
                .child_by_field_name("name")
                .map(|n| node_text(data, n).trim().to_string())
                .unwrap_or_else(|| "default".to_string());
            out.push(ExportedSymbol {
                name,
                kind: SymbolKind::Class,
                line: start_line(decl_node),
                arity: None,
                signature: "class".to_string(),
            });
        }
        "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
            let kind = match decl_node.kind() {
                "interface_declaration" => SymbolKind::Interface,
                "type_alias_declaration" => SymbolKind::TypeAlias,
                _ => SymbolKind::Enum,
            };
            if let Some(n) = decl_node.child_by_field_name("name") {
                out.push(ExportedSymbol {
                    name: node_text(data, n).trim().to_string(),
                    kind,
                    line: start_line(decl_node),
                    arity: None,
                    signature: normalize_ws(node_text(data, decl_node)),
                });
            }
        }
        _ => {}
    }
}

fn extract_js_exports(root: tree_sitter::Node<'_>, data: &[u8], out: &mut Vec<ExportedSymbol>) {
    for node in named_children_vec(root) {
        if node.kind() != "export_statement" || node.child_by_field_name("source").is_some() {
            continue;
        }
        if let Some(decl_node) = node.child_by_field_name("declaration") {
            extract_js_decl_export(decl_node, data, out);
            continue;
        }
        let is_default = {
            let mut cursor = node.walk();
            node.children(&mut cursor).any(|c| c.kind() == "default")
        };
        if is_default {
            out.push(ExportedSymbol {
                name: "default".to_string(),
                kind: SymbolKind::Variable,
                line: start_line(node),
                arity: None,
                signature: "default".to_string(),
            });
            continue;
        }
        for child in named_children_vec(node) {
            if child.kind() != "export_clause" {
                continue;
            }
            for spec in named_children_vec(child) {
                if spec.kind() != "export_specifier" {
                    continue;
                }
                let sym_name = spec
                    .child_by_field_name("alias")
                    .or_else(|| spec.child_by_field_name("name"))
                    .map(|n| node_text(data, n).trim().to_string());
                if let Some(name) = sym_name {
                    out.push(ExportedSymbol {
                        name,
                        kind: SymbolKind::Variable,
                        line: start_line(spec),
                        arity: None,
                        signature: String::new(),
                    });
                }
            }
        }
    }
}

fn has_bare_pub(node: tree_sitter::Node<'_>, data: &[u8]) -> bool {
    named_children_vec(node).into_iter().any(|c| {
        c.kind() == "visibility_modifier" && node_text(data, c).trim() == "pub"
    })
}

fn rust_fn_arity_and_sig(fn_node: tree_sitter::Node<'_>, data: &[u8]) -> (Option<usize>, String) {
    let Some(params) = fn_node.child_by_field_name("parameters") else {
        return (None, String::new());
    };
    let arity = named_children_vec(params)
        .into_iter()
        .filter(|p| p.kind() == "parameter")
        .count();
    let param_txt = normalize_ws(node_text(data, params));
    let ret = fn_node
        .child_by_field_name("return_type")
        .map(|r| normalize_ws(node_text(data, r)))
        .unwrap_or_default();
    let sig = if ret.is_empty() {
        param_txt
    } else {
        format!("{param_txt} -> {ret}")
    };
    (Some(arity), sig)
}

fn extract_rust_items(container: tree_sitter::Node<'_>, data: &[u8], out: &mut Vec<ExportedSymbol>) {
    for node in named_children_vec(container) {
        if !has_bare_pub(node, data) {
            continue;
        }
        let kind = match node.kind() {
            "function_item" => Some(SymbolKind::Function),
            "struct_item" => Some(SymbolKind::Struct),
            "enum_item" => Some(SymbolKind::Enum),
            "trait_item" => Some(SymbolKind::Trait),
            "type_item" => Some(SymbolKind::TypeAlias),
            "const_item" => Some(SymbolKind::Const),
            "static_item" => Some(SymbolKind::Variable),
            "mod_item" => {
                if is_rust_cfg_test(data, node) {
                    continue;
                }
                Some(SymbolKind::Module)
            }
            _ => None,
        };
        let Some(sym_kind) = kind else {
            continue;
        };
        let Some(name_node) = node.child_by_field_name("name") else {
            continue;
        };
        let name = node_text(data, name_node).trim().to_string();
        if sym_kind == SymbolKind::Function {
            let (arity, sig) = rust_fn_arity_and_sig(node, data);
            out.push(ExportedSymbol {
                name,
                kind: sym_kind,
                line: start_line(node),
                arity,
                signature: sig,
            });
        } else {
            let sig = if sym_kind == SymbolKind::TypeAlias {
                normalize_ws(node_text(data, node))
            } else {
                sym_kind.label().to_string()
            };
            out.push(ExportedSymbol {
                name,
                kind: sym_kind,
                line: start_line(node),
                arity: None,
                signature: sig,
            });
        }
    }
}

fn go_param_count(params_node: tree_sitter::Node<'_>) -> usize {
    let mut count = 0usize;
    for child in named_children_vec(params_node) {
        if child.kind() == "parameter_declaration" {
            let names = named_children_vec(child)
                .into_iter()
                .filter(|c| c.kind() == "identifier")
                .count();
            count += names.max(1);
        } else if child.kind() == "variadic_parameter_declaration" {
            count += 1;
        }
    }
    count
}

fn is_go_exported(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
}

fn extract_go_exports(root: tree_sitter::Node<'_>, data: &[u8], out: &mut Vec<ExportedSymbol>) {
    for node in named_children_vec(root) {
        match node.kind() {
            "function_declaration" => {
                let Some(name_node) = node.child_by_field_name("name") else {
                    continue;
                };
                let name = node_text(data, name_node).trim().to_string();
                if !is_go_exported(&name) {
                    continue;
                }
                let params = node.child_by_field_name("parameters");
                let arity = params.map(go_param_count);
                let p_txt = params
                    .map(|p| normalize_ws(node_text(data, p)))
                    .unwrap_or_default();
                let res = node
                    .child_by_field_name("result")
                    .map(|r| normalize_ws(node_text(data, r)))
                    .unwrap_or_default();
                out.push(ExportedSymbol {
                    name,
                    kind: SymbolKind::Function,
                    line: start_line(node),
                    arity,
                    signature: if res.is_empty() {
                        p_txt
                    } else {
                        format!("{p_txt} {res}")
                    },
                });
            }
            "method_declaration" => {
                let Some(name_node) = node.child_by_field_name("name") else {
                    continue;
                };
                let method = node_text(data, name_node).trim();
                if !is_go_exported(method) {
                    continue;
                }
                let recv = node
                    .child_by_field_name("receiver")
                    .and_then(|r| {
                        let mut stack = vec![r];
                        while let Some(cur) = stack.pop() {
                            if cur.kind() == "type_identifier" {
                                return Some(node_text(data, cur).trim().to_string());
                            }
                            for c in named_children_vec(cur) {
                                stack.push(c);
                            }
                        }
                        None
                    })
                    .unwrap_or_default();
                let full_name = if recv.is_empty() {
                    method.to_string()
                } else {
                    format!("{recv}.{method}")
                };
                let params = node.child_by_field_name("parameters");
                let arity = params.map(go_param_count);
                out.push(ExportedSymbol {
                    name: full_name,
                    kind: SymbolKind::Method,
                    line: start_line(node),
                    arity,
                    signature: params
                        .map(|p| normalize_ws(node_text(data, p)))
                        .unwrap_or_default(),
                });
            }
            "type_declaration" => {
                for spec in named_children_vec(node) {
                    if spec.kind() != "type_spec" {
                        continue;
                    }
                    let Some(name_node) = spec.child_by_field_name("name") else {
                        continue;
                    };
                    let name = node_text(data, name_node).trim().to_string();
                    if !is_go_exported(&name) {
                        continue;
                    }
                    let kind = match spec.child_by_field_name("type").map(|t| t.kind()) {
                        Some("struct_type") => SymbolKind::Struct,
                        Some("interface_type") => SymbolKind::Interface,
                        _ => SymbolKind::TypeAlias,
                    };
                    out.push(ExportedSymbol {
                        name,
                        kind,
                        line: start_line(spec),
                        arity: None,
                        signature: kind.label().to_string(),
                    });
                }
            }
            _ => {}
        }
    }
}

fn python_all_filter(root: tree_sitter::Node<'_>, data: &[u8]) -> Option<HashSet<String>> {
    for stmt in named_children_vec(root) {
        if stmt.kind() != "expression_statement" {
            continue;
        }
        for child in named_children_vec(stmt) {
            if child.kind() != "assignment" {
                continue;
            }
            let Some(left) = child.child_by_field_name("left") else {
                continue;
            };
            if node_text(data, left).trim() != "__all__" {
                continue;
            }
            let Some(right) = child.child_by_field_name("right") else {
                continue;
            };
            if matches!(right.kind(), "list" | "tuple") {
                let mut allowed = HashSet::new();
                for item in named_children_vec(right) {
                    if item.kind() == "string" {
                        let s = node_text(data, item)
                            .trim()
                            .trim_matches(['"', '\''])
                            .to_string();
                        if !s.is_empty() {
                            allowed.insert(s);
                        }
                    }
                }
                return Some(allowed);
            }
        }
    }
    None
}

fn extract_python_exports(root: tree_sitter::Node<'_>, data: &[u8], out: &mut Vec<ExportedSymbol>) {
    let all_filter = python_all_filter(root, data);
    for raw in named_children_vec(root) {
        let node = if raw.kind() == "decorated_definition" {
            raw.child_by_field_name("definition").unwrap_or(raw)
        } else {
            raw
        };
        match node.kind() {
            "function_definition" => {
                let Some(name_node) = node.child_by_field_name("name") else {
                    continue;
                };
                let name = node_text(data, name_node).trim().to_string();
                let allowed = all_filter
                    .as_ref()
                    .map_or_else(|| !name.starts_with('_'), |set| set.contains(&name));
                if !allowed {
                    continue;
                }
                let params = node.child_by_field_name("parameters");
                let arity = params.map(|p| {
                    named_children_vec(p)
                        .into_iter()
                        .filter(|c| {
                            let txt = node_text(data, *c).trim();
                            txt != "self" && txt != "cls" && !c.kind().contains("comment")
                        })
                        .count()
                });
                let sig = params
                    .map(|p| normalize_ws(node_text(data, p)))
                    .unwrap_or_default();
                out.push(ExportedSymbol {
                    name,
                    kind: SymbolKind::Function,
                    line: start_line(node),
                    arity,
                    signature: sig,
                });
            }
            "class_definition" => {
                let Some(name_node) = node.child_by_field_name("name") else {
                    continue;
                };
                let name = node_text(data, name_node).trim().to_string();
                let allowed = all_filter
                    .as_ref()
                    .map_or_else(|| !name.starts_with('_'), |set| set.contains(&name));
                if !allowed {
                    continue;
                }
                out.push(ExportedSymbol {
                    name,
                    kind: SymbolKind::Class,
                    line: start_line(node),
                    arity: None,
                    signature: "class".to_string(),
                });
            }
            _ => {}
        }
    }
}

fn extract_java_exports(
    root: tree_sitter::Node<'_>,
    data: &[u8],
    out: &mut Vec<ExportedSymbol>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(
            node.kind(),
            "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration"
                | "method_declaration"
        ) {
            let is_public = named_children_vec(node)
                .into_iter()
                .find(|c| c.kind() == "modifiers")
                .is_some_and(|m| node_text(data, m).contains("public"));
            if is_public && let Some(n) = node.child_by_field_name("name") {
                let kind = match node.kind() {
                    "interface_declaration" => SymbolKind::Interface,
                    "enum_declaration" => SymbolKind::Enum,
                    "method_declaration" => SymbolKind::Method,
                    _ => SymbolKind::Class,
                };
                let arity = (kind == SymbolKind::Method).then(|| {
                    node.child_by_field_name("parameters")
                        .map(|p| {
                            named_children_vec(p)
                                .into_iter()
                                .filter(|c| c.kind() == "formal_parameter")
                                .count()
                        })
                        .unwrap_or(0)
                });
                out.push(ExportedSymbol {
                    name: node_text(data, n).trim().to_string(),
                    kind,
                    line: start_line(node),
                    arity,
                    signature: kind.label().to_string(),
                });
            }
        }
        for child in named_children_vec(node) {
            stack.push(child);
        }
    }
}

fn extract_swift_exports(
    root: tree_sitter::Node<'_>,
    data: &[u8],
    out: &mut Vec<ExportedSymbol>,
) {
    for node in named_children_vec(root) {
        let text_head = node_text(data, node);
        if !text_head.starts_with("public ") && !text_head.starts_with("open ") {
            continue;
        }
        let kind = match node.kind() {
            "function_declaration" => Some(SymbolKind::Function),
            "struct_declaration" => Some(SymbolKind::Struct),
            "class_declaration" => Some(SymbolKind::Class),
            "enum_declaration" => Some(SymbolKind::Enum),
            "protocol_declaration" => Some(SymbolKind::Protocol),
            _ => None,
        };
        if let (Some(sym_kind), Some(n)) = (kind, node.child_by_field_name("name")) {
            out.push(ExportedSymbol {
                name: node_text(data, n).trim().to_string(),
                kind: sym_kind,
                line: start_line(node),
                arity: None,
                signature: sym_kind.label().to_string(),
            });
        }
    }
}

fn extract_clojure_exports(
    root: tree_sitter::Node<'_>,
    data: &[u8],
    out: &mut Vec<ExportedSymbol>,
) {
    for node in named_children_vec(root) {
        if node.kind() != "list_lit" {
            continue;
        }
        let kids = named_children_vec(node);
        if kids.len() < 2 {
            continue;
        }
        let head = node_text(data, kids[0]).trim();
        let kind = match head {
            "defn" | "defmulti" => Some(SymbolKind::Function),
            "defprotocol" => Some(SymbolKind::Protocol),
            "defrecord" => Some(SymbolKind::Struct),
            _ => None,
        };
        if let Some(sym_kind) = kind {
            let name = node_text(data, kids[1]).trim().to_string();
            if !name.is_empty() {
                out.push(ExportedSymbol {
                    name,
                    kind: sym_kind,
                    line: start_line(node),
                    arity: None,
                    signature: head.to_string(),
                });
            }
        }
    }
}

fn extract_java_swift_clj_exports(
    unit: &ParsedUnit,
    data: &[u8],
    out: &mut Vec<ExportedSymbol>,
) {
    let root = unit.tree.root_node();
    match unit.grammar {
        "java" => extract_java_exports(root, data, out),
        "swift" => extract_swift_exports(root, data, out),
        "clojure" => extract_clojure_exports(root, data, out),
        _ => {}
    }
}

/// Extract exported top-level symbols from already-parsed syntax units.
pub fn extract_exports_from_units(units: &[ParsedUnit], source: &str) -> Vec<ExportedSymbol> {
    let data = source.as_bytes();
    let mut out = Vec::new();
    for unit in units {
        let root = unit.tree.root_node();
        match unit.grammar {
            "javascript" | "typescript" | "tsx" => extract_js_exports(root, data, &mut out),
            "rust" => extract_rust_items(root, data, &mut out),
            "go" => extract_go_exports(root, data, &mut out),
            "python" => extract_python_exports(root, data, &mut out),
            _ => extract_java_swift_clj_exports(unit, data, &mut out),
        }
    }
    out
}

/// Extract exported top-level symbols from source text.
pub fn extract_exports(source: &str, language: &str, rel_posix: &str) -> Vec<ExportedSymbol> {
    let units = parse_units(source, language, rel_posix);
    extract_exports_from_units(&units, source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_ts_and_rust_exports_with_arity() {
        let ts_src = "export function add(a: number, b: number): number { return a + b; }\nexport const scale = (x: number) => x * 2;\nexport type UserId = string;\n";
        let ts_syms = extract_exports(ts_src, "typescript", "src/math.ts");
        assert_eq!(ts_syms.len(), 3);
        assert_eq!(ts_syms[0].name, "add");
        assert_eq!(ts_syms[0].arity, Some(2));
        assert_eq!(ts_syms[1].name, "scale");
        assert_eq!(ts_syms[1].kind, SymbolKind::Function);
        assert_eq!(ts_syms[1].arity, Some(1));
        assert_eq!(ts_syms[2].kind, SymbolKind::TypeAlias);

        let rs_src = "pub fn compute(a: i32, b: i32) -> i32 { a + b }\npub(crate) fn internal() {}\npub struct Bag { n: usize }\n";
        let rs_syms = extract_exports(rs_src, "rust", "src/lib.rs");
        assert_eq!(rs_syms.len(), 2);
        assert_eq!(rs_syms[0].name, "compute");
        assert_eq!(rs_syms[0].arity, Some(2));
        assert_eq!(rs_syms[1].name, "Bag");
        assert_eq!(rs_syms[1].kind, SymbolKind::Struct);
    }
}
