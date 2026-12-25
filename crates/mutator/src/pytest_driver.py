"""Single-process persistent in-memory pytest/unittest Mutant Schemata driver.

Reads newline-delimited JSON commands from stdin and writes sentinel-prefixed
JSON responses on the original stdout stream while redirecting test stdout to
stderr so IPC framing is never corrupted.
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


def _configure_utf8_streams() -> None:
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        reconf = getattr(stream, "reconfigure", None)
        if not callable(reconf):
            continue
        try:
            reconf(encoding="utf-8", errors="replace")
        except (OSError, ValueError) as exc:
            sys.stderr.write(f"[mutator-py] stream reconfigure skipped: {exc}\n")


_configure_utf8_streams()
_REAL_STDOUT = sys.stdout
sys.stdout = sys.stderr


def _norm_key(path: str) -> str:
    return os.path.normcase(os.path.realpath(path))


def _rel_posix(path: str, cwd: str) -> str:
    try:
        return os.path.relpath(os.path.realpath(path), os.path.realpath(cwd)).replace("\\", "/")
    except ValueError:
        return path.replace("\\", "/")


def _emit(payload: dict) -> None:
    _REAL_STDOUT.write(SENTINEL + json.dumps(payload, separators=(",", ":")) + "\n")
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
        exec(compile(self.source, self.origin, "exec"), module.__dict__)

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

    def _delegate_find_spec(self, fullname: str, path, target):
        self._in_find = True
        try:
            return importlib.machinery.PathFinder.find_spec(fullname, path, target)
        finally:
            self._in_find = False

    def _wrap_spec(self, fullname: str, spec, source: str):
        is_pkg = spec.submodule_search_locations is not None
        loader = _InMemoryLoader(fullname, spec.origin, source, is_pkg)
        new_spec = importlib.util.spec_from_loader(
            fullname, loader, origin=spec.origin, is_package=is_pkg
        )
        if new_spec is None:
            return None
        new_spec.has_location = True
        if is_pkg:
            new_spec.submodule_search_locations = spec.submodule_search_locations
        return new_spec

    def find_spec(self, fullname: str, path=None, target=None):
        if self._in_find or not self.sources:
            return None
        spec = self._delegate_find_spec(fullname, path, target)
        if spec is None or not spec.origin:
            return None
        source = self.sources.get(_norm_key(spec.origin))
        return self._wrap_spec(fullname, spec, source) if source is not None else None


def _evict_modules(keys: set[str]) -> None:
    if not keys:
        return
    stale = [
        name
        for name, mod in list(sys.modules.items())
        if (mod_file := getattr(mod, "__file__", None)) and _norm_key(mod_file) in keys
    ]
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

    def _reset_run_fields(self, recording: bool) -> None:
        self.recording = recording
        self.current_nodeid = None
        self.failure_parts.clear()
        self.run_reports.clear()

    def reset_baseline(self) -> None:
        for bucket in (
            self.item_hits,
            self.item_infects,
            self.item_durations,
            self.item_failed,
            self.module_hits,
            self.module_infects,
        ):
            bucket.clear()
        self._reset_run_fields(True)

    def begin_run(self) -> None:
        self._reset_run_fields(False)

    def _record_event(self, site_id: int, mod_set: set[int], item_map: dict[str, set[int]]) -> None:
        if not self.recording:
            return
        if self.current_nodeid is None:
            mod_set.add(site_id)
        else:
            item_map.setdefault(self.current_nodeid, set()).add(site_id)

    def record_hit(self, site_id: int) -> None:
        self._record_event(site_id, self.module_hits, self.item_hits)

    def record_infect(self, site_id: int) -> None:
        self._record_event(site_id, self.module_infects, self.item_infects)

    def _activate_item(self, item, ensure_buckets: bool = False) -> None:
        if not self.recording:
            return
        self.current_nodeid = item.nodeid
        if ensure_buckets:
            self.item_hits.setdefault(item.nodeid, set())
            self.item_infects.setdefault(item.nodeid, set())

    def pytest_runtest_setup(self, item) -> None:
        self._activate_item(item, ensure_buckets=True)

    def pytest_runtest_call(self, item) -> None:
        self._activate_item(item)

    def pytest_runtest_teardown(self, item, nextitem=None) -> None:
        self._activate_item(item)

    def pytest_runtest_logreport(self, report) -> None:
        self.run_reports.append(report)
        if report.failed:
            self.failure_parts.append(_report_text(report))
        if not self.recording:
            return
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


_DISCOVER_FLAGS = {
    "-s": "start",
    "--start-directory": "start",
    "-p": "pattern",
    "--pattern": "pattern",
    "-t": "top",
    "--top-level-directory": "top",
}


def _resolve_dir(path: str | None, cwd: str) -> str | None:
    if path is None:
        return None
    return path if os.path.isabs(path) else os.path.join(cwd, path)


def _parse_unittest_discover_args(args: list[str], cwd: str) -> tuple[str, str, str | None]:
    tokens = args[1:] if args and args[0] == "discover" else list(args)
    values: dict[str, str | None] = {"start": cwd, "pattern": "test*.py", "top": None}
    idx = 0
    while idx < len(tokens):
        key = _DISCOVER_FLAGS.get(tokens[idx])
        if key is not None and idx + 1 < len(tokens):
            values[key] = tokens[idx + 1]
            idx += 2
        else:
            idx += 1
    start_dir = _resolve_dir(values["start"], cwd) or cwd
    return start_dir, values["pattern"] or "test*.py", _resolve_dir(values["top"], cwd)


def _flatten_unittest_suite(suite) -> list:
    items = []
    for entry in suite:
        items.extend(_flatten_unittest_suite(entry) if isinstance(entry, unittest.TestSuite) else [entry])
    return items


def _resolve_item_file_rel(item, cwd: str) -> str:
    fspath = getattr(item, "path", None) or getattr(item, "fspath", None)
    if fspath is not None:
        return _rel_posix(str(fspath), cwd)
    return item.nodeid.split("::", 1)[0].replace("\\", "/")


def _unsupported_reply(req_id: int, reason: str) -> dict:
    return {"v": 1, "id": req_id, "ok": True, "kind": "unsupported", "reason": reason}


def _clear_probe_globals() -> None:
    builtins.__UB_MUTATOR_HIT__ = None
    builtins.__UB_MUTATOR_INFECT__ = None
    builtins.__UB_MUTATOR_ACTIVE__ = 0


def _install_probe_globals(plugin: _MutatorPlugin) -> None:
    builtins.__UB_MUTATOR_ACTIVE__ = 0
    builtins.__UB_MUTATOR_HIT__ = plugin.record_hit
    builtins.__UB_MUTATOR_INFECT__ = plugin.record_infect


def _classify_run_outcome(timed_out: bool, failing_nodeids: list[str]) -> str:
    if timed_out:
        return "timeout"
    return "killed" if failing_nodeids else "survived"


def _resolve_active_value(msg: dict):
    active_ids = msg.get("activeIds")
    if isinstance(active_ids, list) and active_ids:
        return int(active_ids[0]) if len(active_ids) == 1 else {int(x) for x in active_ids}
    return int(msg.get("activeId") or 0)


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
            except Exception as exc:
                sys.stderr.write(f"[mutator-py] session close error: {exc}\n")
        self.config = None
        self.session = None
        self.plugin = None
        self.items_by_id.clear()
        self.item_order.clear()
        self.item_file_rel.clear()
        self.unittest_specs.clear()

    def _apply_files(self, files: list[dict]) -> None:
        keys = set(self.finder.set_files(files))
        _evict_modules(self.target_keys | keys)
        self.target_keys = keys
        self._close_session()

    def _select_backend(self, req_id: int) -> dict | None:
        self.pytest_mod = None
        self.backend = None
        if self.runner_mode == "unittest":
            self.backend = "unittest"
            return None
        try:
            self.pytest_mod = importlib.import_module("pytest")
            self.backend = "pytest"
            return None
        except Exception as exc:
            if self.runner_mode == "pytest":
                return _unsupported_reply(req_id, f"pytest unavailable: {exc}")
            self.backend = "unittest"
            return None

    def handle_init(self, msg: dict) -> dict:
        req_id = msg.get("id", 0)
        self.cwd = msg.get("cwd") or os.getcwd()
        self.pytest_args = list(msg.get("pytestArgs") or [])
        self.runner_mode = str(msg.get("runner") or "auto")
        if os.path.isdir(self.cwd):
            os.chdir(self.cwd)
        self._ensure_sys_path()
        self._ensure_finder_installed()
        self._apply_files(list(msg.get("files") or []))
        unsupported = self._select_backend(req_id)
        if unsupported is not None:
            return unsupported
        return {"v": 1, "id": req_id, "ok": True, "kind": "init", "backend": self.backend}

    def handle_set_files(self, msg: dict) -> dict:
        self._apply_files(list(msg.get("files") or []))
        return {"v": 1, "id": msg.get("id", 0), "ok": True, "kind": "set_files"}

    def _prepare_session(self, extra_args: list[str]):
        if self.pytest_mod is None:
            raise RuntimeError("pytest not initialized")
        prepareconfig = getattr(importlib.import_module("_pytest.config"), "_prepareconfig")
        session_cls = getattr(importlib.import_module("_pytest.main"), "Session")
        plugin = _MutatorPlugin(self.cwd)
        config = prepareconfig(["-q", "--no-header", "--tb=short", *extra_args], [plugin])
        if not config.pluginmanager.is_registered(plugin):
            config.pluginmanager.register(plugin, "ub_mutator_driver")
        session = session_cls.from_config(config)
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
            self.item_file_rel[item.nodeid] = _resolve_item_file_rel(item, self.cwd)

    def _register_unittest_items(self, extra_args: list[str], plugin: _MutatorPlugin) -> bool:
        start_dir, pattern, top_level = _parse_unittest_discover_args(extra_args, self.cwd)
        loader = unittest.TestLoader()
        suite = loader.discover(start_dir=start_dir, pattern=pattern, top_level_dir=top_level)
        if loader.errors:
            plugin.failure_parts.extend(str(e) for e in loader.errors)
            return True
        for test in _flatten_unittest_suite(suite):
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
        return False

    def _run_unittest_baseline_items(self, plugin: _MutatorPlugin) -> None:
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

    def _build_baseline_reply(
        self,
        req_id: int,
        backend: str,
        started: float,
        plugin: _MutatorPlugin,
        failed: bool,
    ) -> dict:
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
        return {
            "v": 1,
            "id": req_id,
            "ok": True,
            "kind": "baseline",
            "backend": backend,
            "exitCode": 1 if failed else 0,
            "durationMs": round((time.perf_counter() - started) * 1000.0, 3),
            "baselineFailed": failed,
            "failureTail": _tail_text(plugin.failure_parts),
            "items": items_out,
            "moduleHits": sorted(plugin.module_hits),
            "moduleInfects": sorted(plugin.module_infects),
            "totalTests": len(items_out),
        }

    def _finish_baseline(self, plugin: _MutatorPlugin) -> bool:
        plugin.recording = False
        plugin.current_nodeid = None
        _clear_probe_globals()
        return any(plugin.item_failed.values()) or bool(plugin.failure_parts)

    def _baseline_unittest(self, req_id: int, extra_args: list[str]) -> dict:
        plugin = _MutatorPlugin(self.cwd)
        self.plugin = plugin
        plugin.reset_baseline()
        _install_probe_globals(plugin)
        started = time.perf_counter()
        try:
            load_failed = self._register_unittest_items(extra_args, plugin)
            if not load_failed:
                self._run_unittest_baseline_items(plugin)
        except Exception:
            plugin.failure_parts.append(traceback.format_exc())
        finally:
            failed = self._finish_baseline(plugin)
        return self._build_baseline_reply(req_id, "unittest", started, plugin, failed)

    def _run_pytest_baseline(self, config, session, plugin: _MutatorPlugin) -> None:
        config.hook.pytest_sessionstart(session=session)
        config.hook.pytest_collection(session=session)
        self._index_items()
        if plugin.failure_parts:
            return
        for item in list(session.items):
            item.ihook.pytest_runtest_protocol(item=item, nextitem=None)

    def handle_baseline(self, msg: dict) -> dict:
        req_id = msg.get("id", 0)
        extra_args = list(msg.get("pytestArgs") or self.pytest_args)
        self._close_session()
        if self.backend == "unittest":
            return self._baseline_unittest(req_id, extra_args)
        if self.pytest_mod is None:
            return _unsupported_reply(req_id, "pytest not initialized")
        started = time.perf_counter()
        try:
            config, session, plugin = self._prepare_session(extra_args)
        except Exception as exc:
            return _unsupported_reply(req_id, f"pytest session API unsupported: {exc}")
        self.config, self.session, self.plugin = config, session, plugin
        plugin.reset_baseline()
        _install_probe_globals(plugin)
        try:
            self._run_pytest_baseline(config, session, plugin)
        except Exception:
            plugin.failure_parts.append(traceback.format_exc())
        finally:
            failed = self._finish_baseline(plugin)
        return self._build_baseline_reply(req_id, "pytest", started, plugin, failed)

    def _select_nodeids(self, nodeids: list[str] | None) -> list[str]:
        if not nodeids:
            return list(self.item_order)
        registry = self.unittest_specs if self.backend == "unittest" else self.items_by_id
        return [nid for nid in nodeids if nid in registry]

    def _run_single_item(self, nid: str, plugin: _MutatorPlugin) -> bool:
        if self.backend == "unittest":
            cls, method = self.unittest_specs[nid]
            result = _RecordingResult()
            unittest.TestSuite([cls(method)]).run(result)
            if result.failed:
                plugin.failure_parts.extend(result.failure_texts)
            return result.failed
        item = self.items_by_id[nid]
        start_idx = len(plugin.run_reports)
        item.ihook.pytest_runtest_protocol(item=item, nextitem=None)
        return any(
            r.failed and getattr(r, "when", "call") in ("setup", "call", "teardown")
            for r in plugin.run_reports[start_idx:]
        )

    def _record_item_failure(
        self, nid: str, failing_nodeids: list[str], failing_files: list[str]
    ) -> None:
        if nid in failing_nodeids:
            return
        failing_nodeids.append(nid)
        frel = self.item_file_rel.get(nid, "")
        if frel and frel not in failing_files:
            failing_files.append(frel)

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
        _clear_probe_globals()
        builtins.__UB_MUTATOR_ACTIVE__ = active_value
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
                failed = self._run_single_item(nid, plugin)
                executed += 1
                if failed:
                    self._record_item_failure(nid, failing_nodeids, failing_files)
                    if not disable_failfast:
                        break
        finally:
            builtins.__UB_MUTATOR_ACTIVE__ = 0
        return {
            "outcome": _classify_run_outcome(timed_out, failing_nodeids),
            "durationMs": round((time.perf_counter() - started) * 1000.0, 3),
            "failingNodeid": failing_nodeids[0] if failing_nodeids else None,
            "failingFileRel": failing_files[0] if failing_files else None,
            "failingNodeids": failing_nodeids,
            "failingFilesRel": failing_files,
            "executed": executed,
            "outputTail": _tail_text(plugin.failure_parts),
        }

    def handle_run_mutant(self, msg: dict) -> dict:
        nodeids = self._select_nodeids(msg.get("itemNodeids"))
        res = self._execute_items(
            nodeids,
            _resolve_active_value(msg),
            msg.get("timeoutS"),
            bool(msg.get("disableFailfast")),
        )
        return {"v": 1, "id": msg.get("id", 0), "ok": True, "kind": "run_mutant", **res}

    def handle_canary(self, msg: dict) -> dict:
        nodeids = self._select_nodeids(msg.get("itemNodeids"))
        res = self._execute_items(nodeids, 0, msg.get("timeoutS"), False)
        return {
            "v": 1,
            "id": msg.get("id", 0),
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


_DISPATCH_OPS = {
    "init": (_DriverState.handle_init, False),
    "set_files": (_DriverState.handle_set_files, False),
    "baseline": (_DriverState.handle_baseline, False),
    "run_mutant": (_DriverState.handle_run_mutant, False),
    "canary": (_DriverState.handle_canary, False),
    "close": (_DriverState.handle_close, True),
}


def _dispatch(state: _DriverState, msg: dict) -> tuple[dict, bool]:
    entry = _DISPATCH_OPS.get(msg.get("op"))
    if entry is None:
        return {
            "v": 1,
            "id": msg.get("id", 0),
            "ok": False,
            "kind": "error",
            "reason": f"unknown op: {msg.get('op')}",
        }, False
    handler, should_exit = entry
    return handler(state, msg), should_exit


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
