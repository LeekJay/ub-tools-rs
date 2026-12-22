//! `--python-wrapping`: TypeScript callbacks and initializers read as the
//! Python crapper reads them.

use std::process::Command;

const SOURCE: &str = r#"export const plain = (x: number) => (x ? 1 : 2);
export const parens = ((x: number) => (x ? 1 : 2));
export const cast = ((x: number) => (x ? 1 : 2)) as Handler;
export const checked = ((x: number) => (x ? 1 : 2)) satisfies Handler;
app.get("/a", ((req: any) => (req ? 1 : 2)) as Handler);
app.get("/b" as const, (req: any) => (req ? 1 : 2));
app.get("/d", (/* note */ (req: any) => (req ? 1 : 2)));
export function wires() {
  app.get("/c", ((req: any) => (req ? 1 : 2)) as Handler);
}
"#;

const VUE: &str = r#"<script setup lang="ts">
const save = ((x: number) => (x ? 1 : 2)) as Handler;
const load = ((x: number) => (x ? 1 : 2));
const shown = computed((() => (save ? 1 : 2)) as any);
</script>
"#;

/// The name and complexity of each function scored in `SOURCE`, in name order.
fn scored(args: &[&str]) -> Vec<(String, u64)> {
    scored_in("a.ts", SOURCE, args)
}

fn scored_in(file: &str, source: &str, args: &[&str]) -> Vec<(String, u64)> {
    let dir = std::env::temp_dir().join(format!(
        "crapper-wrapping-{}-{file}-{}",
        std::process::id(),
        args[0].trim_start_matches('-')
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src").join(file), source).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_crapper"))
        .args(["--no-coverage", "--no-metrics", "--json"])
        .args(args)
        .current_dir(&dir)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut found: Vec<(String, u64)> = report["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|function| {
            (
                function["name"].as_str().unwrap().to_string(),
                function["complexity"].as_u64().unwrap(),
            )
        })
        .collect();
    found.sort();
    found
}

fn named(entries: &[(&str, u64)]) -> Vec<(String, u64)> {
    entries
        .iter()
        .map(|&(name, complexity)| (name.to_string(), complexity))
        .collect()
}

#[test]
fn default_looks_through_type_wrappers() {
    assert_eq!(
        scored(&["--no-cache"]),
        named(&[
            ("GET /a", 2),
            ("GET /b", 2),
            ("GET /c", 2),
            ("GET /d", 2),
            ("cast", 2),
            ("checked", 2),
            ("parens", 2),
            ("plain", 2),
            ("wires", 1),
        ])
    );
}

#[test]
fn python_wrapping_looks_through_parentheses_only() {
    assert_eq!(
        scored(&["--python-wrapping"]),
        named(&[("GET", 2), ("plain", 2), ("wires", 2)])
    );
}

#[test]
fn vue_files_are_read_the_same_with_and_without_it() {
    let default = scored_in("a.vue", VUE, &["--no-cache"]);
    assert_eq!(default.len(), 3, "{default:?}");
    assert_eq!(scored_in("a.vue", VUE, &["--python-wrapping"]), default);
}
