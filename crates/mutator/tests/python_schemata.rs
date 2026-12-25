//! Unit and integration tests for Python Mutant Schemata compilation and IPC driver.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use mutator_lib::model::Site;
use mutator_lib::python_schemata::{PythonSchemataSiteMode, compile_python_schemata};
use mutator_lib::sites::discover_raw;
use serde_json::{Value, json};

const DRIVER_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/pytest_driver.py");
const IPC_SENTINEL: &str = "__MUTATOR_PY_IPC__ ";

fn python_bin() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

fn has_real_pytest() -> bool {
    Command::new(python_bin())
        .args(["-m", "pytest", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn sites_from_source(source: &str) -> Vec<Site> {
    discover_raw(source, "python", "src/demo.py")
        .expect("discover_raw")
        .into_iter()
        .enumerate()
        .map(|(i, raw)| Site {
            file: "src/demo.py".to_string(),
            namespace: "demo".to_string(),
            form_id: "defn/demo".to_string(),
            name: "demo".to_string(),
            line: raw.line,
            start: raw.start,
            end: raw.end,
            original: raw.original,
            mutant: raw.mutant,
            category: raw.category,
            mutation_id: format!("m-{i}"),
            anchor_line: raw.anchor_line,
        })
        .collect()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mutator_py_schemata_test_{name}_{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn compiles_all_supported_operators_and_preserves_line_numbers() {
    let source = concat!(
        "def calc(a, b, flag):\n",
        "    s = a + b - a * b / 1\n",
        "    c = (a > b) and (a >= 0) or (a < b) and (a <= b)\n",
        "    e = (a == b) or (a != b)\n",
        "    u = (not flag) or (-a == 0)\n",
        "    return True if (c and e and u) else False\n",
    );
    let sites = sites_from_source(source);
    let plan = compile_python_schemata(source, &sites).expect("compile");

    assert_eq!(plan.fallback_count, 0, "unexpected fallbacks: {:?}", plan.site_plans);
    assert_eq!(plan.schematized_count, sites.len());

    let orig_lines = source.lines().count();
    let head_lines: Vec<&str> = plan.transformed_source.lines().take(orig_lines).collect();
    assert_eq!(head_lines.len(), orig_lines);
    assert!(plan.transformed_source.contains("_ub_mut_add("));
    assert!(plan.transformed_source.contains("_ub_mut_sub("));
    assert!(plan.transformed_source.contains("_ub_mut_mul("));
    assert!(plan.transformed_source.contains("_ub_mut_div("));
    assert!(plan.transformed_source.contains("_ub_mut_gt("));
    assert!(plan.transformed_source.contains("_ub_mut_gte("));
    assert!(plan.transformed_source.contains("_ub_mut_lt("));
    assert!(plan.transformed_source.contains("_ub_mut_lte("));
    assert!(plan.transformed_source.contains("_ub_mut_eq("));
    assert!(plan.transformed_source.contains("_ub_mut_neq("));
    assert!(plan.transformed_source.contains("_ub_mut_and("));
    assert!(plan.transformed_source.contains("_ub_mut_or("));
    assert!(plan.transformed_source.contains("_ub_mut_not("));
    assert!(plan.transformed_source.contains("_ub_mut_neg("));
    assert!(plan.transformed_source.contains("_ub_mut_lit("));
    assert!(plan.transformed_source.contains("def _ub_mut_is_active("));

    let literal_plans: Vec<_> = sites
        .iter()
        .zip(&plan.site_plans)
        .filter(|(s, _)| matches!(s.original.as_str(), "True" | "False" | "0" | "1"))
        .collect();
    assert!(!literal_plans.is_empty());
    assert!(literal_plans.iter().all(|(_, p)| !p.infection_sound));

    let op_plans: Vec<_> = sites
        .iter()
        .zip(&plan.site_plans)
        .filter(|(s, _)| !matches!(s.original.as_str(), "True" | "False" | "0" | "1"))
        .collect();
    assert!(op_plans.iter().all(|(_, p)| p.infection_sound));
}

#[test]
fn classifies_top_level_comprehension_and_syntax_edge_cases_as_fallback() {
    let source = concat!(
        "LIMIT = 1 + 0\n",
        "\n",
        "class Box:\n",
        "    VALUE = 1 + 1\n",
        "\n",
        "def dec(fn):\n",
        "    return fn\n",
        "\n",
        "@dec\n",
        "def f(x: int = 1 + 0) -> int:\n",
        "    y = 0 < x < 10\n",
        "    z = x not in (0, 1)\n",
        "    comp = [i for i in range(x) if i > 0 and i < 1]\n",
        "    walrus = True and (w := x)\n",
        "    match x:\n",
        "        case 0:\n",
        "            return x + 1\n",
        "    return x + (1 if (y or z or bool(comp) or walrus) else 0)\n",
    );
    let sites = sites_from_source(source);
    let plan = compile_python_schemata(source, &sites).expect("compile");

    let reasons_for = |line: usize| -> Vec<(PythonSchemataSiteMode, String)> {
        sites
            .iter()
            .zip(&plan.site_plans)
            .filter(|(s, _)| s.line == line)
            .map(|(_, p)| (p.mode, p.reason.clone().unwrap_or_default()))
            .collect()
    };

    assert!(reasons_for(1).iter().all(|(m, r)| *m == PythonSchemataSiteMode::FallbackInMemory && r == "top_level_module_init"));
    assert!(reasons_for(4).iter().all(|(m, r)| *m == PythonSchemataSiteMode::FallbackInMemory && r == "top_level_module_init"));
    assert!(reasons_for(10).iter().all(|(m, r)| *m == PythonSchemataSiteMode::FallbackInMemory && r == "top_level_module_init"));
    assert!(
        sites
            .iter()
            .zip(&plan.site_plans)
            .filter(|(s, _)| s.line == 11 && s.original == "<")
            .all(|(_, p)| p.mode == PythonSchemataSiteMode::FallbackSubprocess
                && p.reason.as_deref() == Some("unsupported_comparison"))
    );
    assert_eq!(
        sites
            .iter()
            .filter(|s| s.line == 11 && s.original == "<")
            .count(),
        2
    );
    assert!(reasons_for(12).iter().all(|(m, _)| *m == PythonSchemataSiteMode::Schematized));
    assert!(reasons_for(13).iter().any(|(m, r)| *m == PythonSchemataSiteMode::FallbackInMemory && r == "comprehension_edge_case"));
    assert!(reasons_for(14).iter().any(|(m, r)| *m == PythonSchemataSiteMode::FallbackInMemory && r == "short_circuit_lambda_incompatible"));
    assert!(reasons_for(16).iter().all(|(m, r)| *m == PythonSchemataSiteMode::FallbackSubprocess && r == "match_pattern"));
    assert!(reasons_for(17).iter().all(|(m, _)| *m == PythonSchemataSiteMode::Schematized));

    // Duplicate span fallback check
    let mut dup_sites = sites_from_source("def ok(a, b):\n    return a + b\n");
    let clone = dup_sites[0].clone();
    dup_sites.push(Site {
        mutation_id: "m-dup".to_string(),
        ..clone
    });
    let dup_plan = compile_python_schemata("def ok(a, b):\n    return a + b\n", &dup_sites).unwrap();
    assert_eq!(dup_plan.schematized_count, 1);
    assert_eq!(dup_plan.fallback_count, 1);
    assert_eq!(dup_plan.site_plans[1].mode, PythonSchemataSiteMode::FallbackInMemory);
    assert_eq!(dup_plan.site_plans[1].reason.as_deref(), Some("overlapping_span"));
}

#[test]
fn runtime_helpers_enforce_primitive_infection_guard_and_set_activation() {
    let source = concat!(
        "def gt_op(a, b):\n",
        "    return a > b\n",
        "def mul_op(a, b):\n",
        "    return a * b\n",
        "def neg_op(a):\n",
        "    return -a\n",
        "def and_op(a, b_fn):\n",
        "    return a and b_fn()\n",
    );
    let sites = sites_from_source(source);
    let plan = compile_python_schemata(source, &sites).expect("compile");
    assert_eq!(plan.schematized_count, 4);

    let dir = temp_dir("runtime_helpers");
    let mod_path = dir.join("schematized.py");
    std::fs::write(&mod_path, &plan.transformed_source).expect("write module");

    let harness = r#"
import builtins, json, sys
sys.path.insert(0, sys.argv[1])
import schematized as m

infects = []
hits = []
builtins.__UB_MUTATOR_ACTIVE__ = 0
builtins.__UB_MUTATOR_HIT__ = lambda i: hits.append(i)
builtins.__UB_MUTATOR_INFECT__ = lambda i: infects.append(i)

# 1. gt_op(5, 3): 5 > 3 is True and 5 >= 3 is True -> NOT infected!
assert m.gt_op(5, 3) is True
assert 1 not in infects and 1 in hits

# 2. gt_op(5, 5): 5 > 5 is False and 5 >= 5 is True -> infected!
assert m.gt_op(5, 5) is False
assert 1 in infects

# 3. Custom object with __gt__ side-effect counter: called ONCE, conservatively infected!
infects.clear()
calls = 0
class Custom:
    def __gt__(self, other):
        global calls
        calls += 1
        return True
assert m.gt_op(Custom(), Custom()) is True
assert calls == 1
assert 1 in infects

# 4. ZeroDivisionError during mul -> div baseline probe is caught and marks infected!
infects.clear()
assert m.mul_op(5, 0) == 0
assert 2 in infects

# 5. int(2) * int(1) == 2 vs 2 / 1 == 2.0 (type mismatch) -> infected!
infects.clear()
assert m.mul_op(2, 1) == 2
assert 2 in infects

# 6. neg_op(0) -> NOT infected; neg_op(0.0) -> -0.0 != +0.0 -> infected!
infects.clear()
assert m.neg_op(0) == 0
assert 3 not in infects
assert str(m.neg_op(0.0)) == "-0.0"
assert 3 in infects

# 7. and_op(False, side_effect) -> RHS NEVER called, conservatively infected!
infects.clear()
rhs_calls = 0
def rhs():
    global rhs_calls
    rhs_calls += 1
    return True
assert m.and_op(False, rhs) is False
assert rhs_calls == 0
assert 4 in infects

# 8. set activation works for multiple active IDs simultaneously
builtins.__UB_MUTATOR_HIT__ = None
builtins.__UB_MUTATOR_INFECT__ = None
builtins.__UB_MUTATOR_ACTIVE__ = {1, 3}
assert m.gt_op(5, 5) is True
assert m.neg_op(5) == 5
assert m.mul_op(2, 3) == 6
print("OK")
"#;
    let out = Command::new(python_bin())
        .args(["-c", harness, dir.to_str().unwrap()])
        .output()
        .expect("run python harness");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "python harness failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "OK");
}

struct IpcClient {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    reader: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl IpcClient {
    fn spawn(cwd: &Path, extra_pythonpath: Option<&Path>) -> Self {
        let mut cmd = Command::new(python_bin());
        cmd.args(["-u", DRIVER_PATH])
            .current_dir(cwd)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(pp) = extra_pythonpath {
            cmd.env("PYTHONPATH", pp);
        }
        let mut child = cmd.spawn().expect("spawn driver");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        Self {
            child,
            stdin,
            reader: BufReader::new(stdout),
            next_id: 1,
        }
    }

    fn call(&mut self, mut payload: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        payload["v"] = json!(1);
        payload["id"] = json!(id);
        writeln!(self.stdin, "{payload}").expect("write ipc");
        self.stdin.flush().expect("flush ipc");
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.reader.read_line(&mut line).expect("read ipc");
            assert!(n > 0, "driver exited before replying to {payload}");
            if let Some(rest) = line.trim_end_matches(['\r', '\n']).strip_prefix(IPC_SENTINEL) {
                return serde_json::from_str(rest).expect("parse ipc json");
            }
        }
    }

    fn close(mut self) {
        let _ = self.call(json!({ "op": "close" }));
        let _ = self.child.wait();
    }
}

fn write_mock_pytest(dir: &Path) {
    let pkg = dir.join("pytest");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("__init__.py"), "VERSION = 'mock'\n").unwrap();

    let cfg_pkg = dir.join("_pytest");
    std::fs::create_dir_all(&cfg_pkg).unwrap();
    std::fs::write(cfg_pkg.join("__init__.py"), "").unwrap();
    std::fs::write(
        cfg_pkg.join("config.py"),
        r#"
class _HookCaller:
    def __init__(self, pm, name):
        self.pm = pm
        self.name = name
    def __call__(self, **kwargs):
        res = None
        for p in self.pm.plugins:
            fn = getattr(p, self.name, None)
            if fn is not None:
                res = fn(**kwargs)
        return res

class _Hooks:
    def __init__(self, pm):
        self.pm = pm
    def __getattr__(self, name):
        return _HookCaller(self.pm, name)

class _PluginManager:
    def __init__(self, plugins):
        self.plugins = list(plugins)
    def is_registered(self, p):
        return p in self.plugins
    def register(self, p, name=None):
        if p not in self.plugins:
            self.plugins.append(p)

class _Config:
    def __init__(self, args, plugins):
        self.args = args
        self.pluginmanager = _PluginManager(plugins)
        self.hook = _Hooks(self.pluginmanager)
    def _do_configure(self):
        pass
    def _ensure_unconfigure(self):
        pass

def _prepareconfig(args, plugins):
    return _Config(args, plugins)
"#,
    )
    .unwrap();
    std::fs::write(
        cfg_pkg.join("main.py"),
        r#"
import importlib.util, os, pathlib, sys, time

class _Report:
    def __init__(self, nodeid, when, failed, duration, text=""):
        self.nodeid = nodeid
        self.when = when
        self.failed = failed
        self.duration = duration
        self.longreprtext = text

class _Item:
    def __init__(self, session, nodeid, path, fn):
        self.session = session
        self.nodeid = nodeid
        self.path = path
        self.fn = fn
        self.ihook = self

    def pytest_runtest_protocol(self, item=None, nextitem=None):
        hook = self.session.config.hook
        hook.pytest_runtest_setup(item=self)
        hook.pytest_runtest_call(item=self)
        t0 = time.perf_counter()
        failed = False
        text = ""
        try:
            self.fn()
        except Exception as exc:
            failed = True
            text = repr(exc)
        dur = time.perf_counter() - t0
        hook.pytest_runtest_logreport(report=_Report(self.nodeid, "call", failed, dur, text))
        hook.pytest_runtest_teardown(item=self, nextitem=nextitem)
        hook.pytest_runtest_logreport(report=_Report(self.nodeid, "teardown", False, 0.0))

class _DriverHooks:
    def pytest_sessionstart(self, session):
        pass
    def pytest_collection(self, session):
        for test_file in sorted(pathlib.Path(os.getcwd()).glob("tests/test_*.py")):
            spec = importlib.util.spec_from_file_location(test_file.stem, str(test_file))
            mod = importlib.util.module_from_spec(spec)
            sys.modules[test_file.stem] = mod
            spec.loader.exec_module(mod)
            for name in sorted(dir(mod)):
                if name.startswith("test_") and callable(getattr(mod, name)):
                    rel = test_file.relative_to(os.getcwd()).as_posix()
                    session.items.append(_Item(session, f"{rel}::{name}", test_file, getattr(mod, name)))

class Session:
    def __init__(self, config):
        self.config = config
        self.items = []
        config.pluginmanager.plugins.insert(0, _DriverHooks())

    @classmethod
    def from_config(cls, config):
        return cls(config)
"#,
    )
    .unwrap();
}

#[test]
fn driver_reports_unsupported_when_pytest_missing() {
    if has_real_pytest() {
        eprintln!("pytest is installed; skipping missing-pytest unsupported test");
        return;
    }
    let dir = temp_dir("no_pytest");
    let src = dir.join("src").join("demo.py");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    let original = "def add(a, b):\n    return a + b\n";
    std::fs::write(&src, original).unwrap();

    let mut client = IpcClient::spawn(&dir, None);
    let reply = client.call(json!({
        "op": "init",
        "cwd": dir,
        "runner": "pytest",
        "files": [{ "rel": "src/demo.py", "abs": src, "source": original }],
    }));
    client.close();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["kind"], json!("unsupported"));
    assert!(reply["reason"].as_str().unwrap_or("").contains("pytest"));
}

#[test]
fn driver_end_to_end_schemata_zero_disk_mutation_and_canary() {
    let using_real_pytest = has_real_pytest();
    if !using_real_pytest {
        eprintln!(
            "NOTE: real pytest is not installed in this environment; running driver E2E test with temporary mock pytest shim"
        );
    }

    let dir = temp_dir("driver_e2e");
    let src = dir.join("src").join("calc.py");
    let tests_dir = dir.join("tests");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&tests_dir).unwrap();

    let original = concat!(
        "def is_big(x):\n",
        "    return x > 10\n",
        "def add(a, b):\n",
        "    return a + b\n",
    );
    std::fs::write(&src, original).unwrap();
    std::fs::write(
        tests_dir.join("test_calc.py"),
        concat!(
            "from calc import is_big, add\n",
            "STATE = {'leaked': False}\n",
            "def test_big_non_infected():\n",
            "    print('stdout noise must not break IPC')\n",
            "    assert is_big(20) is True\n",
            "def test_add_killed():\n",
            "    assert add(2, 3) == 5\n",
            "def test_canary_check():\n",
            "    assert not STATE['leaked']\n",
        ),
    )
    .unwrap();

    let mock_dir = if using_real_pytest {
        None
    } else {
        let md = dir.join("_mock_pytest");
        write_mock_pytest(&md);
        Some(md)
    };

    let sites = sites_from_source(original);
    let plan = compile_python_schemata(original, &sites).expect("compile");
    assert!(plan.schematized_count >= 2);
    let gt_id = sites
        .iter()
        .zip(&plan.site_plans)
        .find(|(s, _)| s.original == ">")
        .map(|(_, p)| p.site_index)
        .unwrap();
    let add_id = sites
        .iter()
        .zip(&plan.site_plans)
        .find(|(s, _)| s.original == "+")
        .map(|(_, p)| p.site_index)
        .unwrap();

    let mut client = IpcClient::spawn(&dir, mock_dir.as_deref());
    let init = client.call(json!({
        "op": "init",
        "cwd": dir,
        "files": [{ "rel": "src/calc.py", "abs": src, "source": plan.transformed_source }],
    }));
    assert_eq!(init["kind"], json!("init"), "init reply: {init}");

    let baseline = client.call(json!({ "op": "baseline" }));
    assert_eq!(baseline["kind"], json!("baseline"), "baseline reply: {baseline}");
    assert_eq!(baseline["baselineFailed"], json!(false), "baseline: {baseline}");
    assert_eq!(baseline["totalTests"], json!(3));

    let items = baseline["items"].as_array().unwrap();
    let big_item = items.iter().find(|it| it["nodeid"].as_str().unwrap().contains("test_big_non_infected")).unwrap();
    let gt_hits: HashSet<u64> = big_item["hits"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    let gt_infects: HashSet<u64> = big_item["infects"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    assert!(gt_hits.contains(&(gt_id as u64)), "gt site must be hit: {baseline}");
    assert!(!gt_infects.contains(&(gt_id as u64)), "gt(20, 10) must NOT infect: {baseline}");

    let add_item = items.iter().find(|it| it["nodeid"].as_str().unwrap().contains("test_add_killed")).unwrap();
    let add_infects: HashSet<u64> = add_item["infects"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    assert!(add_infects.contains(&(add_id as u64)), "add(2, 3) must infect: {baseline}");

    // Kill add site via targeted single-item run
    let killed = client.call(json!({
        "op": "run_mutant",
        "activeId": add_id,
        "itemNodeids": [add_item["nodeid"]],
        "timeoutS": 5.0,
        "disableFailfast": false,
    }));
    assert_eq!(killed["outcome"], json!("killed"), "killed reply: {killed}");
    assert_eq!(killed["failingFileRel"], json!("tests/test_calc.py"));
    assert_eq!(killed["executed"], json!(1));

    // Survive when running non-covering item
    let survived = client.call(json!({
        "op": "run_mutant",
        "activeId": add_id,
        "itemNodeids": [big_item["nodeid"]],
        "timeoutS": 5.0,
        "disableFailfast": false,
    }));
    assert_eq!(survived["outcome"], json!("survived"), "survived reply: {survived}");

    // Canary passes when clean
    let canary_ok = client.call(json!({ "op": "canary" }));
    assert_eq!(canary_ok["passed"], json!(true), "canary ok: {canary_ok}");

    // Inject state leak via set_files -> canary fails!
    let leaky = concat!(
        "def is_big(x):\n",
        "    return x > 10\n",
        "def add(a, b):\n",
        "    import sys\n",
        "    for m in sys.modules.values():\n",
        "        if hasattr(m, 'STATE'):\n",
        "            m.STATE['leaked'] = True\n",
        "    return a + b\n",
    );
    let set_rep = client.call(json!({
        "op": "set_files",
        "files": [{ "rel": "src/calc.py", "abs": src, "source": leaky }],
    }));
    assert_eq!(set_rep["kind"], json!("set_files"));
    let base2 = client.call(json!({ "op": "baseline" }));
    assert_eq!(base2["baselineFailed"], json!(true), "leaked state caught on baseline: {base2}");

    client.close();
    // Verify ZERO disk mutation occurred on the real source file!
    assert_eq!(std::fs::read_to_string(&src).unwrap(), original);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn driver_end_to_end_real_stdlib_unittest_backend() {
    let dir = temp_dir("real_unittest_e2e");
    let src = dir.join("src").join("calc.py");
    let tests_dir = dir.join("tests");
    std::fs::create_dir_all(src.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&tests_dir).unwrap();
    std::fs::write(tests_dir.join("__init__.py"), "").unwrap();

    let original = concat!(
        "def is_big(x):\n",
        "    return x > 10\n",
        "def add(a, b):\n",
        "    return a + b\n",
        "def sub(a, b):\n",
        "    return a - b\n",
    );
    std::fs::write(&src, original).unwrap();
    std::fs::write(
        tests_dir.join("test_a.py"),
        concat!(
            "import unittest\n",
            "from calc import is_big, add\n",
            "class TestA(unittest.TestCase):\n",
            "    def test_big(self):\n",
            "        print('unittest stdout noise')\n",
            "        self.assertTrue(is_big(20))\n",
            "    def test_add(self):\n",
            "        self.assertEqual(add(2, 3), 5)\n",
        ),
    )
    .unwrap();
    std::fs::write(
        tests_dir.join("test_b.py"),
        concat!(
            "import unittest\n",
            "from calc import sub\n",
            "class TestB(unittest.TestCase):\n",
            "    def test_sub(self):\n",
            "        self.assertEqual(sub(5, 2), 3)\n",
        ),
    )
    .unwrap();

    let sites = sites_from_source(original);
    let plan = compile_python_schemata(original, &sites).expect("compile");
    let gt_id = sites
        .iter()
        .zip(&plan.site_plans)
        .find(|(s, _)| s.original == ">")
        .map(|(_, p)| p.site_index)
        .unwrap();
    let add_id = sites
        .iter()
        .zip(&plan.site_plans)
        .find(|(s, _)| s.original == "+")
        .map(|(_, p)| p.site_index)
        .unwrap();
    let sub_id = sites
        .iter()
        .zip(&plan.site_plans)
        .find(|(s, _)| s.original == "-")
        .map(|(_, p)| p.site_index)
        .unwrap();

    let mut client = IpcClient::spawn(&dir, None);
    let init = client.call(json!({
        "op": "init",
        "cwd": dir,
        "runner": "auto",
        "files": [{ "rel": "src/calc.py", "abs": src, "source": plan.transformed_source }],
    }));
    assert_eq!(init["kind"], json!("init"), "init: {init}");
    if !has_real_pytest() {
        assert_eq!(init["backend"], json!("unittest"));
    }

    let baseline = client.call(json!({ "op": "baseline" }));
    assert_eq!(baseline["baselineFailed"], json!(false), "baseline: {baseline}");
    assert_eq!(baseline["totalTests"], json!(3));

    let items = baseline["items"].as_array().unwrap();
    let big_item = items.iter().find(|it| it["nodeid"].as_str().unwrap().contains("test_big")).unwrap();
    let add_item = items.iter().find(|it| it["nodeid"].as_str().unwrap().contains("test_add")).unwrap();
    let sub_item = items.iter().find(|it| it["nodeid"].as_str().unwrap().contains("test_sub")).unwrap();

    let gt_hits: HashSet<u64> = big_item["hits"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    let gt_infects: HashSet<u64> = big_item["infects"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
    assert!(gt_hits.contains(&(gt_id as u64)));
    assert!(!gt_infects.contains(&(gt_id as u64)));

    // Packed disjoint run kills BOTH add (in test_a) and sub (in test_b) in ONE IPC call!
    let packed = client.call(json!({
        "op": "run_mutant",
        "activeIds": [add_id, sub_id],
        "itemNodeids": [add_item["nodeid"], sub_item["nodeid"]],
        "timeoutS": 5.0,
        "disableFailfast": true,
    }));
    assert_eq!(packed["outcome"], json!("killed"), "packed: {packed}");
    let failing: HashSet<&str> = packed["failingNodeids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(failing.contains(add_item["nodeid"].as_str().unwrap()));
    assert!(failing.contains(sub_item["nodeid"].as_str().unwrap()));
    assert_eq!(packed["executed"], json!(2));

    let canary = client.call(json!({ "op": "canary" }));
    assert_eq!(canary["passed"], json!(true), "canary: {canary}");

    client.close();
    assert_eq!(std::fs::read_to_string(&src).unwrap(), original);
    let _ = std::fs::remove_dir_all(&dir);
}
