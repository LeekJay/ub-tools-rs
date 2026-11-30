use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::lock::normalize_repo_path;

/// Error returned when invoking `git` fails or exits non-zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommandError {
    pub code: i32,
    pub message: String,
}

/// Snapshot of working-tree and diff changes under `root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitChangedSnapshot {
    pub repo_root: PathBuf,
    pub changed: Vec<(PathBuf, ChangedLines)>,
    pub deleted: Vec<PathBuf>,
    pub unborn_head: bool,
}

/// Changed lines within a source file returned by git diff inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangedLines {
    All,
    Ranges(Vec<(usize, usize)>),
}

impl ChangedLines {
    /// Returns true if an inclusive 1-based line span `[start_line, end_line]` overlaps any change.
    pub fn overlaps(&self, start_line: usize, end_line: usize) -> bool {
        match self {
            Self::All => true,
            Self::Ranges(ranges) => ranges
                .iter()
                .any(|&(s, e)| start_line <= e && end_line >= s),
        }
    }

    /// Returns true if a single 1-based line overlaps any change.
    pub fn contains_line(&self, line: usize) -> bool {
        self.overlaps(line, line)
    }

    /// Expands line ranges into a set of 1-based line numbers, or `None` when the whole file changed.
    pub fn to_line_set(&self) -> Option<HashSet<usize>> {
        match self {
            Self::All => None,
            Self::Ranges(ranges) => {
                let mut set = HashSet::new();
                for &(start, end) in ranges {
                    set.extend(start..=end);
                }
                Some(set)
            }
        }
    }
}

/// Run `git -C <root> <args...>` and return `(exit_code, stdout, stderr)`.
pub fn run_git(root: &Path, args: &[&str]) -> (i32, Vec<u8>, String) {
    match Command::new("git").arg("-C").arg(root).args(args).output() {
        Ok(out) => (
            out.status.code().unwrap_or(1),
            out.stdout,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Err(err) => (127, Vec::new(), err.to_string()),
    }
}

fn git_err(code: i32, stderr: &str, fallback: &str) -> GitCommandError {
    let msg = stderr.trim();
    GitCommandError {
        code,
        message: if msg.is_empty() {
            fallback.to_string()
        } else {
            msg.to_string()
        },
    }
}

fn parse_hunk_new_range(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ ")?;
    let plus_idx = rest.find('+')?;
    let after_plus = &rest[plus_idx + 1..];
    let token_end = after_plus
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(after_plus.len());
    let token = &after_plus[..token_end];
    let (start_str, count_str) = match token.split_once(',') {
        Some((s, c)) => (s, Some(c)),
        None => (token, None),
    };
    let start: usize = start_str.parse().ok()?;
    let count: usize = match count_str {
        Some(c) => c.parse().ok()?,
        None => 1,
    };
    if count == 0 {
        let line_num = start.max(1);
        Some((line_num, line_num))
    } else {
        Some((start, start.saturating_add(count - 1)))
    }
}

/// Parse zero-context unified diff output (`git diff -U0 --no-prefix`) into inclusive 1-based line ranges.
pub fn parse_diff_line_ranges(diff_bytes: &[u8]) -> HashMap<String, Vec<(usize, usize)>> {
    let text = String::from_utf8_lossy(diff_bytes);
    let mut ranges_by_file: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    let mut current_file: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with("diff --git ") {
            current_file = None;
            continue;
        }
        if let Some(raw_path) = line.strip_prefix("+++ ") {
            let cleaned = raw_path.strip_suffix('\t').unwrap_or(raw_path);
            current_file = if cleaned == "/dev/null" {
                None
            } else {
                Some(cleaned.to_string())
            };
            continue;
        }
        if line.starts_with("@@ ")
            && let Some(file) = current_file.as_ref()
            && let Some(range) = parse_hunk_new_range(line)
        {
            ranges_by_file.entry(file.clone()).or_default().push(range);
        }
    }
    ranges_by_file
}

/// Parse zero-context unified diff output (`git diff -U0 --no-prefix`) for deleted files.
pub fn parse_diff_deleted_files(diff_bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(diff_bytes);
    let mut deleted = Vec::new();
    let mut old_path: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with("diff --git ") {
            old_path = None;
            continue;
        }
        if let Some(raw_path) = line.strip_prefix("--- ") {
            let cleaned = raw_path.strip_suffix('\t').unwrap_or(raw_path);
            old_path = if cleaned == "/dev/null" {
                None
            } else {
                Some(cleaned.to_string())
            };
            continue;
        }
        if let Some(raw_path) = line.strip_prefix("+++ ") {
            let cleaned = raw_path.strip_suffix('\t').unwrap_or(raw_path);
            if cleaned == "/dev/null"
                && let Some(path) = old_path.take()
            {
                deleted.push(path);
            }
        }
    }
    deleted
}

fn merge_changed_entry(
    map: &mut BTreeMap<PathBuf, ChangedLines>,
    path: PathBuf,
    addition: ChangedLines,
) {
    match (map.get_mut(&path), addition) {
        (Some(existing), ChangedLines::All) => *existing = ChangedLines::All,
        (Some(ChangedLines::All), ChangedLines::Ranges(_)) => {}
        (Some(ChangedLines::Ranges(existing)), ChangedLines::Ranges(mut more)) => {
            existing.append(&mut more);
        }
        (None, add) => {
            map.insert(path, add);
        }
    }
}

/// Collect git-changed, untracked, and deleted files under `root` in a single git pass.
///
/// When `base` is `None`, compares `HEAD` (or unborn working tree) against the working tree;
/// when `Some(ref_name)` is provided, compares `<ref_name>` against the working tree.
pub fn git_changed_snapshot(
    root: &Path,
    base: Option<&str>,
) -> Result<GitChangedSnapshot, GitCommandError> {
    let diff_target = base.unwrap_or("HEAD");
    let ((top_code, top_out, top_err), (st_code, st_out, st_err), (diff_code, diff_out, diff_err)) =
        std::thread::scope(|scope| {
            let top_handle = scope.spawn(|| run_git(root, &["rev-parse", "--show-toplevel"]));
            let st_handle = scope.spawn(|| {
                run_git(
                    root,
                    &[
                        "status",
                        "--porcelain",
                        "-z",
                        "--no-renames",
                        "--untracked-files=all",
                        "--",
                        ".",
                    ],
                )
            });
            let diff_handle = scope.spawn(|| {
                run_git(
                    root,
                    &[
                        "-c",
                        "core.quotepath=false",
                        "diff",
                        "-U0",
                        "--no-renames",
                        "--no-ext-diff",
                        "--no-color",
                        "--no-prefix",
                        diff_target,
                        "--",
                        ".",
                    ],
                )
            });
            (
                top_handle.join().expect("git rev-parse thread"),
                st_handle.join().expect("git status thread"),
                diff_handle.join().expect("git diff thread"),
            )
        });

    if top_code != 0 {
        return Err(git_err(top_code, &top_err, "git status failed"));
    }
    if st_code != 0 {
        return Err(git_err(st_code, &st_err, "git status failed"));
    }

    // Only verify HEAD when `git diff HEAD` failed so normal runs avoid an extra subprocess.
    let unborn_head = if base.is_none() && diff_code != 0 {
        let (head_code, _, _) = run_git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]);
        head_code != 0
    } else {
        false
    };
    if !unborn_head && diff_code != 0 {
        return Err(git_err(diff_code, &diff_err, "git diff failed"));
    }

    let top = PathBuf::from(String::from_utf8_lossy(&top_out).trim());
    let repo_root = normalize_repo_path(&top);
    let limit = normalize_repo_path(root);
    let mut map: BTreeMap<PathBuf, ChangedLines> = BTreeMap::new();
    let mut deleted_set: BTreeSet<PathBuf> = BTreeSet::new();

    for entry in st_out.split(|&b| b == 0) {
        if entry.len() < 4 {
            continue;
        }
        let rel_str = String::from_utf8_lossy(&entry[3..]);
        let path = normalize_repo_path(&top.join(rel_str.as_ref()));
        if !path.starts_with(&limit) {
            continue;
        }
        if base.is_none() && !unborn_head && entry[0] == b'D' && !path.is_file() {
            deleted_set.insert(path.clone());
        }
        let is_untracked = entry.starts_with(b"?? ");
        if !is_untracked && !unborn_head {
            continue;
        }
        if unborn_head && entry[..2].contains(&b'D') {
            continue;
        }
        if path.is_file() {
            merge_changed_entry(&mut map, path, ChangedLines::All);
        }
    }

    if unborn_head {
        return Ok(GitChangedSnapshot {
            repo_root,
            changed: map.into_iter().collect(),
            deleted: Vec::new(),
            unborn_head: true,
        });
    }

    for (rel, ranges) in parse_diff_line_ranges(&diff_out) {
        if ranges.is_empty() {
            continue;
        }
        let path = normalize_repo_path(&top.join(&rel));
        if path.is_file() && path.starts_with(&limit) {
            merge_changed_entry(&mut map, path, ChangedLines::Ranges(ranges));
        }
    }

    for rel in parse_diff_deleted_files(&diff_out) {
        let path = normalize_repo_path(&top.join(&rel));
        if path.starts_with(&limit) {
            deleted_set.insert(path);
        }
    }

    Ok(GitChangedSnapshot {
        repo_root,
        changed: map.into_iter().collect(),
        deleted: deleted_set.into_iter().collect(),
        unborn_head: false,
    })
}

/// Collect git-changed and untracked files under `root`, mapped to their changed 1-based line ranges.
///
/// When `base` is `None`, compares `HEAD` (or unborn working tree) against the working tree;
/// when `Some(ref_name)` is provided, compares `<ref_name>` against the working tree.
pub fn git_changed_lines(
    root: &Path,
    base: Option<&str>,
) -> Result<Vec<(PathBuf, ChangedLines)>, GitCommandError> {
    Ok(git_changed_snapshot(root, base)?.changed)
}

/// Fetch multiple file contents at `rev` using a single `git cat-file --batch` subprocess.
pub fn git_show_files_batch(
    root: &Path,
    rev: &str,
    rel_posix_paths: &[String],
) -> HashMap<String, String> {
    if rel_posix_paths.is_empty() {
        return HashMap::new();
    }

    let mut unique: Vec<&str> = Vec::with_capacity(rel_posix_paths.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(rel_posix_paths.len());
    for path in rel_posix_paths {
        if seen.insert(path.as_str()) {
            unique.push(path.as_str());
        }
    }

    let Ok(mut child) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return HashMap::new();
    };

    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return HashMap::new();
    };
    let Some(stdout) = child.stdout.take() else {
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        return HashMap::new();
    };

    let mut out = HashMap::new();
    let reqs = unique.as_slice();
    std::thread::scope(|scope| {
        let writer_handle = scope.spawn(move || {
            let mut writer = BufWriter::new(stdin);
            for rel in reqs {
                if writeln!(writer, "{rev}:{rel}").is_err() {
                    break;
                }
            }
            let _ = writer.flush();
            drop(writer);
        });

        let mut reader = BufReader::new(stdout);
        let mut header_buf = Vec::new();
        for rel in reqs {
            header_buf.clear();
            let Ok(read_bytes) = reader.read_until(b'\n', &mut header_buf) else {
                break;
            };
            if read_bytes == 0 {
                break;
            }
            let header = String::from_utf8_lossy(&header_buf);
            let header = header.trim_end_matches(['\r', '\n']);
            let Some((rest, size_str)) = header.rsplit_once(' ') else {
                continue;
            };
            let Ok(size) = size_str.parse::<usize>() else {
                continue;
            };
            let Some((_, obj_type)) = rest.rsplit_once(' ') else {
                continue;
            };
            if !matches!(obj_type, "blob" | "tree" | "commit" | "tag") {
                continue;
            }

            let mut blob = vec![0u8; size];
            if reader.read_exact(&mut blob).is_err() {
                break;
            }
            let mut trailer = [0u8; 1];
            if reader.read_exact(&mut trailer).is_err() {
                break;
            }
            if obj_type == "blob" {
                out.insert((*rel).to_string(), String::from_utf8_lossy(&blob).into_owned());
            }
        }

        let _ = writer_handle.join();
    });

    let _ = child.wait();
    out
}

/// Collect added, modified, and untracked files under `root` from `git status -z`.
pub fn git_changed_files(root: &Path) -> Result<Vec<PathBuf>, GitCommandError> {
    let ((top_code, top_out, top_err), (st_code, st_out, st_err)) =
        std::thread::scope(|scope| {
            let top_handle = scope.spawn(|| run_git(root, &["rev-parse", "--show-toplevel"]));
            let st_handle = scope.spawn(|| {
                run_git(
                    root,
                    &[
                        "status",
                        "--porcelain",
                        "-z",
                        "--no-renames",
                        "--untracked-files=all",
                        "--",
                        ".",
                    ],
                )
            });
            (
                top_handle.join().expect("git rev-parse thread"),
                st_handle.join().expect("git status thread"),
            )
        });

    if top_code != 0 {
        return Err(git_err(top_code, &top_err, "git status failed"));
    }
    if st_code != 0 {
        return Err(git_err(st_code, &st_err, "git status failed"));
    }

    let top = PathBuf::from(String::from_utf8_lossy(&top_out).trim());
    let limit = normalize_repo_path(root);
    let mut found = BTreeSet::new();
    for entry in st_out.split(|&b| b == 0) {
        if entry.len() < 4 || entry[..2].contains(&b'D') {
            continue;
        }
        let rel_str = String::from_utf8_lossy(&entry[3..]);
        let path = normalize_repo_path(&top.join(rel_str.as_ref()));
        if path.is_file() && path.starts_with(&limit) {
            found.insert(path);
        }
    }
    Ok(found.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_single_deletion_devnull_and_space_headers() {
        let diff = concat!(
            "diff --git src/my file.ts src/my file.ts\n",
            "index 1111111..2222222 100644\n",
            "--- src/my file.ts\t\n",
            "+++ src/my file.ts\t\n",
            "@@ -10,2 +10,3 @@ export function alpha() {\n",
            "@@ -30 +32 @@ export function beta() {\n",
            "@@ -45,2 +46,0 @@ export function deletedTail() {\n",
            "@@ -1,1 +0,0 @@ top removal\n",
            "diff --git src/removed.ts /dev/null\n",
            "deleted file mode 100644\n",
            "--- src/removed.ts\n",
            "+++ /dev/null\n",
            "@@ -1,5 +0,0 @@\n",
            "diff --git src/other.py src/other.py\n",
            "--- src/other.py\r\n",
            "+++ src/other.py\r\n",
            "@@ -5 +5,2 @@ def second():\r\n",
        );

        let parsed = parse_diff_line_ranges(diff.as_bytes());
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed.get("src/my file.ts"),
            Some(&vec![(10, 12), (32, 32), (46, 46), (1, 1)])
        );
        assert_eq!(parsed.get("src/other.py"), Some(&vec![(5, 6)]));
        assert!(!parsed.contains_key("/dev/null"));
    }

    #[test]
    fn changed_lines_helpers_cover_boundaries_and_line_sets() {
        let ranged = ChangedLines::Ranges(vec![(10, 12), (30, 30)]);
        assert!(ranged.overlaps(5, 10));
        assert!(ranged.overlaps(12, 20));
        assert!(ranged.contains_line(11));
        assert!(ranged.contains_line(30));
        assert!(!ranged.overlaps(1, 9));
        assert!(!ranged.overlaps(13, 29));
        assert!(!ranged.contains_line(31));
        assert_eq!(ranged.to_line_set(), Some(HashSet::from([10, 11, 12, 30])));

        let all = ChangedLines::All;
        assert!(all.overlaps(100, 120));
        assert!(all.contains_line(1));
        assert_eq!(all.to_line_set(), None);
    }

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(label: &str) -> TempDirGuard {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ub_runtime_git_{label}_{}_{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDirGuard(path)
    }

    fn git_ok(root: &Path, args: &[&str]) {
        let (code, _, err) = run_git(root, args);
        assert_eq!(code, 0, "git {args:?} failed: {err}");
    }

    #[test]
    fn git_changed_files_and_lines_cover_unborn_dirty_base_deletions_and_errors() {
        let plain = temp_dir("non_repo");
        let err_files = git_changed_files(&plain.0).unwrap_err();
        assert_eq!(err_files.code, 128);
        assert!(err_files.message.to_lowercase().contains("not a git repository"));
        let err_lines = git_changed_lines(&plain.0, None).unwrap_err();
        assert_eq!(err_lines.code, 128);

        let repo = temp_dir("repo");
        let root = &repo.0;
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        git_ok(root, &["init"]);
        git_ok(root, &["config", "user.email", "dev@example.com"]);
        git_ok(root, &["config", "user.name", "Dev"]);

        // Unborn HEAD: staged + untracked files both report as All and appear in git_changed_files.
        let staged = root.join("src/staged.py");
        let untracked = root.join("src/untracked.py");
        std::fs::write(&staged, "a = 1\nb = 2\n").unwrap();
        std::fs::write(&untracked, "c = 3\n").unwrap();
        git_ok(root, &["add", "src/staged.py"]);

        let unborn_files = git_changed_files(root).unwrap();
        assert_eq!(
            unborn_files,
            vec![normalize_repo_path(&staged), normalize_repo_path(&untracked)]
        );
        let unborn_lines = git_changed_lines(root, None).unwrap();
        assert_eq!(
            unborn_lines,
            vec![
                (normalize_repo_path(&staged), ChangedLines::All),
                (normalize_repo_path(&untracked), ChangedLines::All),
            ]
        );

        // Initial commit + second commit to verify dirty, deletions, and `--base` diffing.
        let gone = root.join("src/gone.py");
        std::fs::write(&gone, "x = 0\n").unwrap();
        std::fs::write(root.join("sub/keep.py"), "k = 1\n").unwrap();
        git_ok(root, &["add", "-A"]);
        git_ok(root, &["commit", "-m", "initial"]);

        std::fs::write(&staged, "a = 10\nb = 2\n").unwrap();
        std::fs::write(root.join("sub/keep.py"), "k = 2\n").unwrap();
        std::fs::remove_file(&gone).unwrap();
        let added = root.join("src/space name.py");
        std::fs::write(&added, "z = 1\n").unwrap();

        let dirty_files = git_changed_files(root).unwrap();
        assert!(!dirty_files.contains(&normalize_repo_path(&gone)));
        assert!(dirty_files.contains(&normalize_repo_path(&staged)));
        assert!(dirty_files.contains(&normalize_repo_path(&added)));

        let sub_files = git_changed_files(&root.join("sub")).unwrap();
        assert_eq!(sub_files, vec![normalize_repo_path(&root.join("sub/keep.py"))]);

        let dirty_lines: HashMap<PathBuf, ChangedLines> =
            git_changed_lines(root, None).unwrap().into_iter().collect();
        assert!(!dirty_lines.contains_key(&normalize_repo_path(&gone)));
        assert_eq!(
            dirty_lines.get(&normalize_repo_path(&staged)),
            Some(&ChangedLines::Ranges(vec![(1, 1)]))
        );
        assert_eq!(
            dirty_lines.get(&normalize_repo_path(&added)),
            Some(&ChangedLines::All)
        );

        git_ok(root, &["add", "-A"]);
        git_ok(root, &["commit", "-m", "second"]);
        let base_lines: HashMap<PathBuf, ChangedLines> = git_changed_lines(root, Some("HEAD~1"))
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(
            base_lines.get(&normalize_repo_path(&staged)),
            Some(&ChangedLines::Ranges(vec![(1, 1)]))
        );
        assert_eq!(
            base_lines.get(&normalize_repo_path(&added)),
            Some(&ChangedLines::Ranges(vec![(1, 1)]))
        );
    }

    #[test]
    fn snapshot_tracks_deleted_files_and_batch_show_reads_base_blobs() {
        let diff = concat!(
            "diff --git src/kept.rs src/kept.rs\n",
            "--- src/kept.rs\n",
            "+++ src/kept.rs\n",
            "@@ -1,1 +1,1 @@\n",
            "diff --git src/removed.ts /dev/null\n",
            "deleted file mode 100644\n",
            "--- src/removed.ts\t\n",
            "+++ /dev/null\n",
            "diff --git src/added.rs src/added.rs\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ src/added.rs\n",
        );
        assert_eq!(
            parse_diff_deleted_files(diff.as_bytes()),
            vec!["src/removed.ts".to_string()]
        );

        let repo = temp_dir("snapshot_batch");
        let root = &repo.0;
        std::fs::create_dir_all(root.join("src")).unwrap();
        git_ok(root, &["init"]);
        git_ok(root, &["config", "user.email", "dev@example.com"]);
        git_ok(root, &["config", "user.name", "Dev"]);

        let keep = root.join("src/keep.ts");
        let gone = root.join("src/gone.ts");
        let utf8 = root.join("src/utf8.txt");
        std::fs::write(&keep, "export const a = 1;\n").unwrap();
        std::fs::write(&gone, "export function goneFn() { return 42; }\n").unwrap();
        std::fs::write(&utf8, "你好，世界\nline2\n").unwrap();
        git_ok(root, &["add", "-A"]);
        git_ok(root, &["commit", "-m", "init"]);

        std::fs::write(&keep, "export const a = 2;\n").unwrap();
        std::fs::remove_file(&gone).unwrap();
        let added = root.join("src/new.ts");
        std::fs::write(&added, "export const n = 3;\n").unwrap();

        let snap = git_changed_snapshot(root, None).unwrap();
        assert!(!snap.unborn_head);
        assert_eq!(snap.deleted, vec![normalize_repo_path(&gone)]);
        let changed_paths: HashSet<PathBuf> = snap.changed.into_iter().map(|(p, _)| p).collect();
        assert!(changed_paths.contains(&normalize_repo_path(&keep)));
        assert!(changed_paths.contains(&normalize_repo_path(&added)));

        let batch = git_show_files_batch(
            root,
            "HEAD",
            &[
                "src/keep.ts".to_string(),
                "src/gone.ts".to_string(),
                "src/utf8.txt".to_string(),
                "src/missing.ts".to_string(),
                "src/keep.ts".to_string(),
            ],
        );
        assert_eq!(
            batch.get("src/keep.ts").map(String::as_str),
            Some("export const a = 1;\n")
        );
        assert_eq!(
            batch.get("src/gone.ts").map(String::as_str),
            Some("export function goneFn() { return 42; }\n")
        );
        assert_eq!(
            batch.get("src/utf8.txt").map(String::as_str),
            Some("你好，世界\nline2\n")
        );
        assert!(!batch.contains_key("src/missing.ts"));
        assert!(git_show_files_batch(root, "HEAD", &[]).is_empty());
    }
}
