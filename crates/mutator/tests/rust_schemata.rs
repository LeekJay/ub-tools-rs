use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use mutator_lib::engine::{EngineProvider, FormSpanMap, MutateOptions, mutate_file_with};
use mutator_lib::model::Site;
use mutator_lib::runner::{BaselineCache, Command as RunnerCommand, CommandRunner, PersistentRunnerMode, SchemataMode};
use mutator_lib::rust_schemata::{
    RustErrorSpan, RustSchemataSiteMode, compile_rust_schemata, compile_rust_schemata_excluding,
    map_error_spans_to_site_ids,
};
use mutator_lib::sites::discover_raw;
use mutator_lib::sources::DiscoverProvider;
use serde_json::Value;

fn to_sites(source: &str) -> Vec<Site> {
    discover_raw(source, "rust", "src/lib.rs")
        .expect("discover rust sites")
        .into_iter()
        .enumerate()
        .map(|(idx, raw)| Site {
            file: "src/lib.rs".to_string(),
            namespace: "demo".to_string(),
            form_id: format!("fn/f{idx}"),
            name: format!("f{idx}"),
            line: raw.line,
            start: raw.start,
            end: raw.end,
            original: raw.original,
            mutant: raw.mutant,
            category: raw.category,
            mutation_id: format!("m-{idx}"),
            anchor_line: raw.anchor_line,
        })
        .collect()
}

fn find_site<'a>(sites: &'a [Site], line: usize, orig: &str) -> &'a Site {
    sites
        .iter()
        .find(|s| s.line == line && s.original == orig)
        .unwrap_or_else(|| panic!("site not found at line {line} for {orig:?}"))
}

#[test]
fn excludes_const_static_pattern_array_macro_and_attributes() {
    let source = concat!(
        "const C: usize = 1 + 0;\n",
        "static S: bool = true;\n",
        "const fn cfn(x: usize) -> usize { x + 1 }\n",
        "fn arr(_: [u8; 1 + 1]) -> [u8; 1] { [0; 1 + 0] }\n",
        "#[cfg(any(test, not(target_os = \"none\")))]\n",
        "fn pat(x: i32) -> bool {\n",
        "    match x {\n",
        "        0 | 1 => false,\n",
        "        _ => true,\n",
        "    }\n",
        "}\n",
        "fn mac() { println!(\"{}\", 1 + 0); }\n",
    );
    let sites = to_sites(source);
    let plan = compile_rust_schemata(source, &sites);

    let mode_at = |line: usize, orig: &str| {
        let idx = sites
            .iter()
            .position(|s| s.line == line && s.original == orig)
            .unwrap_or_else(|| panic!("missing line {line} orig {orig}"));
        let sp = &plan.site_plans[idx];
        (sp.mode, sp.reason.as_deref())
    };

    assert_eq!(mode_at(1, "+").0, RustSchemataSiteMode::FallbackSubprocess);
    assert_eq!(mode_at(2, "true").0, RustSchemataSiteMode::FallbackSubprocess);
    assert_eq!(mode_at(3, "+").0, RustSchemataSiteMode::FallbackSubprocess);
    assert_eq!(mode_at(4, "1").0, RustSchemataSiteMode::FallbackSubprocess);
    assert_eq!(mode_at(4, "+").0, RustSchemataSiteMode::FallbackSubprocess);
    assert_eq!(mode_at(8, "0").0, RustSchemataSiteMode::FallbackSubprocess);
    assert_eq!(mode_at(8, "1").0, RustSchemataSiteMode::FallbackSubprocess);
    assert_eq!(mode_at(8, "false").0, RustSchemataSiteMode::Schematized);
    assert_eq!(mode_at(9, "true").0, RustSchemataSiteMode::Schematized);
    if sites.iter().any(|s| s.line == 12 && s.original == "+") {
        assert_eq!(mode_at(12, "+").0, RustSchemataSiteMode::FallbackSubprocess);
    }
    assert!(plan.transformed_source.contains("fn __ub_mut_hit("));
}

#[test]
fn rewrites_binary_unary_bool_and_constants_and_preserves_lines() {
    let source = concat!(
        "pub fn calc(a: i32, b: i32, flag: bool) -> i32 {\n",
        "    if !flag && (a > b) {\n",
        "        return -a + 1;\n",
        "    }\n",
        "    0\n",
        "}\n",
        "pub fn lit() -> bool { true }\n",
    );
    let sites = to_sites(source);
    let plan = compile_rust_schemata(source, &sites);

    assert_eq!(plan.fallback_count, 0, "unexpected fallbacks: {:?}", plan.site_plans);
    assert!(plan.schematized_count >= 7);
    assert!(plan.transformed_source.contains("!(flag)"));
    assert!(plan.transformed_source.contains("-(a)"));
    assert!(plan.transformed_source.contains("if __ub_mut_hit("));
    assert!(plan.transformed_source.contains(") || ("));
    assert!(plan.transformed_source.contains(") >= ("));
    assert!(plan.transformed_source.contains(") - ("));
    assert!(plan.transformed_source.contains("false"));
    assert!(plan.transformed_source.contains("fn __ub_mut_active()"));

    let orig_lines = source.lines().count();
    let prefix = plan
        .transformed_source
        .split("#[allow(dead_code, missing_docs)]")
        .next()
        .expect("helper block appended");
    assert_eq!(prefix.trim_end().lines().count(), orig_lines);
}

#[test]
fn excluded_ids_moves_only_requested_site_to_fallback() {
    let source = "pub fn f(a: i32, b: i32) -> i32 { a + b }\npub fn g(x: i32) -> bool { x > 0 }\n";
    let sites = to_sites(source);
    let add_idx = sites.iter().position(|s| s.line == 1 && s.original == "+").unwrap() + 1;
    let excluded = HashSet::from([add_idx]);
    let plan = compile_rust_schemata_excluding(source, &sites, &excluded);

    assert_eq!(plan.site_plans[add_idx - 1].mode, RustSchemataSiteMode::FallbackSubprocess);
    assert_eq!(
        plan.site_plans[add_idx - 1].reason.as_deref(),
        Some("excluded_compile_error")
    );
    let gt_plan = plan
        .site_plans
        .iter()
        .find(|p| p.line == 2 && p.mode == RustSchemataSiteMode::Schematized);
    assert!(gt_plan.is_some());
}

#[test]
fn uses_super_prefix_inside_inline_module() {
    let source = "mod inner {\n    pub fn f(x: i32) -> i32 { x + 1 }\n}\n";
    let sites = to_sites(source);
    let plan = compile_rust_schemata(source, &sites);
    assert!(plan.transformed_source.contains("super::__ub_mut_hit("));
}

fn compile_no_run(crate_dir: &Path, target_dir: &Path) -> (bool, Option<PathBuf>, Vec<RustErrorSpan>) {
    let output = Command::new("cargo")
        .args(["test", "--no-run", "--message-format=json"])
        .current_dir(crate_dir)
        .env("CARGO_TARGET_DIR", target_dir)
        .env("CARGO_BUILD_JOBS", "2")
        .output()
        .expect("run cargo test --no-run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut exe = None;
    let mut spans = Vec::new();
    for line in stdout.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
            && let Some(path) = val.get("executable").and_then(Value::as_str)
        {
            exe = Some(PathBuf::from(path));
        } else if val.get("reason").and_then(Value::as_str) == Some("compiler-message")
            && let Some(msg) = val.get("message")
            && msg.get("level").and_then(Value::as_str) == Some("error")
            && let Some(arr) = msg.get("spans").and_then(Value::as_array)
        {
            for sp in arr {
                if sp.get("is_primary").and_then(Value::as_bool) == Some(true)
                    && sp
                        .get("file_name")
                        .and_then(Value::as_str)
                        .is_some_and(|f| f.replace('\\', "/").ends_with("src/lib.rs"))
                {
                    spans.push(RustErrorSpan {
                        byte_start: sp.get("byte_start").and_then(Value::as_u64).unwrap_or(0)
                            as usize,
                        byte_end: sp.get("byte_end").and_then(Value::as_u64).unwrap_or(0) as usize,
                        line_start: sp.get("line_start").and_then(Value::as_u64).unwrap_or(0)
                            as usize,
                        line_end: sp.get("line_end").and_then(Value::as_u64).unwrap_or(0) as usize,
                    });
                }
            }
        }
    }
    (output.status.success(), exe, spans)
}

#[test]
fn end_to_end_schemata_prune_probe_and_direct_execution_parity() {
    let crate_dir = std::env::temp_dir().join(format!(
        "ub-rust-schemata-int-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let target_dir = crate_dir.join("target-warm");
    std::fs::create_dir_all(crate_dir.join("src")).expect("create src");
    std::fs::write(
        crate_dir.join("Cargo.toml"),
        "[package]\nname = \"schemata_int_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    let source = concat!(
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        "pub fn gt_check(x: i32) -> bool { x > 0 }\n",
        "pub fn join_msg(prefix: String, tail: &str) -> String { prefix + tail }\n",
        "pub fn never_called(x: i32) -> i32 { x + 1 }\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "    use super::*;\n",
        "    #[test]\n",
        "    fn checks() {\n",
        "        assert_eq!(add(2, 3), 5);\n",
        "        assert!(gt_check(5));\n",
        "        assert_eq!(join_msg(\"a\".to_string(), \"b\"), \"ab\");\n",
        "    }\n",
        "}\n",
    );
    let lib_rs = crate_dir.join("src").join("lib.rs");
    let all_sites = to_sites(source);
    let selected = vec![
        find_site(&all_sites, 1, "+").clone(), // killed
        find_site(&all_sites, 2, ">").clone(), // survived
        find_site(&all_sites, 3, "+").clone(), // String + &str -> auto-pruned
        find_site(&all_sites, 4, "+").clone(), // unhit -> probe skip
    ];

    let initial_plan = compile_rust_schemata(source, &selected);
    std::fs::write(&lib_rs, &initial_plan.transformed_source).expect("write initial schemata");
    let (ok1, _exe1, spans1) = compile_no_run(&crate_dir, &target_dir);
    assert!(!ok1, "expected String - &str to fail initial compile");
    let bad_ids = map_error_spans_to_site_ids(&initial_plan, &spans1);
    assert_eq!(bad_ids, vec![3], "expected only site 3 pruned, got {bad_ids:?}");

    let excluded: HashSet<usize> = bad_ids.into_iter().collect();
    let pruned_plan = compile_rust_schemata_excluding(source, &selected, &excluded);
    assert_eq!(pruned_plan.schematized_count, 3);
    assert_eq!(pruned_plan.fallback_count, 1);
    std::fs::write(&lib_rs, &pruned_plan.transformed_source).expect("write pruned schemata");
    let (ok2, exe2, _spans2) = compile_no_run(&crate_dir, &target_dir);
    assert!(ok2, "expected single clean compile after pruning");
    let exe = exe2.expect("test binary executable");

    let probe_path = crate_dir.join("probe.txt");
    let baseline = Command::new(&exe)
        .arg("--test-threads=1")
        .env("UB_MUTATOR_ACTIVE", "0")
        .env("UB_MUTATOR_PROBE_FILE", &probe_path)
        .output()
        .expect("run baseline binary");
    assert!(baseline.status.success());

    let hit_ids: HashSet<usize> = std::fs::read_to_string(&probe_path)
        .expect("read probe")
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect();
    assert!(hit_ids.contains(&1));
    assert!(hit_ids.contains(&2));
    assert!(!hit_ids.contains(&4));

    let mut outcomes = HashMap::new();
    for sp in &pruned_plan.site_plans {
        if sp.mode == RustSchemataSiteMode::Schematized {
            if !hit_ids.contains(&sp.site_index) {
                outcomes.insert(sp.site_index, "survived");
                continue;
            }
            let out = Command::new(&exe)
                .arg("--test-threads=1")
                .env("UB_MUTATOR_ACTIVE", sp.site_index.to_string())
                .env_remove("UB_MUTATOR_PROBE_FILE")
                .output()
                .expect("run mutant binary");
            outcomes.insert(
                sp.site_index,
                if out.status.success() { "survived" } else { "killed" },
            );
        }
    }
    assert_eq!(outcomes.get(&1).copied(), Some("killed"));
    assert_eq!(outcomes.get(&2).copied(), Some("survived"));
    assert_eq!(outcomes.get(&4).copied(), Some("survived"));

    let _ = std::fs::remove_dir_all(&crate_dir);
}

struct StubRustProvider {
    sites: Vec<Site>,
}

impl DiscoverProvider for StubRustProvider {
    fn language_of(&self, path: &Path) -> Option<&'static str> {
        (path.extension().and_then(|e| e.to_str()) == Some("rs")).then_some("rust")
    }

    fn is_test_filename(&self, _file_name: &str) -> bool {
        false
    }

    fn skip_dirs(&self) -> &[&str] {
        &["target"]
    }

    fn test_dirs(&self) -> &[&str] {
        &["tests"]
    }
}

impl EngineProvider for StubRustProvider {
    fn sites_in_file(&self, _source: &str, _path: &Path, _root: &Path, _file_key: &str) -> Vec<Site> {
        self.sites.clone()
    }

    fn form_digests(
        &self,
        _source: &str,
        _path: &Path,
        _root: &Path,
    ) -> HashMap<(String, String), String> {
        HashMap::from([(("demo".to_string(), "fn/f0".to_string()), "digest".to_string())])
    }

    fn form_spans(&self, _source: &str, _path: &Path, _root: &Path) -> FormSpanMap {
        HashMap::from([(
            ("demo".to_string(), "fn/f0".to_string()),
            (1, 20, "f0".to_string(), false),
        )])
    }

    fn test_plan(
        &self,
        root: &Path,
        _source: &Path,
        _language: &str,
        _override_cmd: Option<&str>,
        _xcode_scheme: Option<&str>,
        _xcode_destination: Option<&str>,
    ) -> (RunnerCommand, PathBuf) {
        (
            RunnerCommand::Argv(vec!["cargo".to_string(), "test".to_string()]),
            root.to_path_buf(),
        )
    }
}

#[test]
fn ignores_non_test_bin_artifact_in_lib_and_bin_crate() {
    let crate_dir = std::env::temp_dir().join(format!(
        "ub-rust-lib-and-bin-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(crate_dir.join("src")).expect("create src");
    std::fs::create_dir_all(crate_dir.join("tests")).expect("create tests");
    std::fs::write(
        crate_dir.join("Cargo.toml"),
        concat!(
            "[package]\nname = \"lib_and_bin_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            "[lib]\nname = \"lib_and_bin_demo\"\npath = \"src/lib.rs\"\n",
            "[[bin]]\nname = \"bad_bin\"\npath = \"src/main.rs\"\n",
        ),
    )
    .expect("write Cargo.toml");
    let lib_source = concat!(
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        "pub fn gt_check(x: i32) -> bool { x > 0 }\n",
        "#[cfg(test)]\n",
        "mod tests {\n",
        "    use super::*;\n",
        "    #[test]\n",
        "    fn checks() {\n",
        "        assert_eq!(add(2, 3), 5);\n",
        "        assert!(gt_check(5));\n",
        "    }\n",
        "}\n",
    );
    let lib_rs = crate_dir.join("src").join("lib.rs");
    std::fs::write(&lib_rs, lib_source).expect("write lib.rs");
    std::fs::write(
        crate_dir.join("src").join("main.rs"),
        "fn main() { if std::env::args().any(|a| a == \"--test-threads=1\") { std::process::exit(1); } }\n",
    )
    .expect("write main.rs");
    std::fs::write(
        crate_dir.join("tests").join("uses_bin.rs"),
        "#[test]\nfn bin_exists() { assert!(!env!(\"CARGO_BIN_EXE_bad_bin\").is_empty()); }\n",
    )
    .expect("write integration test");

    let all_sites = to_sites(lib_source);
    let add_site = find_site(&all_sites, 1, "+").clone();
    let gt_site = find_site(&all_sites, 2, ">").clone();
    let add_id = add_site.mutation_id.clone();
    let gt_id = gt_site.mutation_id.clone();
    let provider = StubRustProvider {
        sites: vec![add_site, gt_site],
    };
    let opts = MutateOptions {
        covered_lines: None,
        ignore_coverage: true,
        mutate_all: true,
        lines: None,
        test_command: None,
        timeout_factor: 10.0,
        timeout_cap: None,
        persistent_mode: PersistentRunnerMode::Auto,
        schemata_mode: SchemataMode::Auto,
        full_graph: false,
        mutation_warning: 0,
        max_workers: Some(1),
        xcode_scheme: None,
        xcode_destination: None,
        no_metrics: true,
    };
    let mut baselines = BaselineCache::new();
    let runner = CommandRunner::new(false);
    let res = mutate_file_with(&lib_rs, &crate_dir, &runner, &opts, &mut baselines, &provider);

    let _ = std::fs::remove_dir_all(&crate_dir);
    assert!(!res.baseline_failed, "unexpected baseline failure: {}", res.baseline_message);
    assert_eq!(res.statuses.get(&add_id).map(String::as_str), Some("killed"));
    assert_eq!(res.statuses.get(&gt_id).map(String::as_str), Some("survived"));
}
