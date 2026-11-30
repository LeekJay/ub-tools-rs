use std::path::PathBuf;
use std::process::Command;

use ub_check_lib::cli::run_with_io;
use ub_check_lib::layers::LayersConfig;
use ub_check_lib::model::CheckReport;
use ub_runtime::repo_cache_path;

struct TempRepo {
    dir: PathBuf,
}

impl TempRepo {
    fn new(label: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ub_check_int_{label}_{}_{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp repo");
        let repo = Self { dir };
        repo.git(&["init"]);
        repo.git(&["config", "user.email", "dev@example.com"]);
        repo.git(&["config", "user.name", "Dev"]);
        repo
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(path, content).expect("write fixture file");
    }

    fn remove(&self, rel: &str) {
        std::fs::remove_file(self.dir.join(rel)).expect("remove fixture file");
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit_all(&self, msg: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-m", msg]);
    }

    fn run_cli(&self, extra_args: &[&str]) -> (i32, String, String) {
        let root_str = self.dir.to_string_lossy().into_owned();
        let mut args: Vec<String> = extra_args.iter().map(|s| (*s).to_string()).collect();
        if !extra_args.contains(&"--root") {
            args.push("--root".to_string());
            args.push(root_str);
        }
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_with_io(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    fn run_json(&self, extra_args: &[&str]) -> (i32, CheckReport, String) {
        let mut args = extra_args.to_vec();
        if !args.contains(&"--json") {
            args.push("--json");
        }
        let (code, stdout, stderr) = self.run_cli(&args);
        let report: CheckReport =
            serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("bad JSON ({e}):\n{stdout}"));
        (code, report, stderr)
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        for tool in ["ub-check-guard", "ub-check-index"] {
            let p = repo_cache_path(tool, 1, &self.dir);
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rule_names(report: &CheckReport) -> Vec<&str> {
    report.findings.iter().map(|f| f.rule.as_str()).collect()
}

#[test]
fn guard_incremental_ignores_legacy_catches_new_violations_and_checks_cache_parity() {
    let repo = TempRepo::new("guard_inc_full");
    repo.write(
        "src/app.ts",
        "export function legacy() {\n  // @ts-ignore\n  const a = 1;\n  try { return a; } catch (e) {}\n}\nexport function ok(n: number) {\n  return n + 1;\n}\n",
    );
    repo.write(
        "tests/app.test.ts",
        "import { ok } from '../src/app';\nit('sums', () => {\n  expect(ok(1)).toBe(2);\n  expect(ok(2)).toBe(3);\n});\n",
    );
    repo.commit_all("initial with legacy issues");

    repo.write(
        "src/app.ts",
        "export function legacy() {\n  // @ts-ignore\n  const a = 1;\n  try { return a; } catch (e) {}\n}\nexport function ok(n: number) {\n  return n + 2;\n}\n",
    );
    let (clean_code, clean_rep, _) = repo.run_json(&["--changed", "--only", "guard"]);
    assert_eq!(clean_code, 0);
    assert!(clean_rep.findings.is_empty());

    repo.write(
        "src/app.ts",
        "export function legacy() {\n  // @ts-ignore\n  const a = 1;\n  try { return a; } catch (e) {}\n}\nexport function ok(n: any) {\n  const x = n as any;\n  // ub-guard-allow: justified legacy\n  try { return x; } catch (e) {}\n  // ub-guard-allow:\n  try { return x; } catch (e) {}\n  return x;\n}\n",
    );
    repo.write(
        "tests/app.test.ts",
        "import { ok } from '../src/app';\nit('sums', () => {\n  expect(ok(1)).toBe(2);\n});\nit.skip('skipped', () => {\n  expect(1).toBe(1);\n});\nit('empty', () => {\n  const y = 1;\n});\n",
    );
    let (fail_code, fail_rep, _) = repo.run_json(&["--changed", "--only", "guard"]);
    assert_eq!(fail_code, 2);
    let rules = rule_names(&fail_rep);
    assert!(rules.contains(&"guard.unsafe_type_escape"));
    assert!(rules.contains(&"guard.empty_error_handler"));
    assert!(rules.contains(&"guard.skipped_test"));
    assert!(rules.contains(&"guard.assertionless_test"));
    assert!(rules.contains(&"guard.deleted_assertions"));

    let empty_catch_count = fail_rep
        .findings
        .iter()
        .filter(|f| f.rule == "guard.empty_error_handler")
        .count();
    assert_eq!(
        empty_catch_count, 1,
        "only bare ub-guard-allow should fail while justified allow is exempted"
    );

    assert!(!repo_cache_path("ub-check-index", 1, &repo.dir).exists());
    assert!(!repo_cache_path("ub-check-guard", 1, &repo.dir).exists());

    let (uncached_code, uncached_rep, _) = repo.run_json(&["--full", "--only", "guard", "--no-cache"]);
    assert_eq!(uncached_code, 2);
    assert!(rule_names(&uncached_rep).contains(&"guard.type_or_lint_suppression"));

    let (_, cold_rep, _) = repo.run_json(&["--full", "--only", "guard"]);
    assert_eq!(cold_rep.findings, uncached_rep.findings);
    assert!(cold_rep.summary.cache_misses >= 2);

    let (_, warm_rep, _) = repo.run_json(&["--full", "--only", "guard"]);
    assert_eq!(warm_rep.findings, uncached_rep.findings);
    assert_eq!(warm_rep.summary.cache_misses, 0);
    assert!(warm_rep.summary.cache_hits >= 2);
}

#[test]
fn guard_detects_deleted_assertions_in_rust_inline_cfg_test() {
    let repo = TempRepo::new("guard_rust_inline_test");
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    repo.write(
        "src/lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn checks_add() {\n        assert_eq!(add(1, 2), 3);\n        assert_eq!(add(2, 3), 5);\n    }\n}\n",
    );
    repo.commit_all("init rust");

    repo.write(
        "src/lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn checks_add() {\n        assert_eq!(add(1, 2), 3);\n    }\n}\n",
    );
    let (code, rep, _) = repo.run_json(&["--changed", "--only", "guard"]);
    assert_eq!(code, 2);
    assert!(rule_names(&rep).contains(&"guard.deleted_assertions"));
}

#[test]
fn deps_catches_tsconfig_layer_violations_new_cycles_prod_test_imports_and_fanout() {
    let repo = TempRepo::new("deps_all");
    repo.write(
        "tsconfig.json",
        "{\n  \"compilerOptions\": {\n    \"baseUrl\": \".\",\n    \"paths\": { \"@/*\": [\"src/*\"] },\n  },\n}\n",
    );
    repo.write(
        ".ub-layers.json",
        "{\n  \"version\": 1,\n  \"layers\": [\n    { \"name\": \"domain\", \"paths\": [\"src/domain/**\"], \"allow\": [\"domain\"] },\n    { \"name\": \"infra\", \"paths\": [\"src/infra/**\"], \"allow\": [\"infra\", \"domain\"] }\n  ]\n}\n",
    );
    repo.write(
        "src/legacy/a.ts",
        "import { b } from './b';\nexport const a = () => b();\n",
    );
    repo.write(
        "src/legacy/b.ts",
        "import { a } from './a';\nexport const b = () => 1;\n",
    );
    repo.write("src/infra/db.ts", "export const query = () => 1;\n");
    repo.write("src/m1/x.ts", "export const x1 = 1;\n");
    repo.write("src/m2/x.ts", "export const x2 = 2;\n");
    repo.write("src/m3/x.ts", "export const x3 = 3;\n");
    repo.write("tests/helper.test.ts", "export const t = 1;\n");
    repo.write(
        "src/domain/order.ts",
        "export const total = (n: number) => n;\n",
    );
    repo.commit_all("base arch");

    repo.write(
        "src/legacy/a.ts",
        "// harmless edit\nimport { b } from './b';\nexport const a = () => b();\n",
    );
    let (legacy_code, legacy_rep, _) = repo.run_json(&["--changed", "--only", "deps"]);
    assert_eq!(legacy_code, 0);
    assert!(!rule_names(&legacy_rep).contains(&"deps.cycle"));

    repo.write("src/legacy/c.ts", "import { a } from './a';\nexport const c = () => a();\n");
    repo.write(
        "src/legacy/a.ts",
        "import { b } from './b';\nimport { c } from './c';\nexport const a = () => b() + c();\n",
    );
    repo.write(
        "src/domain/order.ts",
        "import { query } from '@/infra/db';\nimport { t } from '../../tests/helper.test';\nimport { x1 } from '../m1/x';\nimport { x2 } from '../m2/x';\nimport { x3 } from '../m3/x';\nexport const total = (n: number) => n + query() + t + x1 + x2 + x3;\n",
    );

    let (fail_code, fail_rep, _) =
        repo.run_json(&["--changed", "--only", "deps", "--max-fanout", "2"]);
    assert_eq!(fail_code, 2);
    let rules = rule_names(&fail_rep);
    assert!(rules.contains(&"deps.cycle"));
    assert!(rules.contains(&"deps.layer_violation"));
    assert!(rules.contains(&"deps.prod_imports_test"));
    assert!(rules.contains(&"deps.fanout_spike"));

    let (full_code, full_rep, _) = repo.run_json(&["--full", "--only", "deps"]);
    assert_eq!(full_code, 2);
    assert!(rule_names(&full_rep).contains(&"deps.cycle"));

    let root_str = repo.dir.to_string_lossy().into_owned();
    let (init_code, init_out, _) =
        repo.run_cli(&["init-layers", "--root", &root_str, "--stdout"]);
    assert_eq!(init_code, 0);
    let parsed_cfg: LayersConfig = serde_json::from_str(&init_out).expect("valid starter layers JSON");
    assert!(parsed_cfg.layers.iter().any(|l| l.name == "src/domain"));
}

#[test]
fn contract_detects_breaking_changes_deletions_broken_imports_and_unreferenced_exports() {
    let repo = TempRepo::new("contract_all");
    repo.write(
        "src/math.ts",
        "export function sum(a: number, b: number) { return a + b; }\nexport function unusedExport() { return 0; }\n",
    );
    repo.write(
        "src/caller.ts",
        "import { sum } from './math';\nexport const run = () => sum(1, 2);\n",
    );
    repo.write(
        "src/doomed.ts",
        "export const doomedVal = 99;\n",
    );
    repo.write(
        "src/doomed_caller.ts",
        "import { doomedVal } from './doomed';\nexport const useDoomed = () => doomedVal;\n",
    );
    repo.write(
        "src/orphan.ts",
        "export const lonely = 7;\n",
    );
    repo.commit_all("initial contract");

    repo.write(
        "src/math.ts",
        "export function sum(a: number, b: number, c: number) { return a + b + c; }\n",
    );
    repo.remove("src/doomed.ts");
    repo.write(
        "src/broken.ts",
        "import { ghost } from './does_not_exist';\nexport const x = ghost;\n",
    );

    let (code, rep, _) = repo.run_json(&["--changed", "--only", "contract"]);
    assert_eq!(code, 2);
    let rules = rule_names(&rep);
    assert!(rules.contains(&"contract.arity_changed"));
    assert!(rules.contains(&"contract.removed_export"));
    assert!(rules.contains(&"contract.deleted_export_file"));
    assert!(rules.contains(&"contract.broken_import"));

    let arity_finding = rep
        .findings
        .iter()
        .find(|f| f.rule == "contract.arity_changed")
        .unwrap();
    assert_eq!(arity_finding.severity.as_str(), "error");
    assert!(arity_finding.related.contains(&"src/caller.ts".to_string()));

    let removed_finding = rep
        .findings
        .iter()
        .find(|f| f.rule == "contract.removed_export")
        .unwrap();
    assert_eq!(removed_finding.severity.as_str(), "warning");

    let deleted_finding = rep
        .findings
        .iter()
        .find(|f| f.rule == "contract.deleted_export_file")
        .unwrap();
    assert_eq!(deleted_finding.severity.as_str(), "error");
    assert!(
        deleted_finding
            .related
            .contains(&"src/doomed_caller.ts".to_string())
    );

    let (full_code, full_rep, _) = repo.run_json(&["--full", "--only", "contract"]);
    assert_eq!(full_code, 2);
    assert!(
        full_rep
            .findings
            .iter()
            .any(|f| f.rule == "contract.unreferenced_export" && f.file == "src/orphan.ts")
    );
}

#[test]
fn contract_strict_mode_fails_on_unreferenced_removed_export_and_fail_fast_skips() {
    let repo = TempRepo::new("strict_and_fail_fast");
    repo.write("src/solo.ts", "export function legacySolo() { return 1; }\n");
    repo.commit_all("solo");

    repo.write("src/solo.ts", "export function newSolo() { return 1; }\n");
    let (warn_code, warn_rep, _) = repo.run_json(&["--changed", "--only", "contract"]);
    assert_eq!(warn_code, 0);
    assert_eq!(warn_rep.summary.total_warnings, 1);

    let (strict_code, strict_rep, _) =
        repo.run_json(&["--changed", "--only", "contract", "--strict"]);
    assert_eq!(strict_code, 2);
    assert!(!strict_rep.summary.passed);

    repo.write(
        "src/solo.ts",
        "export function newSolo() {\n  try { return 1; } catch (e) {}\n}\n",
    );
    let (ff_code, ff_rep, _) = repo.run_json(&["--changed", "--fail-fast"]);
    assert_eq!(ff_code, 2);
    assert!(!ff_rep.summary.by_direction["deps"].ran);
    assert!(
        ff_rep.summary.by_direction["deps"]
            .skipped_reason
            .as_deref()
            .is_some_and(|s| s.contains("--fail-fast"))
    );
    assert!(!ff_rep.summary.by_direction["contract"].ran);

    let (bad_code, _, bad_err) = repo.run_cli(&["--full", "--changed"]);
    assert_eq!(bad_code, 1);
    assert!(bad_err.contains("--full cannot be combined"));
}

#[test]
fn base_ref_compares_against_commit_and_cli_help_succeeds() {
    let repo = TempRepo::new("base_ref");
    repo.write("src/a.ts", "export function fn1(a: number) { return a; }\n");
    repo.commit_all("c1");

    repo.write(
        "src/a.ts",
        "export function fn1(a: number) {\n  try { return a; } catch (e) {}\n}\n",
    );
    repo.commit_all("c2");

    let (clean_code, clean_rep, _) = repo.run_json(&["--changed", "--only", "guard"]);
    assert_eq!(clean_code, 0);
    assert!(clean_rep.findings.is_empty());

    let (base_code, base_rep, _) = repo.run_json(&["--base", "HEAD~1", "--only", "guard"]);
    assert_eq!(base_code, 2);
    assert!(rule_names(&base_rep).contains(&"guard.empty_error_handler"));

    let (help_code, help_out, _) = repo.run_cli(&["--help"]);
    assert_eq!(help_code, 0);
    assert!(help_out.contains("init-layers"));
}
