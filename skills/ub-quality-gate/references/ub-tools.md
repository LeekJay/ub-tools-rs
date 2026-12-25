# UB tools reference (`bouncer`, `crapper`, `dryer`, `mutator`)

Confirm all tools are on `PATH` (`command -v bouncer crapper dryer mutator` on POSIX or `Get-Command bouncer, crapper, dryer, mutator` on PowerShell) before running. Never invent flags or copy commands from an unrelated language.

## Supported languages

| Tool | Supported extensions / languages | Skipped automatically |
| --- | --- | --- |
| `bouncer` | `.clj .cljc .cljs .bb`, `.java`, `.go`, `.ts .tsx .mts .cts .js .jsx .mjs .cjs`, `.vue`, `.rs`, `.py`, `.swift` | `.d.ts` and build/vendor dirs (includes test files for `guard` and `deps`) |
| `crapper` | `.clj .cljc .cljs .bb`, `.java`, `.go`, `.ts .tsx .mts .cts .js .jsx .mjs .cjs`, `.vue`, `.rs`, `.py`, `.swift` | `.d.ts`, standard test files, and build/vendor dirs |
| `dryer` | `.clj .cljc .cljs .cljd .bb`, `.java`, `.go`, `.ts .tsx .mts .cts`, `.vue`, `.rs`, `.py`, `.swift` (not plain `.js .jsx .mjs .cjs`) | `.d.ts`, standard test files, and build/vendor dirs |
| `mutator` | `.clj .cljc .cljs .bb`, `.java`, `.go`, `.ts .tsx .mts .cts .js .jsx .mjs .cjs`, `.vue`, `.rs`, `.py`, `.swift` | `.d.ts`, test paths, and build/vendor dirs |

If a changed file's language is outside a tool's supported list, record that tool as `N/A` with the reason.

## Strict verifier (`scripts/gate_check.py`)

Use [`scripts/gate_check.py`](../scripts/gate_check.py) to run the strict gate pipeline and get a single JSON verdict (`overall`: `PASS | INCOMPLETE | FAIL`, exit `0` only on `PASS`):

```sh
python "<skill-dir>/scripts/gate_check.py" --strict [--base <ref>] [--crap-scope changed-functions|touched-packages|full] [--dry-scope focus-changed|full] [--mutate-changed] [--mutate-lines <n,n,...> --mutate-path <file>] [--reuse-coverage] [--no-cache]
```

- Automatically handles Go test output (`ok ...` lines printed to `stdout` before JSON `{` in `crapper --json` and `mutator --json`).
- Automatically passes `--use-existing-coverage` (and sets `"reused_coverage": true`) to `mutator` when `crapper` produced fresh coverage in the same run.
- Fails on `bouncer` warnings when `--strict` is set, fails on stale coverage (`older than`), and fails on `dryer` JSON `summary.duplicates > 0`.

## `bouncer` (Boundaries: `guard`, `deps`, `contract`)

```sh
bouncer --changed --json
```

- Add `--base <ref>` for committed branch diffs, `--only guard,deps,contract` to scope directions, `--fail-fast` to exit immediately after `guard` errors, `--strict` to treat warnings as exit `2`, or `--no-cache` to bypass `UBC1` caches.
- Run `bouncer --full --json` when a whole-repo audit is requested.
- Run `bouncer init-layers` once to generate a starter `.ub-layers.json` boundary config.
- **Exit codes.** `0` passed (or warnings only without `--strict`), `1` usage, git, or configuration error, `2` blocking error (or warning under `--strict`).

## `crapper` (CRAP complexity, default target `< 10`)

```sh
crapper --changed-functions --no-metrics --json --threshold 10
```

- Add `--base <ref>` for committed branch diffs.
- Use `--use-existing-coverage` only when up-to-date coverage is already on disk. If `crapper` prints `[crapper] WARN: coverage report is older than ...` on `stderr`, refresh coverage before claiming a verified `PASS`, or record stale coverage in **Limitations** as `INCOMPLETE`.
- Use `--no-coverage` only if complexity-only scoring is explicitly accepted. It skips on-disk LCOV reports, sets coverage and CRAP to `N/A`, and disables `--threshold` enforcement (exits `0` with `WARN`, never a verified CRAP `PASS`; use `--use-existing-coverage` to reuse existing coverage without rerunning tests, and never combine the two flags).
- `--changed-functions` implies `--no-metrics` and prints untouched over-threshold legacy counts on `stderr`. To clear touched-package legacy debt, pass the touched package directories (`crapper --no-metrics --json --threshold 10 <dirs...>`) or omit `--changed-functions` for whole-repo audits.
- **Exit codes.** `0` within threshold (or no `--threshold` / no coverage), `1` usage, git, or I/O error, `2` worst CRAP exceeded `--threshold` (threshold breach, not a crash).

## `dryer` (structural duplication, default target `< 0.8`)

```sh
dryer --focus-changed --json --threshold 0.8
```

- Add `--base <ref>` for committed branch diffs. Pass `-s <source-root>` or path arguments when targeting a specific source root so duplicates against unchanged code are still detected.
- `--focus-changed` implies `--no-metrics`, reports only pairs overlapping changed lines (plus all forms in new files), skips untouched legacy-only pairing, and prints the skipped untouched-form count on `stderr`.
- **Exit `0` does not mean zero duplicates.** Always inspect JSON `summary.duplicates` and `candidates`. Genuine clones must be extracted; intentional decoupled pairs require an explicit structural rationale in the report.
- **Exit codes.** `0` report written (always inspect JSON), `1` usage error, `2` unknown format.

## `mutator` (Targeted decision logic)

1. **Read-only site scan.**
   ```sh
   mutator --scan --changed-lines --json
   ```
   Add `--base <ref>` for committed branch diffs. Fall back to `--changed` or explicit paths for full files.
2. **Filter to decision logic.** Exclude logging, telemetry, formatting, and non-decision boilerplate. Keep changed branches (guards, conditions, retries, state transitions).
3. **Estimate runtime before launching.** Compute `selected_sites * single_run_seconds / workers`. If sites exceed a ~2 to 3 minute batch, split into sequential `--lines` batches or report remaining untested lines as `NOT_RUN` / `INCOMPLETE`. Never drop changed branches or narrow `--test-command` past required assertions just to produce a fast `PASS`.
4. **Run targeted mutations.**
   ```sh
   mutator --lines <n,n,...> --json --no-metrics
   ```
   - Targeted runs (`--changed`, `--changed-lines`, `--lines`, or explicit paths) invoke scoped coverage automatically, and external `UBC1` killer caching (`mutator-killers`, disabled by `--no-cache` or `--mutate-all`) skips already-killed sites when form digest, runner fingerprint, and killer spec / package test-tree stamps still match without touching `.metrics/`.
   - Vitest and `vp test` repos use zero-overlay in-memory Mutant Schemata with side-effect-safe infection probing, disjoint conflict-graph packing (up to 16 sites per batch), multi-file `ImportGraph` batch probing, and canary auto-fallback (opt out with `--no-schemata`, `--no-persistent-runner`, or `UB_TOOLS_NO_PERSISTENT_RUNNER=1`).
   - Python repos use a single-process persistent in-memory driver supporting both `pytest` (preferred, `-x`) and stdlib `unittest` fallback; Rust repos use compile-once Mutant Schemata with a warm external `CARGO_TARGET_DIR`, error-span site pruning, and `UB_TOOLS_RUST_BUILD_JOBS` build concurrency capping (default `min(2, cores/2).max(1)`).
   - For other slow runners, pass `--test-command "<scoped unit test cmd>"`. Set `--timeout <seconds>` to cap hanging mutants.
   - Keep `--no-metrics` when verification must leave `.metrics/mutate/` clean. Full runs without `--no-metrics` write `.metrics/mutate/*.edn` with incremental mid-run checkpoints. Live progress streams on `stderr`.
   - Report killed, survived, uncovered, timed-out, and equivalent/unsupported mutants distinctly, and separate `this run` (`executed_killed` / `executed_survived`) from `carried-forward` snapshot outcomes.
- **Exit codes.** `0` every executed mutant killed (or nothing to run), `1` usage error, `2` baseline tests failed, `3` at least one mutant survived.
