use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use walkdir::WalkDir;

/// Normalized repository source file descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoFile {
    pub abs_path: PathBuf,
    pub rel_posix: String,
    pub language: &'static str,
    pub is_test: bool,
}

pub fn to_posix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if cfg!(windows) {
        raw.replace('\\', "/")
    } else {
        raw.into_owned()
    }
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(comp);
                }
            }
            _ => out.push(comp),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return strip_verbatim(canon);
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim(lexical_normalize(&abs))
}

pub fn is_skipped_dir(name: &str) -> bool {
    crapper_lib::discover::SKIP_DIRS.contains(&name)
}

fn has_skipped_component(rel: &Path) -> bool {
    rel.components().any(|comp| {
        comp.as_os_str()
            .to_str()
            .is_some_and(is_skipped_dir)
    })
}

/// Classify a file path inside `root_resolved` using relative path test detection.
pub fn classify_file(root_resolved: &Path, abs_path: &Path) -> Option<RepoFile> {
    let language = crapper_lib::discover::language_of(abs_path)?;
    let stripped = match abs_path.strip_prefix(root_resolved) {
        Ok(rel) => rel.to_path_buf(),
        Err(_) => {
            let resolved = resolve_path(abs_path);
            resolved.strip_prefix(root_resolved).ok()?.to_path_buf()
        }
    };
    if has_skipped_component(&stripped) {
        return None;
    }
    let rel_posix = to_posix(&stripped);
    if rel_posix.is_empty() {
        return None;
    }
    // Evaluate test-path heuristics strictly on repo-relative paths to avoid host temp dir names colliding.
    let is_test = crapper_lib::discover::is_test_file(Path::new(&rel_posix));
    Some(RepoFile {
        abs_path: abs_path.to_path_buf(),
        rel_posix,
        language,
        is_test,
    })
}

fn walk_target(root_resolved: &Path, target: &Path, out: &mut BTreeMap<String, RepoFile>) {
    let resolved_target = resolve_path(target);
    if !resolved_target.exists() {
        return;
    }
    if resolved_target.is_file() {
        if let Some(rf) = classify_file(root_resolved, &resolved_target) {
            out.insert(rf.rel_posix.clone(), rf);
        }
        return;
    }
    let walker = WalkDir::new(&resolved_target).into_iter().filter_entry(|entry| {
        if entry.depth() == 0 {
            return true;
        }
        if entry.file_type().is_dir() {
            let name = entry.file_name().to_str().unwrap_or("");
            return !is_skipped_dir(name);
        }
        true
    });
    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(rf) = classify_file(root_resolved, entry.path()) {
            out.insert(rf.rel_posix.clone(), rf);
        }
    }
}

/// Walk repository files deterministically (including test files, excluding `SKIP_DIRS`).
pub fn walk_repo_files(root: &Path, explicit_paths: &[PathBuf]) -> Vec<RepoFile> {
    let root_resolved = resolve_path(root);
    let mut found = BTreeMap::new();
    if explicit_paths.is_empty() {
        walk_target(&root_resolved, &root_resolved, &mut found);
    } else {
        for path in explicit_paths {
            let candidate = if path.is_absolute() {
                path.clone()
            } else {
                root_resolved.join(path)
            };
            walk_target(&root_resolved, &candidate, &mut found);
        }
    }
    found.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_file_uses_relative_path_for_test_detection() {
        let fake_root = PathBuf::from("/tmp/tests/my_project");
        let prod = fake_root.join("src/engine.ts");
        let test = fake_root.join("tests/engine.test.ts");

        let prod_rf = classify_file(&fake_root, &prod).expect("prod file");
        assert_eq!(prod_rf.rel_posix, "src/engine.ts");
        assert!(!prod_rf.is_test);

        let test_rf = classify_file(&fake_root, &test).expect("test file");
        assert_eq!(test_rf.rel_posix, "tests/engine.test.ts");
        assert!(test_rf.is_test);
    }
}
