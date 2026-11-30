use std::collections::BTreeMap;

use tree_sitter::{Language, Node, Parser, Range, Tree};

/// One parsed AST unit paired with the tree-sitter grammar name that produced it.
pub struct ParsedUnit {
    pub grammar: &'static str,
    pub tree: Tree,
}

pub fn grammar_for(language: &str, rel_posix: &str) -> &'static str {
    if language == "typescript" {
        if rel_posix.ends_with(".tsx") {
            return "tsx";
        }
        if rel_posix.ends_with(".js")
            || rel_posix.ends_with(".jsx")
            || rel_posix.ends_with(".mjs")
            || rel_posix.ends_with(".cjs")
        {
            return "javascript";
        }
        return "typescript";
    }
    match language {
        "clojure" => "clojure",
        "go" => "go",
        "java" => "java",
        "javascript" => "javascript",
        "tsx" => "tsx",
        "python" => "python",
        "rust" => "rust",
        "swift" => "swift",
        "vue" => "vue",
        _ => "typescript",
    }
}

pub fn language_for(grammar: &str) -> Option<Language> {
    let lang = match grammar {
        "clojure" => tree_sitter_clojure_orchard::LANGUAGE.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "javascript" => tree_sitter_javascript::LANGUAGE.into(),
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "python" => tree_sitter_python::LANGUAGE.into(),
        "rust" => tree_sitter_rust::LANGUAGE.into(),
        "swift" => tree_sitter_swift::LANGUAGE.into(),
        "vue" => tree_sitter_vue_next::LANGUAGE.into(),
        _ => return None,
    };
    Some(lang)
}

fn parse_with_ranges(data: &[u8], grammar: &str, ranges: Option<&[Range]>) -> Option<Tree> {
    let lang = language_for(grammar)?;
    let mut parser = Parser::new();
    parser.set_language(&lang).ok()?;
    if let Some(included) = ranges {
        parser.set_included_ranges(included).ok()?;
    }
    parser.parse(data, None)
}

fn child_of_type<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| child.kind() == kind)
}

fn vue_attr_value(data: &[u8], attr: Node<'_>) -> String {
    let val = if let Some(quoted) = child_of_type(attr, "quoted_attribute_value") {
        child_of_type(quoted, "attribute_value")
    } else {
        child_of_type(attr, "attribute_value")
    };
    val.map(|n| node_text(data, n).to_string())
        .unwrap_or_default()
}

fn vue_script_grammar(lang_attr: &str) -> Option<&'static str> {
    match lang_attr.trim().to_ascii_lowercase().as_str() {
        "" | "js" | "jsx" | "mjs" | "cjs" | "javascript" => Some("javascript"),
        "ts" | "mts" | "cts" | "typescript" => Some("typescript"),
        "tsx" => Some("tsx"),
        _ => None,
    }
}

fn extract_vue_script_ranges(data: &[u8], vue_tree: &Tree) -> Vec<(&'static str, Range)> {
    let mut out = Vec::new();
    let root = vue_tree.root_node();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() != "script_element" {
            continue;
        }
        let Some(start_tag) = child_of_type(child, "start_tag") else {
            continue;
        };
        let mut attrs = BTreeMap::new();
        let mut tag_cursor = start_tag.walk();
        for attr in start_tag.children(&mut tag_cursor) {
            if attr.kind() != "attribute" {
                continue;
            }
            if let Some(name) = child_of_type(attr, "attribute_name") {
                attrs.insert(
                    node_text(data, name).to_lowercase(),
                    vue_attr_value(data, attr),
                );
            }
        }
        if attrs.contains_key("src") {
            continue;
        }
        let Some(grammar) = vue_script_grammar(attrs.get("lang").map(String::as_str).unwrap_or(""))
        else {
            continue;
        };
        let Some(raw) = child_of_type(child, "raw_text") else {
            continue;
        };
        if node_text(data, raw).trim().is_empty() {
            continue;
        }
        out.push((grammar, raw.range()));
    }
    out
}

/// Parse source into one or more grammar units (splitting Vue SFC `<script>` blocks while preserving 1-based line numbers).
pub fn parse_units(source: &str, language: &str, rel_posix: &str) -> Vec<ParsedUnit> {
    let data = source.as_bytes();
    if language == "vue" {
        let Some(vue_tree) = parse_with_ranges(data, "vue", None) else {
            return Vec::new();
        };
        let mut units = Vec::new();
        for (grammar, range) in extract_vue_script_ranges(data, &vue_tree) {
            if let Some(tree) = parse_with_ranges(data, grammar, Some(&[range])) {
                units.push(ParsedUnit { grammar, tree });
            }
        }
        return units;
    }

    let grammar = grammar_for(language, rel_posix);
    match parse_with_ranges(data, grammar, None) {
        Some(tree) => vec![ParsedUnit { grammar, tree }],
        None => Vec::new(),
    }
}

pub fn node_text<'a>(data: &'a [u8], node: Node<'_>) -> &'a str {
    node.utf8_text(data).unwrap_or("")
}

pub fn start_line(node: Node<'_>) -> usize {
    node.start_position().row + 1
}

pub fn end_line(node: Node<'_>) -> usize {
    let end = node.end_position();
    if end.column == 0 {
        start_line(node).max(end.row)
    } else {
        end.row + 1
    }
}

pub fn preceding_rust_attrs<'a>(data: &'a [u8], node: Node<'a>) -> Vec<(usize, &'a str)> {
    let mut attrs = Vec::new();
    let mut cur = node.prev_sibling();
    while let Some(sib) = cur {
        let k = sib.kind();
        if k.contains("comment") {
            cur = sib.prev_sibling();
            continue;
        }
        if k == "attribute_item" {
            attrs.push((start_line(sib), node_text(data, sib)));
            cur = sib.prev_sibling();
            continue;
        }
        break;
    }
    attrs.reverse();
    attrs
}

pub fn is_rust_cfg_test(data: &[u8], mod_node: Node<'_>) -> bool {
    preceding_rust_attrs(data, mod_node)
        .into_iter()
        .any(|(_, txt)| txt.contains("cfg") && txt.contains("test"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vue_script_blocks_preserve_original_line_numbers() {
        let src = "<template>\n  <div>{{ msg }}</div>\n</template>\n<script setup lang=\"ts\">\nexport function greet(name: string) {\n  return name;\n}\n</script>\n";
        let units = parse_units(src, "vue", "src/Card.vue");
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].grammar, "typescript");
        let root = units[0].tree.root_node();
        let mut cursor = root.walk();
        let export_node = root
            .children(&mut cursor)
            .find(|n| n.kind() == "export_statement")
            .expect("export statement inside vue script");
        assert_eq!(start_line(export_node), 5);
    }
}
