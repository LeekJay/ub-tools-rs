#!/usr/bin/env python3
"""Deterministic strict verifier for bouncer, crapper, dryer, and mutator."""

from __future__ import annotations

import argparse
import json
import pathlib
import shutil
import subprocess
import sys

SOURCE_EXTENSIONS: frozenset[str] = frozenset({
    ".clj", ".cljc", ".cljs", ".cljd", ".bb",
    ".java", ".go",
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".vue",
    ".rs", ".py", ".swift",
})
IGNORED_PARTS: frozenset[str] = frozenset({
    ".git", ".metrics", "node_modules", "target", "dist", "build", "out",
    "vendor", "venv", ".venv", "__pycache__", "__tests__", "test", "tests",
    "spec", "specs", "testdata", "coverage",
})


def extract_json(text: str) -> dict | None:
    """Find and decode the first valid tool JSON object in stdout."""
    decoder = json.JSONDecoder()
    idx = text.find("{")
    while idx != -1:
        try:
            obj, _ = decoder.raw_decode(text, idx)
            if isinstance(obj, dict) and "version" in obj and "tool" in obj:
                return obj
            idx = text.find("{", idx + 1)
        except json.JSONDecodeError:
            idx = text.find("{", idx + 1)
    return None


def run_tool(cmd: list[str], cwd: pathlib.Path) -> tuple[int, dict | None, str]:
    """Run a UB CLI command and parse its JSON stdout payload."""
    try:
        proc = subprocess.run(
            cmd,
            cwd=cwd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError as exc:
        return 1, None, str(exc)
    return proc.returncode, extract_json(proc.stdout), proc.stderr.strip()


def is_test_or_ignored_path(rel_path: pathlib.PurePosixPath) -> bool:
    """Return True for test files, declarations, or ignored directories."""
    if any(part in IGNORED_PARTS or part.endswith("Tests") for part in rel_path.parts[:-1]):
        return True
    name = rel_path.name
    if name.endswith(".d.ts") or name in ("conftest.py",):
        return True
    if name.startswith("test_") or "_test." in name or ".test." in name or ".spec." in name:
        return True
    return name.endswith("Tests.swift")


def collect_git_paths(root: pathlib.Path, base: str | None) -> list[str]:
    """Collect changed relative POSIX paths from git status and optional base diff."""
    paths: list[str] = []
    status_proc = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=root, capture_output=True, text=True, encoding="utf-8", errors="replace",
    )
    if status_proc.returncode == 0:
        for line in status_proc.stdout.splitlines():
            if len(line) < 4:
                continue
            raw = line[3:].split(" -> ")[-1].strip().strip('"')
            paths.append(raw.replace("\\", "/"))
    if base:
        diff_proc = subprocess.run(
            ["git", "diff", "--name-only", base],
            cwd=root, capture_output=True, text=True, encoding="utf-8", errors="replace",
        )
        if diff_proc.returncode == 0:
            paths.extend(p.strip().replace("\\", "/") for p in diff_proc.stdout.splitlines() if p.strip())
    return paths


def discover_touched_packages(root: pathlib.Path, base: str | None) -> list[str]:
    """Return sorted unique parent directories of touched production source files."""
    dirs: set[str] = set()
    for raw in collect_git_paths(root, base):
        rel = pathlib.PurePosixPath(raw)
        if rel.suffix.lower() not in SOURCE_EXTENSIONS or is_test_or_ignored_path(rel):
            continue
        if not (root / rel).is_file():
            continue
        parent = rel.parent.as_posix()
        dirs.add("." if parent in ("", ".") else parent)
    return sorted(dirs)


def missing_tool_result(tool: str) -> dict:
    """Return a structured NOT_RUN payload when a CLI binary is missing from PATH."""
    return {"status": "NOT_RUN", "reason": f"`{tool}` not found on PATH"}


def check_bouncer(root: pathlib.Path, args: argparse.Namespace) -> dict:
    """Run bouncer in changed mode and evaluate errors/warnings."""
    if shutil.which("bouncer") is None:
        return missing_tool_result("bouncer")
    cmd = ["bouncer", "--changed", "--json"]
    if args.strict:
        cmd.append("--strict")
    if args.base:
        cmd.extend(["--base", args.base])
    if args.no_cache:
        cmd.append("--no-cache")
    rc, data, err = run_tool(cmd, root)
    summary = (data or {}).get("summary", {})
    errors = summary.get("total_errors")
    warnings = summary.get("total_warnings")
    ok = (
        rc == 0
        and data is not None
        and errors == 0
        and (not args.strict or warnings == 0)
    )
    findings = [
        {
            "file": f.get("file"),
            "line": f.get("line"),
            "severity": f.get("severity"),
            "rule": f.get("rule"),
            "message": f.get("message"),
        }
        for f in (data or {}).get("findings", [])[:10]
    ]
    return {
        "status": "PASS" if ok else "FAIL",
        "rc": rc,
        "errors": errors,
        "warnings": warnings,
        "findings": findings,
        "stderr": err[:240] if not ok and err else "",
    }


def build_crapper_cmd(root: pathlib.Path, args: argparse.Namespace) -> tuple[list[str], str]:
    """Assemble crapper command and effective scope label."""
    cmd = ["crapper", "--no-metrics", "--json", "--threshold", str(args.crap_threshold)]
    if args.no_cache:
        cmd.append("--no-cache")
    if args.reuse_coverage:
        cmd.append("--use-existing-coverage")
    scope = args.crap_scope
    if scope == "changed-functions":
        cmd.append("--changed-functions")
        if args.base:
            cmd.extend(["--base", args.base])
        return cmd, scope
    if scope == "touched-packages":
        pkg_dirs = discover_touched_packages(root, args.base)
        if pkg_dirs:
            cmd.extend(pkg_dirs)
            return cmd, f"touched-packages:{','.join(pkg_dirs)}"
        cmd.append("--changed-functions")
        if args.base:
            cmd.extend(["--base", args.base])
        return cmd, "changed-functions(fallback)"
    return cmd, "full"


def check_crapper(root: pathlib.Path, args: argparse.Namespace) -> dict:
    """Run crapper and verify CRAP scores and coverage freshness."""
    if shutil.which("crapper") is None:
        return missing_tool_result("crapper")
    cmd, effective_scope = build_crapper_cmd(root, args)
    rc, data, err = run_tool(cmd, root)
    stale = "older than" in err.lower()
    summary = (data or {}).get("summary", {})
    worst = summary.get("worst_crap")
    exceeded = summary.get("threshold_exceeded", True)
    if stale:
        status = "INCOMPLETE"
    elif rc == 0 and data is not None and not exceeded and (worst is None or worst <= args.crap_threshold):
        status = "PASS"
    else:
        status = "FAIL"
    over_entries = [
        {
            "file": e.get("file"),
            "line": e.get("line"),
            "name": e.get("name"),
            "crap": e.get("crap"),
            "complexity": e.get("complexity"),
            "coverage": e.get("coverage"),
        }
        for e in (data or {}).get("entries", [])
        if (e.get("crap") or 0) > args.crap_threshold
    ][:10]
    return {
        "status": status,
        "scope": effective_scope,
        "rc": rc,
        "functions": summary.get("functions"),
        "worst_crap": worst,
        "stale_coverage": stale,
        "over_threshold": over_entries,
        "stderr": err[:240] if status != "PASS" and err else "",
    }


def check_dryer(root: pathlib.Path, args: argparse.Namespace) -> dict:
    """Run dryer and fail whenever JSON summary.duplicates > 0."""
    if shutil.which("dryer") is None:
        return missing_tool_result("dryer")
    cmd = ["dryer", "--json", "--threshold", str(args.dry_threshold)]
    if args.dry_scope == "focus-changed":
        cmd.append("--focus-changed")
        if args.base:
            cmd.extend(["--base", args.base])
    else:
        cmd.append("--no-metrics")
    if args.no_cache:
        cmd.append("--no-cache")
    rc, data, err = run_tool(cmd, root)
    summary = (data or {}).get("summary", {})
    dups = summary.get("duplicates")
    ok = rc == 0 and data is not None and dups == 0
    pairs = [
        {
            "score": c.get("score"),
            "left": c.get("left"),
            "right": c.get("right"),
        }
        for c in (data or {}).get("candidates", [])[:10]
    ]
    return {
        "status": "PASS" if ok else "FAIL",
        "scope": args.dry_scope,
        "rc": rc,
        "entries_scanned": summary.get("entries_scanned"),
        "duplicates": dups,
        "candidates": pairs,
        "stderr": err[:240] if not ok and err else "",
    }


def extract_failing_sites(data: dict | None) -> list[dict]:
    """Collect up to 15 surviving, timed-out, or uncovered mutation sites."""
    failing: list[dict] = []
    for site in (data or {}).get("sites", []):
        outcome = str(site.get("outcome", "")).lower()
        if outcome in ("survived", "timeout", "uncovered"):
            failing.append({
                "file": site.get("file"),
                "line": site.get("line"),
                "form_id": site.get("form_id"),
                "description": site.get("description"),
                "outcome": outcome,
            })
            if len(failing) >= 15:
                break
    return failing


def _build_mutator_cmd(args: argparse.Namespace, reused_coverage: bool) -> list[str]:
    """Assemble the targeted mutator CLI command from parsed arguments."""
    cmd = ["mutator", "--json", "--no-metrics"]
    if args.mutate_lines:
        cmd.extend(["--lines", args.mutate_lines])
        if args.mutate_path:
            cmd.append(args.mutate_path)
    else:
        cmd.append("--changed-lines")
        if args.base:
            cmd.extend(["--base", args.base])
    if reused_coverage:
        cmd.append("--use-existing-coverage")
    if args.no_cache:
        cmd.append("--no-cache")
    return cmd


def _mutator_run_passed(rc: int, data: dict | None, summary: dict) -> bool:
    """Return True iff mutator exited 0 with clean baseline and zero bad sites."""
    if rc != 0 or data is None or summary.get("baseline_failed", True):
        return False
    return (
        summary.get("executed_survived", 1) == 0
        and summary.get("executed_timeout", 1) == 0
        and summary.get("uncovered", 1) == 0
    )


def _format_mutator_result(
    rc: int,
    data: dict | None,
    err: str,
    reused_coverage: bool,
) -> dict:
    """Format the mutator gate check payload from subprocess output."""
    summary = (data or {}).get("summary", {})
    ok = _mutator_run_passed(rc, data, summary)
    return {
        "status": "PASS" if ok else "FAIL",
        "rc": rc,
        "reused_coverage": reused_coverage,
        "killed": summary.get("executed_killed"),
        "survived": summary.get("executed_survived"),
        "timeout": summary.get("executed_timeout"),
        "uncovered": summary.get("uncovered"),
        "failing_sites": [] if ok else extract_failing_sites(data),
        "stderr": "" if ok or not err else err[:240],
    }


def check_mutator(root: pathlib.Path, args: argparse.Namespace) -> dict:
    """Run targeted mutator checks when --mutate-changed or --mutate-lines is set."""
    if not args.mutate_changed and not args.mutate_lines:
        return {"status": "NOT_RUN", "reason": "mutation not requested for this run"}
    if shutil.which("mutator") is None:
        return missing_tool_result("mutator")
    crapper_fresh_cov = bool(getattr(args, "_crapper_fresh_cov", False))
    reused_coverage = bool(args.reuse_coverage or crapper_fresh_cov)
    cmd = _build_mutator_cmd(args, reused_coverage)
    rc, data, err = run_tool(cmd, root)
    return _format_mutator_result(rc, data, err, reused_coverage)


def compute_overall(checks: dict[str, dict], mutation_requested: bool) -> str:
    """Compute overall gate verdict from individual check statuses."""
    required = ["bouncer", "crapper", "dryer"] + (["mutator"] if mutation_requested else [])
    statuses = [checks[k]["status"] for k in required]
    if "FAIL" in statuses:
        return "FAIL"
    if "INCOMPLETE" in statuses or "NOT_RUN" in statuses:
        return "INCOMPLETE"
    return "PASS"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments for the strict quality-gate verifier."""
    parser = argparse.ArgumentParser(description="Deterministic strict UB quality gate verifier")
    parser.add_argument("--root", default=".", help="Repository root path")
    parser.add_argument("--base", default=None, help="Git base ref for committed diffs")
    parser.add_argument("--strict", action="store_true", help="Fail on bouncer warnings")
    parser.add_argument(
        "--crap-scope",
        choices=("changed-functions", "touched-packages", "full"),
        default="changed-functions",
        help="Complexity scan scope",
    )
    parser.add_argument("--crap-threshold", type=float, default=10.0, help="Max allowed CRAP score")
    parser.add_argument(
        "--dry-scope",
        choices=("focus-changed", "full"),
        default="focus-changed",
        help="Duplication scan scope",
    )
    parser.add_argument("--dry-threshold", type=float, default=0.8, help="Min duplication similarity")
    parser.add_argument("--mutate-changed", action="store_true", help="Run mutator --changed-lines")
    parser.add_argument("--mutate-lines", default=None, help="Comma-separated line numbers for mutator")
    parser.add_argument("--mutate-path", default=None, help="Target file path when using --mutate-lines")
    parser.add_argument("--reuse-coverage", action="store_true", help="Pass --use-existing-coverage")
    parser.add_argument("--no-cache", action="store_true", help="Bypass UBC1 caches on all tools")
    return parser.parse_args(argv)


def _is_crapper_cov_fresh(crapper_result: dict) -> bool:
    """Return True when crapper produced fresh coverage data in this run."""
    return (
        crapper_result["status"] not in ("NOT_RUN", "INCOMPLETE")
        and not crapper_result.get("stale_coverage")
    )


def _run_checks(root: pathlib.Path, args: argparse.Namespace) -> dict[str, dict]:
    """Execute all four quality-gate checks, propagating fresh crapper coverage."""
    checks = {
        "bouncer": check_bouncer(root, args),
        "crapper": check_crapper(root, args),
        "dryer": check_dryer(root, args),
    }
    setattr(args, "_crapper_fresh_cov", _is_crapper_cov_fresh(checks["crapper"]))
    checks["mutator"] = check_mutator(root, args)
    return checks


def main(argv: list[str] | None = None) -> int:
    """Run all gates, emit JSON summary, and exit 0 only on overall PASS."""
    args = parse_args(argv)
    root = pathlib.Path(args.root).resolve()
    checks = _run_checks(root, args)
    mutation_requested = bool(args.mutate_changed or args.mutate_lines)
    overall = compute_overall(checks, mutation_requested)
    print(json.dumps({"overall": overall, "checks": checks}, indent=2, ensure_ascii=False))
    return 0 if overall == "PASS" else 2


if __name__ == "__main__":
    sys.exit(main())
