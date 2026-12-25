"""Single-process persistent in-memory pytest Mutant Schemata driver.

Reads newline-delimited JSON commands from stdin and writes sentinel-prefixed
JSON responses on the original stdout stream while redirecting pytest/test
stdout to stderr so IPC framing is never corrupted.
"""

from __future__ import annotations

import builtins
import importlib
import importlib.abc
import importlib.machinery
import importlib.util
import inspect
import json
import linecache
import os
import sys
import time
import traceback
import unittest

SENTINEL = "__MUTATOR_PY_IPC__ "
for _stream in (sys.stdin, sys.stdout, sys.stderr):
    _reconf = getattr(_stream, "reconfigure", None)
    if _reconf is not None:
        try:
            _reconf(encoding="utf-8", errors="replace")
        except Exception:
            pass
_REAL_STDOUT = sys.stdout
sys.stdout = sys.stderr


def _norm_key(path: str) -> str:
    return os.path.normcase(os.path.realpath(path))


def _rel_posix(path: str, cwd: str) -> str:
    try:
        rel = os.path.relpath(os.path.realpath(path), os.path.realpath(cwd))
        return rel.replace("\\", "/")
    except Exception:
        return path.replace("\\", "/")


def _emit(payload: dict) -> None:
    line = SENTINEL + json.dumps(payload, separators=(",", ":")) + "\n"
    _REAL_STDOUT.write(line)
    _REAL_STDOUT.flush()


class _InMemoryLoader(importlib.abc.Loader):
    def __init__(self, fullname: str, origin: str, source: str, is_pkg: bool) -> None:
        self.fullname = fullname
        self.origin = origin
        self.source = source
        self._is_pkg = is_pkg

    def create_module(self, spec):
        return None

    def exec_module(self, module) -> None:
        code = compile(self.source, self.origin, "exec")
        exec(code, module.__dict__)

    def get_source(self, fullname: str) -> str:
        return self.source

    def get_filename(self, fullname: str) -> str:
        return self.origin

    def is_package(self, fullname: str) -> bool:
        return self._is_pkg


class _InMemoryFinder(importlib.abc.MetaPathFinder):
    def __init__(self) -> None:
        self.sources: dict[str, str] = {}
        self.origins: dict[str, str] = {}
        self._in_find = False

    def set_files(self, files: list[dict]) -> list[str]:
        updated_keys: list[str] = []
        self.sources.clear()
        self.origins.clear()
        for entry in files:
            abs_path = entry["abs"]
            key = _norm_key(abs_path)
            self.sources[key] = entry["source"]
            self.origins[key] = abs_path
            linecache.cache.pop(abs_path, None)
            updated_keys.append(key)
        importlib.invalidate_caches()
        return updated_keys

    def find_spec(self, fullname: str, path=None, target=None):
        if self._in_find or not self.sources:
            return None
        self._in_find = True
        try:
            spec = importlib.machinery.PathFinder.find_spec(fullname, path, target)
        finally:
            self._in_find = False
        if spec is None or not spec.origin:
            return None
        key = _norm_key(spec.origin)
        source = self.sources.get(key)
        if source is None:
            return None
        is_pkg = spec.submodule_search_locations is not None
        loader = _InMemoryLoader(fullname, spec.origin, source, is_pkg)
        new_spec = importlib.util.spec_from_loader(
            fullname,
            loader,
            origin=spec.origin,
            is_package=is_pkg,
        )
        if new_spec is None:
            return None
        new_spec.has_location = True
        if is_pkg:
            new_spec.submodule_search_locations = spec.submodule_search_locations
        return new_spec


def _evict_modules(keys: set[str]) -> None:
    if not keys:
        return
    stale = []
    for name, mod in list(sys.modules.items()):
        mod_file = getattr(mod, "__file__", None)
        if mod_file and _norm_key(mod_file) in keys:
            stale.append(name)
    for name in stale:
        sys.modules.pop(name, None)


def _tail_text(parts: list[str], limit: int = 4096) -> str:
    joined = "\n".join(p for p in parts if p)
    return joined[-limit:] if len(joined) > limit else joined


def _report_text(report) -> str:
    text = getattr(report, "longreprtext", None)
    if text:
        return str(text)
    longrepr = getattr(report, "longrepr", None)
    return str(longrepr) if longrepr is not None else ""


class _MutatorPlugin:
    def __init__(self, cwd: str) -> None:
        self.cwd = cwd
        self.recording = False
        self.current_nodeid: str | None = None
        self.item_hits: dict[str, set[int]] = {}
        self.item_infects: dict[str, set[int]] = {}
        self.item_durations: dict[str, float] = {}
        self.item_failed: dict[str, bool] = {}
        self.module_hits: set[int] = set()
        self.module_infects: set[int] = set()
        self.failure_parts: list[str] = []
        self.run_reports: list = []

    def reset_baseline(self) -> None:
        self.recording = True
        self.current_nodeid = None
        self.item_hits.clear()
        self.item_infects.clear()
        self.item_durations.clear()
        self.item_failed.clear()
        self.module_hits.clear()
        self.module_infects.clear()
        self.failure_parts.clear()
        self.run_reports.clear()

    def begin_run(self) -> None:
        self.recording = False
        self.current_nodeid = None
        self.failure_parts.clear()
        self.run_reports.clear()

    def record_hit(self, site_id: int) -> None:
        if not self.recording:
            return
        if self.current_nodeid is None:
            self.module_hits.add(site_id)
        else:
            self.item_hits.setdefault(self.current_nodeid, set()).add(site_id)

    def record_infect(self, site_id: int) -> None:
        if not self.recording:
            return
        if self.current_nodeid is None:
            self.module_infects.add(site_id)
        else:
            self.item_infects.setdefault(self.current_nodeid, set()).add(site_id)

    def pytest_runtest_setup(self, item) -> None:
        if self.recording:
            self.current_nodeid = item.nodeid
            self.item_hits.setdefault(item.nodeid, set())
            self.item_infects.setdefault(item.nodeid, set())

    def pytest_runtest_call(self, item) -> None:
        if self.recording:
            self.current_nodeid = item.nodeid

    def pytest_runtest_teardown(self, item, nextitem=None) -> None:
        if self.recording:
            self.current_nodeid = item.nodeid

    def pytest_runtest_logreport(self, report) -> None:
        self.run_reports.append(report)
        if report.failed:
            self.failure_parts.append(_report_text(report))
        if self.recording:
            nodeid = report.nodeid
            dur_ms = float(getattr(report, "duration", 0.0) or 0.0) * 1000.0
            self.item_durations[nodeid] = self.item_durations.get(nodeid, 0.0) + dur_ms
            if report.failed:
                self.item_failed[nodeid] = True
            if report.when == "teardown":
                self.current_nodeid = None

    def pytest_collectreport(self, report) -> None:
        if report.failed:
            self.failure_parts.append(_report_text(report))


class _RecordingResult(unittest.TestResult):
    def __init__(self) -> None:
        super().__init__()
        self.failure_texts: list[str] = []

    def addError(self, test, err) -> None:
        super().addError(test, err)
        self.failure_texts.append(self._exc_info_to_string(err, test))

    def addFailure(self, test, err) -> None:
        super().addFailure(test, err)
        self.failure_texts.append(self._exc_info_to_string(err, test))

    def addUnexpectedSuccess(self, test) -> None:
        super().addUnexpectedSuccess(test)
        self.failure_texts.append(f"unexpected success: {test.id()}")

    @property
    def failed(self) -> bool:
        return bool(self.errors or self.failures or self.unexpectedSuccesses)


def _parse_unittest_discover_args(args: list[str], cwd: str) -> tuple[str, str, str | None]:
    tokens = list(args)
    if tokens and tokens[0] == "discover":
        tokens = tokens[1:]
    start_dir = cwd
    pattern = "test*.py"
    top_level: str | None = None
    idx = 0
    while idx < len(tokens):
        tok = tokens[idx]
        if tok in ("-s", "--start-directory") and idx + 1 < len(tokens):
            start_dir = tokens[idx + 1]
            idx += 2
        elif tok in ("-p", "--pattern") and idx + 1 < len(tokens):
            pattern = tokens[idx + 1]
            idx += 2
        elif tok in ("-t", "--top-level-directory") and idx + 1 < len(tokens):
            top_level = tokens[idx + 1]
            idx += 2
        else:
            idx += 1
    if not os.path.isabs(start_dir):
        start_dir = os.path.join(cwd, start_dir)
    if top_level is not None and not os.path.isabs(top_level):
        top_level = os.path.join(cwd, top_level)
    return start_dir, pattern, top_level


def _flatten_unittest_suite(suite) -> list:
    items = []
    for entry in suite:
        if isinstance(entry, unittest.TestSuite):
            items.extend(_flatten_unittest_suite(entry))
        else:
            items.append(entry)
    return items


class _DriverState:
    def __init__(self) -> None:
        self.cwd = os.getcwd()
        self.pytest_args: list[str] = []
        self.runner_mode = "auto"
        self.backend: str | None = None
        self.pytest_mod = None
        self.config = None
        self.session = None
        self.plugin: _MutatorPlugin | None = None
        self.finder = _InMemoryFinder()
        self.items_by_id: dict[str, object] = {}
        self.item_order: list[str] = []
        self.item_file_rel: dict[str, str] = {}
        self.unittest_specs: dict[str, tuple[type, str]] = {}
        self.target_keys: set[str] = set()
        self.session_dirty = True

    def _ensure_finder_installed(self) -> None:
        if self.finder not in sys.meta_path:
            sys.meta_path.insert(0, self.finder)

    def _ensure_sys_path(self) -> None:
        for candidate in (os.path.join(self.cwd, "src"), self.cwd):
            if os.path.isdir(candidate) and candidate not in sys.path:
                sys.path.insert(0, candidate)

    def _close_session(self) -> None:
        if self.config is not None:
            try:
                self.config._ensure_unconfigure()
            except Exception:
                pass
        self.config = None
        self.session = None
        self.plugin = None
        self.items_by_id.clear()
        self.item_order.clear()
        self.item_file_rel.clear()
        self.unittest_specs.clear()
        self.session_dirty = True

    def handle_init(self, msg: dict) -> dict:
        req_id = msg.get("id", 0)
        self.cwd = msg.get("cwd") or os.getcwd()
        self.pytest_args = list(msg.get("pytestArgs") or [])
        self.runner_mode = str(msg.get("runner") or "auto")
        if os.path.isdir(self.cwd):
            os.chdir(self.cwd)
        self._ensure_sys_path()
        self._ensure_finder_installed()
        files = list(msg.get("files") or [])
        keys = set(self.finder.set_files(files))
        _evict_modules(self.target_keys | keys)
        self.target_keys = keys
        self._close_session()
        self.pytest_mod = None
        self.backend = None

        if self.runner_mode == "unittest":
            self.backend = "unittest"
            return {"v": 1, "id": req_id, "ok": True, "kind": "init", "backend": "unittest"}

        try:
            import pytest  # type: ignore

            self.pytest_mod = pytest
            self.backend = "pytest"
        except Exception as exc:
            if self.runner_mode == "pytest":
                return {
                    "v": 1,
                    "id": req_id,
                    "ok": True,
                    "kind": "unsupported",
                    "reason": f"pytest unavailable: {exc}",
                }
            self.backend = "unittest"
        return {"v": 1, "id": req_id, "ok": True, "kind": "init", "backend": self.backend}

    def handle_set_files(self, msg: dict) -> dict:
        req_id = msg.get("id", 0)
        files = list(msg.get("files") or [])
        keys = set(self.finder.set_files(files))
        _evict_modules(self.target_keys | keys)
        self.target_keys = keys
        self._close_session()
        return {"v": 1, "id": req_id, "ok": True, "kind": "set_files"}

    def _prepare_session(self, extra_args: list[str]):
        pytest = self.pytest_mod
        if pytest is None:
            raise RuntimeError("pytest not initialized")
        from _pytest.config import _prepareconfig  # type: ignore
        from _pytest.main import Session  # type: ignore

        plugin = _MutatorPlugin(self.cwd)
        args = ["-q", "--no-header", "--tb=short", *extra_args]
        config = _prepareconfig(args, [plugin])
        if not config.pluginmanager.is_registered(plugin):
            config.pluginmanager.register(plugin, "ub_mutator_driver")
        session = Session.from_config(config)
        config._do_configure()
        return config, session, plugin

    def _index_items(self) -> None:
        self.items_by_id.clear()
        self.item_order.clear()
        self.item_file_rel.clear()
        if self.session is None:
            return
        for item in self.session.items:
            self.items_by_id[item.nodeid] = item
            self.item_order.append(item.nodeid)
            fspath = getattr(item, "path", None) or getattr(item, "fspath", None)
            if fspath is not None:
                self.item_file_rel[item.nodeid] = _rel_posix(str(fspath), self.cwd)
            else:
                self.item_file_rel[item.nodeid] = item.nodeid.split("::", 1)[0].replace("\\", "/")

    def _baseline_unittest(self, req_id: int, extra_args: list[str]) -> dict:
        plugin = _MutatorPlugin(self.cwd)
        self.plugin = plugin
        self.session_dirty = False
        plugin.reset_baseline()
        builtins.__UB_MUTATOR_ACTIVE__ = 0
        builtins.__UB_MUTATOR_HIT__ = plugin.record_hit
        builtins.__UB_MUTATOR_INFECT__ = plugin.record_infect
        started = time.perf_counter()
        baseline_failed = False
        exit_code = 0
        try:
            start_dir, pattern, top_level = _parse_unittest_discover_args(extra_args, self.cwd)
            loader = unittest.TestLoader()
            suite = loader.discover(start_dir=start_dir, pattern=pattern, top_level_dir=top_level)
            if loader.errors:
                baseline_failed = True
                exit_code = 1
                plugin.failure_parts.extend(str(e) for e in loader.errors)
            discovered = _flatten_unittest_suite(suite)
            for test in discovered:
                if not isinstance(test, unittest.TestCase):
                    continue
                cls = type(test)
                method = test._testMethodName
                src_file = inspect.getsourcefile(cls) or ""
                frel = _rel_posix(src_file, self.cwd) if src_file else ""
                nid = f"{frel}::{cls.__qualname__}.{method}" if frel else test.id()
                self.item_order.append(nid)
                self.item_file_rel[nid] = frel
                self.unittest_specs[nid] = (cls, method)
            if not baseline_failed:
                for nid in self.item_order:
                    cls, method = self.unittest_specs[nid]
                    plugin.current_nodeid = nid
                    plugin.item_hits.setdefault(nid, set())
                    plugin.item_infects.setdefault(nid, set())
                    t0 = time.perf_counter()
                    result = _RecordingResult()
                    unittest.TestSuite([cls(method)]).run(result)
                    plugin.item_durations[nid] = (time.perf_counter() - t0) * 1000.0
                    if result.failed:
                        plugin.item_failed[nid] = True
                        plugin.failure_parts.extend(result.failure_texts)
                if any(plugin.item_failed.values()) or plugin.failure_parts:
                    baseline_failed = True
                    exit_code = 1
        except Exception:
            baseline_failed = True
            exit_code = 1
            plugin.failure_parts.append(traceback.format_exc())
        finally:
            plugin.recording = False
            plugin.current_nodeid = None
            builtins.__UB_MUTATOR_HIT__ = None
            builtins.__UB_MUTATOR_INFECT__ = None
            builtins.__UB_MUTATOR_ACTIVE__ = 0

        items_out = [
            {
                "nodeid": nid,
                "fileRel": self.item_file_rel.get(nid, ""),
                "durationMs": round(plugin.item_durations.get(nid, 0.0), 3),
                "hits": sorted(plugin.item_hits.get(nid, set())),
                "infects": sorted(plugin.item_infects.get(nid, set())),
            }
            for nid in self.item_order
        ]
        duration_ms = round((time.perf_counter() - started) * 1000.0, 3)
        return {
            "v": 1,
            "id": req_id,
            "ok": True,
            "kind": "baseline",
            "backend": "unittest",
            "exitCode": exit_code,
            "durationMs": duration_ms,
            "baselineFailed": baseline_failed,
            "failureTail": _tail_text(plugin.failure_parts),
            "items": items_out,
            "moduleHits": sorted(plugin.module_hits),
            "moduleInfects": sorted(plugin.module_infects),
            "totalTests": len(items_out),
        }

    def handle_baseline(self, msg: dict) -> dict:
        req_id = msg.get("id", 0)
        extra_args = list(msg.get("pytestArgs") or self.pytest_args)
        self._close_session()
        if self.backend == "unittest":
            return self._baseline_unittest(req_id, extra_args)
        if self.pytest_mod is None:
            return {
                "v": 1,
                "id": req_id,
                "ok": True,
                "kind": "unsupported",
                "reason": "pytest not initialized",
            }
        started = time.perf_counter()
        try:
            config, session, plugin = self._prepare_session(extra_args)
        except Exception as exc:
            return {
                "v": 1,
                "id": req_id,
                "ok": True,
                "kind": "unsupported",
                "reason": f"pytest session API unsupported: {exc}",
            }
        self.config = config
        self.session = session
        self.plugin = plugin
        self.session_dirty = False
        plugin.reset_baseline()
        builtins.__UB_MUTATOR_ACTIVE__ = 0
        builtins.__UB_MUTATOR_HIT__ = plugin.record_hit
        builtins.__UB_MUTATOR_INFECT__ = plugin.record_infect
        baseline_failed = False
        exit_code = 0
        try:
            config.hook.pytest_sessionstart(session=session)
            config.hook.pytest_collection(session=session)
            self._index_items()
            if plugin.failure_parts:
                baseline_failed = True
                exit_code = 1
            else:
                for item in list(session.items):
                    item.ihook.pytest_runtest_protocol(item=item, nextitem=None)
                if any(plugin.item_failed.values()) or plugin.failure_parts:
                    baseline_failed = True
                    exit_code = 1
        except Exception:
            baseline_failed = True
            exit_code = 1
            plugin.failure_parts.append(traceback.format_exc())
        finally:
            plugin.recording = False
            plugin.current_nodeid = None
            builtins.__UB_MUTATOR_HIT__ = None
            builtins.__UB_MUTATOR_INFECT__ = None
            builtins.__UB_MUTATOR_ACTIVE__ = 0

        items_out = []
        for item in list(session.items):
            nid = item.nodeid
            items_out.append(
                {
                    "nodeid": nid,
                    "fileRel": self.item_file_rel.get(nid, ""),
                    "durationMs": round(plugin.item_durations.get(nid, 0.0), 3),
                    "hits": sorted(plugin.item_hits.get(nid, set())),
                    "infects": sorted(plugin.item_infects.get(nid, set())),
                }
            )
        duration_ms = round((time.perf_counter() - started) * 1000.0, 3)
        return {
            "v": 1,
            "id": req_id,
            "ok": True,
            "kind": "baseline",
            "backend": "pytest",
            "exitCode": exit_code,
            "durationMs": duration_ms,
            "baselineFailed": baseline_failed,
            "failureTail": _tail_text(plugin.failure_parts),
            "items": items_out,
            "moduleHits": sorted(plugin.module_hits),
            "moduleInfects": sorted(plugin.module_infects),
            "totalTests": len(items_out),
        }

    def _select_nodeids(self, nodeids: list[str] | None) -> list[str]:
        if not nodeids:
            return list(self.item_order)
        if self.backend == "unittest":
            return [nid for nid in nodeids if nid in self.unittest_specs]
        return [nid for nid in nodeids if nid in self.items_by_id]

    def _execute_items(
        self,
        nodeids: list[str],
        active_value,
        timeout_s: float | None,
        disable_failfast: bool,
    ) -> dict:
        if self.plugin is None:
            raise RuntimeError("baseline must be run before run_mutant")
        plugin = self.plugin
        plugin.begin_run()
        builtins.__UB_MUTATOR_ACTIVE__ = active_value
        builtins.__UB_MUTATOR_HIT__ = None
        builtins.__UB_MUTATOR_INFECT__ = None
        started = time.perf_counter()
        deadline = (started + float(timeout_s)) if timeout_s is not None else None
        failing_nodeids: list[str] = []
        failing_files: list[str] = []
        executed = 0
        timed_out = False
        try:
            for nid in nodeids:
                if deadline is not None and time.perf_counter() >= deadline:
                    timed_out = True
                    break
                if self.backend == "unittest":
                    cls, method = self.unittest_specs[nid]
                    result = _RecordingResult()
                    unittest.TestSuite([cls(method)]).run(result)
                    executed += 1
                    failed = result.failed
                    if failed:
                        plugin.failure_parts.extend(result.failure_texts)
                else:
                    item = self.items_by_id[nid]
                    start_idx = len(plugin.run_reports)
                    item.ihook.pytest_runtest_protocol(item=item, nextitem=None)
                    executed += 1
                    item_reports = plugin.run_reports[start_idx:]
                    failed = any(
                        r.failed and getattr(r, "when", "call") in ("setup", "call", "teardown")
                        for r in item_reports
                    )
                if failed:
                    if nid not in failing_nodeids:
                        failing_nodeids.append(nid)
                        frel = self.item_file_rel.get(nid, "")
                        if frel and frel not in failing_files:
                            failing_files.append(frel)
                    if not disable_failfast:
                        break
        finally:
            builtins.__UB_MUTATOR_ACTIVE__ = 0
        duration_ms = round((time.perf_counter() - started) * 1000.0, 3)
        if timed_out:
            outcome = "timeout"
        elif failing_nodeids:
            outcome = "killed"
        else:
            outcome = "survived"
        return {
            "outcome": outcome,
            "durationMs": duration_ms,
            "failingNodeid": failing_nodeids[0] if failing_nodeids else None,
            "failingFileRel": failing_files[0] if failing_files else None,
            "failingNodeids": failing_nodeids,
            "failingFilesRel": failing_files,
            "executed": executed,
            "outputTail": _tail_text(plugin.failure_parts),
        }

    def handle_run_mutant(self, msg: dict) -> dict:
        req_id = msg.get("id", 0)
        active_ids = msg.get("activeIds")
        if isinstance(active_ids, list) and active_ids:
            active_value = int(active_ids[0]) if len(active_ids) == 1 else set(int(x) for x in active_ids)
        else:
            active_value = int(msg.get("activeId") or 0)
        nodeids = self._select_nodeids(msg.get("itemNodeids"))
        timeout_s = msg.get("timeoutS")
        disable_failfast = bool(msg.get("disableFailfast"))
        res = self._execute_items(nodeids, active_value, timeout_s, disable_failfast)
        return {"v": 1, "id": req_id, "ok": True, "kind": "run_mutant", **res}

    def handle_canary(self, msg: dict) -> dict:
        req_id = msg.get("id", 0)
        nodeids = self._select_nodeids(msg.get("itemNodeids"))
        res = self._execute_items(nodeids, 0, msg.get("timeoutS"), False)
        return {
            "v": 1,
            "id": req_id,
            "ok": True,
            "kind": "canary",
            "passed": res["outcome"] == "survived",
            "failingNodeid": res["failingNodeid"],
            "outputTail": res["outputTail"],
            "durationMs": res["durationMs"],
        }

    def handle_close(self, msg: dict) -> dict:
        self._close_session()
        return {"v": 1, "id": msg.get("id", 0), "ok": True, "kind": "close"}


def _dispatch(state: _DriverState, msg: dict) -> tuple[dict, bool]:
    op = msg.get("op")
    if op == "init":
        return state.handle_init(msg), False
    if op == "set_files":
        return state.handle_set_files(msg), False
    if op == "baseline":
        return state.handle_baseline(msg), False
    if op == "run_mutant":
        return state.handle_run_mutant(msg), False
    if op == "canary":
        return state.handle_canary(msg), False
    if op == "close":
        return state.handle_close(msg), True
    return {
        "v": 1,
        "id": msg.get("id", 0),
        "ok": False,
        "kind": "error",
        "reason": f"unknown op: {op}",
    }, False


def main() -> int:
    state = _DriverState()
    for raw in sys.stdin:
        line = raw.strip()
        if not line:
            continue
        req_id = -1
        try:
            msg = json.loads(line)
            req_id = int(msg.get("id", -1))
            reply, should_exit = _dispatch(state, msg)
        except Exception as exc:
            reply = {
                "v": 1,
                "id": req_id,
                "ok": False,
                "kind": "error",
                "reason": str(exc),
                "trace": traceback.format_exc()[-2048:],
            }
            should_exit = False
        _emit(reply)
        if should_exit:
            break
    state._close_session()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
