use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

use crate::discover::{RepoFile, resolve_path};
use crate::model::RawImport;
use crate::parser::{ParsedUnit, is_rust_cfg_test, node_text, parse_units, start_line};

const JS_EXTENSIONS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".vue",
];

/// Outcome of resolving a `RawImport` against repository files and configs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedImport {
    Internal(String),
    External,
    UnresolvedLocal(String),
}

#[derive(Debug, Clone, Default)]
struct TsConfigPaths {
    base_url: Option<String>,
    paths: Vec<(String, Vec<String>)>,
}

/// Resolves raw import specifiers across the workspace using `tsconfig.json`, `Cargo.toml`, and `go.mod`.
#[derive(Debug, Clone)]
pub struct ProjectResolver {
    canonical: HashMap<String, String>,
    all_files: Vec<String>,
    tsconfig: TsConfigPaths,
    rust_crates: HashMap<String, String>,
    rust_pkg_deps: HashMap<String, HashMap<String, String>>,
    go_module: Option<String>,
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

fn join_rel_posix(base_dir: &str, rel_spec: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in base_dir
        .split(['/', '\\'])
        .chain(rel_spec.split(['/', '\\']))
    {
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

fn strip_js_ext(path: &str) -> &str {
    for ext in JS_EXTENSIONS {
        if let Some(stem) = path.strip_suffix(ext) {
            return stem;
        }
    }
    path
}

fn strip_json_comments(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if in_string {
            out.push(ch);
            if ch == '\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                i += 2;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Strip JSONC comments and trailing commas without altering string literal contents.
pub fn parse_jsonc(raw: &str) -> Option<Value> {
    let no_comments = strip_json_comments(raw);
    let chars: Vec<char> = no_comments.chars().collect();
    let mut cleaned = String::with_capacity(no_comments.len());
    let mut i = 0;
    let mut in_string = false;
    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            cleaned.push(ch);
            if ch == '\\' && i + 1 < chars.len() {
                i += 1;
                cleaned.push(chars[i]);
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            cleaned.push(ch);
            i += 1;
            continue;
        }
        if ch == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && matches!(chars[j], '}' | ']') {
                i += 1;
                continue;
            }
        }
        cleaned.push(ch);
        i += 1;
    }
    serde_json::from_str(&cleaned).ok()
}

fn load_tsconfig(root: &Path) -> TsConfigPaths {
    for name in ["tsconfig.json", "jsconfig.json"] {
        let path = root.join(name);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(val) = parse_jsonc(&raw) else {
            continue;
        };
        let Some(opts) = val.get("compilerOptions") else {
            continue;
        };
        let base_url = opts
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(|s| s.trim_matches('/').to_string());
        let mut paths = Vec::new();
        if let Some(obj) = opts.get("paths").and_then(Value::as_object) {
            for (pat, arr) in obj {
                let targets: Vec<String> = arr
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                if !targets.is_empty() {
                    paths.push((pat.clone(), targets));
                }
            }
        }
        return TsConfigPaths { base_url, paths };
    }
    TsConfigPaths::default()
}

fn parse_cargo_toml_info(
    raw: &str,
    crate_rel_dir: &str,
) -> (Option<String>, Vec<(String, String)>, Vec<String>) {
    let mut section = String::new();
    let mut pkg_name = None;
    let mut lib_name = None;
    let mut path_deps = Vec::new();
    let mut members = Vec::new();
    let mut in_members_list = false;

    for raw_line in raw.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if in_members_list {
            for seg in line.split('"').skip(1).step_by(2) {
                members.push(seg.to_string());
            }
            if line.contains(']') {
                in_members_list = false;
            }
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        if section == "package"
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == "name"
        {
            pkg_name = Some(v.trim().trim_matches('"').to_string());
        } else if section == "lib"
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == "name"
        {
            lib_name = Some(v.trim().trim_matches('"').to_string());
        } else if section == "workspace"
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == "members"
        {
            for seg in v.split('"').skip(1).step_by(2) {
                members.push(seg.to_string());
            }
            if !v.contains(']') {
                in_members_list = true;
            }
        } else if (section == "dependencies" || section == "dev-dependencies")
            && let Some((dep_key, val)) = line.split_once('=')
            && let Some(idx) = val.find("path")
        {
            let rest = &val[idx + 4..];
            if let Some(after_eq) = rest.trim_start().strip_prefix('=')
                && let Some(quoted) = after_eq.trim_start().strip_prefix('"')
                && let Some((rel_path, _)) = quoted.split_once('"')
                && let Some(target_dir) = join_rel_posix(crate_rel_dir, rel_path)
            {
                path_deps.push((dep_key.trim().replace('-', "_"), target_dir));
            }
        }
    }

    let ident = lib_name.or(pkg_name).map(|n| n.replace('-', "_"));
    (ident, path_deps, members)
}

fn expand_cargo_member(root: &Path, pattern: &str) -> Vec<String> {
    let trimmed = pattern.trim_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/*") {
        let dir = root.join(prefix);
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.join("Cargo.toml").is_file()
                    && let Some(name) = entry.file_name().to_str()
                {
                    out.push(if prefix.is_empty() {
                        name.to_string()
                    } else {
                        format!("{prefix}/{name}")
                    });
                }
            }
        }
        return out;
    }
    vec![trimmed.to_string()]
}

fn load_rust_workspace(
    root: &Path,
) -> (HashMap<String, String>, HashMap<String, HashMap<String, String>>) {
    let mut crates = HashMap::new();
    let mut deps = HashMap::new();
    let root_manifest = root.join("Cargo.toml");
    let Ok(root_raw) = std::fs::read_to_string(&root_manifest) else {
        return (crates, deps);
    };
    let (root_ident, root_deps, members) = parse_cargo_toml_info(&root_raw, "");
    if let Some(ident) = root_ident {
        crates.insert(ident, String::new());
        deps.insert(String::new(), root_deps.into_iter().collect());
    }
    for member in members {
        for dir_rel in expand_cargo_member(root, &member) {
            let manifest = root.join(&dir_rel).join("Cargo.toml");
            let Ok(raw) = std::fs::read_to_string(&manifest) else {
                continue;
            };
            let (ident, path_deps, _) = parse_cargo_toml_info(&raw, &dir_rel);
            if let Some(name) = ident {
                crates.insert(name, dir_rel.clone());
            }
            deps.insert(dir_rel, path_deps.into_iter().collect());
        }
    }
    (crates, deps)
}

fn load_go_module(root: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(root.join("go.mod")).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("module ") {
            let name = rest.split_whitespace().next().unwrap_or("").trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

impl ProjectResolver {
    pub fn load(root: &Path, files: &[RepoFile]) -> Self {
        let root_resolved = resolve_path(root);
        let mut canonical = HashMap::with_capacity(files.len());
        let mut all_files = Vec::with_capacity(files.len());
        for f in files {
            canonical.insert(lookup_key(&f.rel_posix), f.rel_posix.clone());
            all_files.push(f.rel_posix.clone());
        }
        let tsconfig = load_tsconfig(&root_resolved);
        let (rust_crates, rust_pkg_deps) = load_rust_workspace(&root_resolved);
        let go_module = load_go_module(&root_resolved);
        Self {
            canonical,
            all_files,
            tsconfig,
            rust_crates,
            rust_pkg_deps,
            go_module,
        }
    }

    pub fn with_extra_files(&self, extra: &[RepoFile]) -> Self {
        let mut cloned = self.clone();
        for f in extra {
            let key = lookup_key(&f.rel_posix);
            if let std::collections::hash_map::Entry::Vacant(slot) = cloned.canonical.entry(key) {
                slot.insert(f.rel_posix.clone());
                cloned.all_files.push(f.rel_posix.clone());
            }
        }
        cloned
    }

    fn lookup_exact(&self, rel: &str) -> Option<String> {
        self.canonical.get(&lookup_key(rel)).cloned()
    }

    fn resolve_js_candidate(&self, candidate: &str) -> Option<String> {
        if !candidate.is_empty()
            && let Some(hit) = self.lookup_exact(candidate)
        {
            return Some(hit);
        }
        let stem = strip_js_ext(candidate);
        if !stem.is_empty() {
            for ext in JS_EXTENSIONS {
                if let Some(hit) = self.lookup_exact(&format!("{stem}{ext}")) {
                    return Some(hit);
                }
            }
            for ext in JS_EXTENSIONS {
                if let Some(hit) = self.lookup_exact(&format!("{stem}/index{ext}")) {
                    return Some(hit);
                }
            }
        }
        None
    }

    fn resolve_js(&self, source_rel: &str, raw_spec: &str) -> ResolvedImport {
        let clean = raw_spec
            .split('?')
            .next()
            .unwrap_or(raw_spec)
            .split('#')
            .next()
            .unwrap_or(raw_spec)
            .trim();
        if clean.is_empty() {
            return ResolvedImport::External;
        }
        if clean.starts_with("./") || clean.starts_with("../") || clean == "." || clean == ".." {
            let parent = source_rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            if let Some(cand) = join_rel_posix(parent, clean)
                && let Some(hit) = self.resolve_js_candidate(&cand)
            {
                return ResolvedImport::Internal(hit);
            }
            return ResolvedImport::UnresolvedLocal(clean.to_string());
        }

        let base_prefix = self.tsconfig.base_url.as_deref().unwrap_or("");
        for (pattern, targets) in &self.tsconfig.paths {
            let matched = if let Some((pre, post)) = pattern.split_once('*') {
                if clean.starts_with(pre)
                    && clean.ends_with(post)
                    && clean.len() >= pre.len() + post.len()
                {
                    Some(&clean[pre.len()..clean.len() - post.len()])
                } else {
                    None
                }
            } else if pattern == clean {
                Some("")
            } else {
                None
            };
            if let Some(star_val) = matched {
                for target in targets {
                    let expanded = target.replace('*', star_val);
                    let trimmed = expanded.trim_start_matches("./");
                    if let Some(joined) = join_rel_posix(base_prefix, trimmed)
                        && let Some(hit) = self.resolve_js_candidate(&joined)
                    {
                        return ResolvedImport::Internal(hit);
                    }
                }
                return ResolvedImport::UnresolvedLocal(clean.to_string());
            }
        }

        if let Some(base) = self.tsconfig.base_url.as_deref()
            && let Some(joined) = join_rel_posix(base, clean)
            && let Some(hit) = self.resolve_js_candidate(&joined)
        {
            return ResolvedImport::Internal(hit);
        }

        ResolvedImport::External
    }

    fn rust_crate_dir_of(&self, source_rel: &str) -> Option<&str> {
        let mut best: Option<&str> = None;
        for dir in self.rust_pkg_deps.keys() {
            let matches = dir.is_empty() || source_rel.starts_with(&format!("{dir}/"));
            if matches && best.is_none_or(|b| dir.len() > b.len()) {
                best = Some(dir.as_str());
            }
        }
        best
    }

    fn resolve_rust_in_dir(&self, base_dir: &str, segs: &[&str]) -> Option<String> {
        if let Some(first) = segs.first() {
            let prefix = if base_dir.is_empty() {
                (*first).to_string()
            } else {
                format!("{base_dir}/{first}")
            };
            if segs.len() >= 2 {
                let two = format!("{prefix}/{}", segs[1]);
                if let Some(hit) = self.lookup_exact(&format!("{two}.rs")) {
                    return Some(hit);
                }
                if let Some(hit) = self.lookup_exact(&format!("{two}/mod.rs")) {
                    return Some(hit);
                }
            }
            if let Some(hit) = self.lookup_exact(&format!("{prefix}.rs")) {
                return Some(hit);
            }
            if let Some(hit) = self.lookup_exact(&format!("{prefix}/mod.rs")) {
                return Some(hit);
            }
        }
        if !base_dir.is_empty() {
            let fallback_lib = format!("{base_dir}/lib.rs");
            if let Some(hit) = self.lookup_exact(&fallback_lib) {
                return Some(hit);
            }
            let fallback_main = format!("{base_dir}/main.rs");
            if let Some(hit) = self.lookup_exact(&fallback_main) {
                return Some(hit);
            }
        }
        None
    }

    fn resolve_rust_mod_decl(&self, source_rel: &str, mod_name: &str) -> ResolvedImport {
        let parent = source_rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let file_name = source_rel.rsplit_once('/').map(|(_, f)| f).unwrap_or(source_rel);
        let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
        let sub_base = if matches!(file_name, "lib.rs" | "main.rs" | "mod.rs") {
            parent.to_string()
        } else if parent.is_empty() {
            stem.to_string()
        } else {
            format!("{parent}/{stem}")
        };
        let candidates = [
            join_rel_posix(&sub_base, &format!("{mod_name}.rs")),
            join_rel_posix(&sub_base, &format!("{mod_name}/mod.rs")),
            join_rel_posix(parent, &format!("{mod_name}.rs")),
            join_rel_posix(parent, &format!("{mod_name}/mod.rs")),
        ];
        for cand in candidates.into_iter().flatten() {
            if let Some(hit) = self.lookup_exact(&cand) {
                return ResolvedImport::Internal(hit);
            }
        }
        ResolvedImport::UnresolvedLocal(format!("mod {mod_name}"))
    }

    fn resolve_rust_super_or_self(
        &self,
        source_rel: &str,
        head: &str,
        segs: &[&str],
        specifier: &str,
    ) -> ResolvedImport {
        let mut dir = source_rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("").to_string();
        let file_name = source_rel.rsplit_once('/').map(|(_, f)| f).unwrap_or(source_rel);
        let is_mod_root = matches!(file_name, "lib.rs" | "main.rs" | "mod.rs");
        let mut idx = 0;
        if head == "super" {
            if !is_mod_root {
                idx += 1;
            }
            while idx < segs.len() && segs[idx] == "super" {
                if let Some((parent, _)) = dir.rsplit_once('/') {
                    dir = parent.to_string();
                } else {
                    dir.clear();
                }
                idx += 1;
            }
        } else {
            idx = 1;
            if !is_mod_root {
                let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
                dir = if dir.is_empty() {
                    stem.to_string()
                } else {
                    format!("{dir}/{stem}")
                };
            }
        }
        if let Some(hit) = self.resolve_rust_in_dir(&dir, &segs[idx..]) {
            return ResolvedImport::Internal(hit);
        }
        if !dir.is_empty()
            && let Some(hit) = self.lookup_exact(&format!("{dir}.rs"))
        {
            return ResolvedImport::Internal(hit);
        }
        ResolvedImport::UnresolvedLocal(specifier.to_string())
    }

    fn resolve_rust(&self, source_rel: &str, raw: &RawImport) -> ResolvedImport {
        if raw.is_mod_decl {
            return self.resolve_rust_mod_decl(source_rel, &raw.specifier);
        }
        let owner_dir = self.rust_crate_dir_of(source_rel).unwrap_or("");
        let segs: Vec<&str> = raw
            .specifier
            .split("::")
            .filter(|s| !s.is_empty())
            .collect();
        let Some(&head) = segs.first() else {
            return ResolvedImport::External;
        };

        if head == "crate" {
            let src_dir = if owner_dir.is_empty() {
                "src".to_string()
            } else {
                format!("{owner_dir}/src")
            };
            return self
                .resolve_rust_in_dir(&src_dir, &segs[1..])
                .map(ResolvedImport::Internal)
                .unwrap_or_else(|| ResolvedImport::UnresolvedLocal(raw.specifier.clone()));
        }
        if head == "super" || head == "self" {
            return self.resolve_rust_super_or_self(source_rel, head, &segs, &raw.specifier);
        }

        let target_dir = self
            .rust_pkg_deps
            .get(owner_dir)
            .and_then(|deps| deps.get(head))
            .or_else(|| self.rust_crates.get(head));
        if let Some(dir) = target_dir {
            let src_dir = if dir.is_empty() {
                "src".to_string()
            } else {
                format!("{dir}/src")
            };
            if let Some(hit) = self.resolve_rust_in_dir(&src_dir, &segs[1..]) {
                return ResolvedImport::Internal(hit);
            }
        }

        ResolvedImport::External
    }

    fn resolve_python(&self, source_rel: &str, raw_spec: &str) -> ResolvedImport {
        let trimmed = raw_spec.trim();
        if trimmed.is_empty() {
            return ResolvedImport::External;
        }
        if trimmed.starts_with('.') {
            let dots = trimmed.bytes().take_while(|&b| b == b'.').count();
            let rest = &trimmed[dots..];
            let mut dir = source_rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("").to_string();
            for _ in 1..dots {
                if let Some((parent, _)) = dir.rsplit_once('/') {
                    dir = parent.to_string();
                } else {
                    dir.clear();
                }
            }
            let subpath = rest.replace('.', "/");
            let mut candidates = Vec::new();
            if subpath.is_empty() {
                candidates.push(join_rel_posix(&dir, "__init__.py"));
            } else {
                candidates.push(join_rel_posix(&dir, &format!("{subpath}.py")));
                candidates.push(join_rel_posix(&dir, &format!("{subpath}/__init__.py")));
            }
            for cand in candidates.into_iter().flatten() {
                if let Some(hit) = self.lookup_exact(&cand) {
                    return ResolvedImport::Internal(hit);
                }
            }
            return ResolvedImport::UnresolvedLocal(trimmed.to_string());
        }

        let mod_path = trimmed.replace('.', "/");
        for prefix in ["", "src/"] {
            for suffix in [".py", "/__init__.py"] {
                if let Some(hit) = self.lookup_exact(&format!("{prefix}{mod_path}{suffix}")) {
                    return ResolvedImport::Internal(hit);
                }
            }
        }
        ResolvedImport::External
    }

    fn resolve_go(&self, raw_spec: &str) -> ResolvedImport {
        let Some(mod_name) = self.go_module.as_deref() else {
            return ResolvedImport::External;
        };
        let Some(rest) = raw_spec.strip_prefix(mod_name) else {
            return ResolvedImport::External;
        };
        let pkg_dir = rest.trim_start_matches('/');
        for file in &self.all_files {
            if !file.ends_with(".go") || file.ends_with("_test.go") {
                continue;
            }
            let dir = file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            if lookup_key(dir) == lookup_key(pkg_dir) {
                return ResolvedImport::Internal(file.clone());
            }
        }
        ResolvedImport::UnresolvedLocal(raw_spec.to_string())
    }

    fn resolve_by_suffix(&self, suffix: &str) -> Option<String> {
        let target_key = lookup_key(suffix);
        self.all_files
            .iter()
            .find(|f| {
                let k = lookup_key(f);
                k == target_key || k.ends_with(&format!("/{target_key}"))
            })
            .cloned()
    }

    pub fn resolve_import(&self, source_rel: &str, language: &str, raw: &RawImport) -> ResolvedImport {
        match language {
            "typescript" | "vue" => self.resolve_js(source_rel, &raw.specifier),
            "rust" => self.resolve_rust(source_rel, raw),
            "python" => self.resolve_python(source_rel, &raw.specifier),
            "go" => self.resolve_go(&raw.specifier),
            "java" => {
                let trimmed = raw.specifier.trim();
                if let Some(pkg) = trimmed.strip_suffix(".*") {
                    let dir = pkg.replace('.', "/");
                    if let Some(hit) = self
                        .all_files
                        .iter()
                        .find(|f| f.ends_with(".java") && f.contains(&format!("/{dir}/")))
                    {
                        return ResolvedImport::Internal(hit.clone());
                    }
                    return ResolvedImport::External;
                }
                let suffix = format!("{}.java", trimmed.replace('.', "/"));
                self.resolve_by_suffix(&suffix)
                    .map(ResolvedImport::Internal)
                    .unwrap_or(ResolvedImport::External)
            }
            "clojure" => {
                let base = raw.specifier.replace('.', "/").replace('-', "_");
                for ext in [".clj", ".cljc", ".cljs", ".bb"] {
                    if let Some(hit) = self.resolve_by_suffix(&format!("{base}{ext}")) {
                        return ResolvedImport::Internal(hit);
                    }
                }
                ResolvedImport::External
            }
            _ => ResolvedImport::External,
        }
    }
}

fn unquote(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('`') && trimmed.ends_with('`')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn collect_rust_use_paths(node: tree_sitter::Node<'_>, data: &[u8], prefix: &str, out: &mut Vec<String>) {
    match node.kind() {
        "use_as_clause" => {
            if let Some(path) = node.child_by_field_name("path") {
                collect_rust_use_paths(path, data, prefix, out);
            }
        }
        "use_wildcard" => {
            let mut cursor = node.walk();
            if let Some(sub) = node.named_children(&mut cursor).next() {
                collect_rust_use_paths(sub, data, prefix, out);
            } else if !prefix.is_empty() {
                out.push(prefix.to_string());
            }
        }
        "scoped_use_list" => {
            let new_prefix = if let Some(p) = node.child_by_field_name("path") {
                let sub = node_text(data, p).trim();
                if prefix.is_empty() {
                    sub.to_string()
                } else {
                    format!("{prefix}::{sub}")
                }
            } else {
                prefix.to_string()
            };
            if let Some(list) = node.child_by_field_name("list") {
                let mut cursor = list.walk();
                for item in list.named_children(&mut cursor) {
                    collect_rust_use_paths(item, data, &new_prefix, out);
                }
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for item in node.named_children(&mut cursor) {
                collect_rust_use_paths(item, data, prefix, out);
            }
        }
        _ => {
            let txt = node_text(data, node).trim();
            if txt == "self" {
                if !prefix.is_empty() {
                    out.push(prefix.to_string());
                }
            } else if !txt.is_empty() {
                let full = if prefix.is_empty() {
                    txt.to_string()
                } else {
                    format!("{prefix}::{txt}")
                };
                out.push(full);
            }
        }
    }
}

fn is_js_type_only_import(node: tree_sitter::Node<'_>, data: &[u8]) -> bool {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "type" && node_text(data, child) == "type" {
            return true;
        }
    }
    false
}

fn extract_js_imports(root: tree_sitter::Node<'_>, data: &[u8], out: &mut Vec<RawImport>) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_statement" | "export_statement" => {
                if let Some(src) = node.child_by_field_name("source") {
                    let spec = unquote(node_text(data, src));
                    if !spec.is_empty() {
                        out.push(RawImport {
                            specifier: spec,
                            line: start_line(node),
                            is_type_only: is_js_type_only_import(node, data),
                            is_mod_decl: false,
                        });
                    }
                }
            }
            "call_expression" => {
                if let Some(callee) = node.child_by_field_name("function") {
                    let c = node_text(data, callee).trim();
                    if (c == "require" || callee.kind() == "import")
                        && let Some(args) = node.child_by_field_name("arguments")
                    {
                        let mut cursor = args.walk();
                        if let Some(first) = args.named_children(&mut cursor).next()
                            && first.kind() == "string"
                        {
                            let spec = unquote(node_text(data, first));
                            if !spec.is_empty() {
                                out.push(RawImport {
                                    specifier: spec,
                                    line: start_line(node),
                                    is_type_only: false,
                                    is_mod_decl: false,
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for c in children.into_iter().rev() {
            stack.push(c);
        }
    }
}

fn extract_rust_imports(root: tree_sitter::Node<'_>, data: &[u8], out: &mut Vec<RawImport>) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "mod_item" {
            if is_rust_cfg_test(data, node) {
                continue;
            }
            let has_body = node.child_by_field_name("body").is_some();
            if !has_body && let Some(name) = node.child_by_field_name("name") {
                out.push(RawImport {
                    specifier: node_text(data, name).trim().to_string(),
                    line: start_line(node),
                    is_type_only: false,
                    is_mod_decl: true,
                });
            }
        } else if node.kind() == "use_declaration"
            && let Some(arg) = node.child_by_field_name("argument")
        {
            let mut paths = Vec::new();
            collect_rust_use_paths(arg, data, "", &mut paths);
            let line = start_line(node);
            for p in paths {
                out.push(RawImport {
                    specifier: p,
                    line,
                    is_type_only: false,
                    is_mod_decl: false,
                });
            }
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for c in children.into_iter().rev() {
            stack.push(c);
        }
    }
}

fn extract_python_imports(root: tree_sitter::Node<'_>, data: &[u8], out: &mut Vec<RawImport>) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_statement" => {
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    let target = match child.kind() {
                        "dotted_name" => Some(node_text(data, child)),
                        "aliased_import" => {
                            child.child_by_field_name("name").map(|n| node_text(data, n))
                        }
                        _ => None,
                    };
                    if let Some(spec) = target {
                        out.push(RawImport {
                            specifier: spec.trim().to_string(),
                            line: start_line(node),
                            is_type_only: false,
                            is_mod_decl: false,
                        });
                    }
                }
            }
            "import_from_statement" => {
                if let Some(mod_node) = node.child_by_field_name("module_name") {
                    let mod_txt = node_text(data, mod_node).trim();
                    if mod_txt == "." || mod_txt == ".." || mod_txt.chars().all(|c| c == '.') {
                        let mut cursor = node.walk();
                        let mut emitted = false;
                        for child in node.named_children(&mut cursor) {
                            if child.id() == mod_node.id() {
                                continue;
                            }
                            let item = match child.kind() {
                                "dotted_name" => Some(node_text(data, child)),
                                "aliased_import" => {
                                    child.child_by_field_name("name").map(|n| node_text(data, n))
                                }
                                _ => None,
                            };
                            if let Some(name) = item {
                                emitted = true;
                                out.push(RawImport {
                                    specifier: format!("{mod_txt}{}", name.trim()),
                                    line: start_line(node),
                                    is_type_only: false,
                                    is_mod_decl: false,
                                });
                            }
                        }
                        if !emitted {
                            out.push(RawImport {
                                specifier: mod_txt.to_string(),
                                line: start_line(node),
                                is_type_only: false,
                                is_mod_decl: false,
                            });
                        }
                    } else {
                        out.push(RawImport {
                            specifier: mod_txt.to_string(),
                            line: start_line(node),
                            is_type_only: false,
                            is_mod_decl: false,
                        });
                    }
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for c in children.into_iter().rev() {
            stack.push(c);
        }
    }
}

fn extract_go_java_swift_clj_imports(
    unit: &ParsedUnit,
    data: &[u8],
    out: &mut Vec<RawImport>,
) {
    let mut stack = vec![unit.tree.root_node()];
    while let Some(node) = stack.pop() {
        match unit.grammar {
            "go" if node.kind() == "import_spec" => {
                if let Some(p) = node.child_by_field_name("path") {
                    let spec = unquote(node_text(data, p));
                    if !spec.is_empty() {
                        out.push(RawImport {
                            specifier: spec,
                            line: start_line(node),
                            is_type_only: false,
                            is_mod_decl: false,
                        });
                    }
                }
            }
            "java" if node.kind() == "import_declaration" => {
                let txt = node_text(data, node)
                    .trim()
                    .trim_start_matches("import")
                    .trim()
                    .trim_start_matches("static")
                    .trim()
                    .trim_end_matches(';')
                    .trim();
                if !txt.is_empty() {
                    out.push(RawImport {
                        specifier: txt.to_string(),
                        line: start_line(node),
                        is_type_only: false,
                        is_mod_decl: false,
                    });
                }
            }
            "swift" if node.kind() == "import_declaration" => {
                let mut cursor = node.walk();
                if let Some(id) = node.named_children(&mut cursor).find(|c| c.kind() == "identifier")
                {
                    out.push(RawImport {
                        specifier: node_text(data, id).trim().to_string(),
                        line: start_line(node),
                        is_type_only: false,
                        is_mod_decl: false,
                    });
                }
            }
            "clojure" if node.kind() == "list_lit" => {
                let mut cursor = node.walk();
                let kids: Vec<_> = node.named_children(&mut cursor).collect();
                if kids
                    .first()
                    .is_some_and(|k| node_text(data, *k) == ":require")
                {
                    for req in &kids[1..] {
                        if req.kind() == "vec_lit" {
                            let mut vcur = req.walk();
                            if let Some(first) = req.named_children(&mut vcur).next()
                                && first.kind() == "sym_lit"
                            {
                                out.push(RawImport {
                                    specifier: node_text(data, first).trim().to_string(),
                                    line: start_line(*req),
                                    is_type_only: false,
                                    is_mod_decl: false,
                                });
                            }
                        } else if req.kind() == "sym_lit" {
                            out.push(RawImport {
                                specifier: node_text(data, *req).trim().to_string(),
                                line: start_line(*req),
                                is_type_only: false,
                                is_mod_decl: false,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for c in children.into_iter().rev() {
            stack.push(c);
        }
    }
}

/// Extract normalized `RawImport` specifiers from already-parsed units.
pub fn extract_imports_from_units(units: &[ParsedUnit], source: &str) -> Vec<RawImport> {
    let data = source.as_bytes();
    let mut out = Vec::new();
    for unit in units {
        let root = unit.tree.root_node();
        match unit.grammar {
            "javascript" | "typescript" | "tsx" => extract_js_imports(root, data, &mut out),
            "rust" => extract_rust_imports(root, data, &mut out),
            "python" => extract_python_imports(root, data, &mut out),
            _ => extract_go_java_swift_clj_imports(unit, data, &mut out),
        }
    }
    let mut deduped = Vec::with_capacity(out.len());
    let mut seen: HashSet<(String, usize, bool, bool)> = HashSet::new();
    for imp in out {
        let key = (
            imp.specifier.clone(),
            imp.line,
            imp.is_type_only,
            imp.is_mod_decl,
        );
        if seen.insert(key) {
            deduped.push(imp);
        }
    }
    deduped
}

/// Extract normalized `RawImport` specifiers from source code (ignoring Rust `#[cfg(test)]` blocks).
pub fn extract_imports(source: &str, language: &str, rel_posix: &str) -> Vec<RawImport> {
    let units = parse_units(source, language, rel_posix);
    extract_imports_from_units(&units, source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_tsconfig_jsonc_aliases_and_type_only_imports() {
        let dir = std::env::temp_dir().join(format!(
            "ub_check_imports_ts_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/core")).unwrap();
        std::fs::write(
            dir.join("tsconfig.json"),
            "{\n  // comment with https://example.com\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": { \"@/*\": [\"src/*\"] },\n  },\n}\n",
        )
        .unwrap();
        let target_file = dir.join("src/core/user.ts");
        std::fs::write(&target_file, "export interface User { id: string; }\n").unwrap();

        let files = vec![
            RepoFile {
                abs_path: target_file,
                rel_posix: "src/core/user.ts".to_string(),
                language: "typescript",
                is_test: false,
            },
            RepoFile {
                abs_path: dir.join("src/app.ts"),
                rel_posix: "src/app.ts".to_string(),
                language: "typescript",
                is_test: false,
            },
        ];
        let resolver = ProjectResolver::load(&dir, &files);
        let src = "import type { User } from '@/core/user';\nimport { missing } from './nope';\nimport express from 'express';\n";
        let raw = extract_imports(src, "typescript", "src/app.ts");
        assert_eq!(raw.len(), 3);
        assert!(raw[0].is_type_only);
        assert_eq!(
            resolver.resolve_import("src/app.ts", "typescript", &raw[0]),
            ResolvedImport::Internal("src/core/user.ts".to_string())
        );
        assert_eq!(
            resolver.resolve_import("src/app.ts", "typescript", &raw[1]),
            ResolvedImport::UnresolvedLocal("./nope".to_string())
        );
        assert_eq!(
            resolver.resolve_import("src/app.ts", "typescript", &raw[2]),
            ResolvedImport::External
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_rust_cfg_test_imports_and_resolves_crate_paths() {
        let src = r#"
use crate::model::Finding;
use std::collections::HashMap;

#[cfg(test)]
mod tests {
    use crate::secret_test_only::Helper;
}
"#;
        let raw = extract_imports(src, "rust", "crates/ub-check/src/guard.rs");
        let specs: Vec<&str> = raw.iter().map(|r| r.specifier.as_str()).collect();
        assert!(specs.contains(&"crate::model::Finding"));
        assert!(!specs.iter().any(|s| s.contains("secret_test_only")));
    }
}
