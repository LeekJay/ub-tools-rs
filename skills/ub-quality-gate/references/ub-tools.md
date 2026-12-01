# UB tools reference (`ub-check`, `crapper`, `dryer`, `mutator`)

Confirm all tools are on `PATH` (`command -v ub-check crapper dryer mutator` on POSIX or `Get-Command ub-check, crapper, dryer, mutator` on PowerShell) before running. Never invent flags or copy commands from an unrelated language.

## Supported languages

| Tool | Supported extensions / languages | Skipped automatically |
| --- | --- | --- |
| `ub-check` | `.clj .cljc .cljs .bb`, `.java`, `.go`, `.ts .tsx .mts .cts .js .jsx .mjs .cjs`, `.vue`, `.rs`, `.py`, `.swift` | `.d.ts` and build/vendor dirs (includes test files for `guard` and `deps`) |
| `crapper` | `.clj .cljc .cljs .bb`, `.java`, `.go`, `.ts .tsx .mts .cts .js .jsx .mjs .cjs`, `.vue`, `.rs`, `.py`, `.swift` | `.d.ts`, standard test files, and build/vendor dirs |
| `dryer` | `.clj .cljc .cljs .cljd .bb`, `.java`, `.go`, `.ts .tsx .mts .cts`, `.vue`, `.rs`, `.py`, `.swift` (not plain `.js .jsx .mjs .cjs`) | `.d.ts`, standard test files, and build/vendor dirs |
| `mutator` | `.clj .cljc .cljs .bb`, `.java`, `.go`, `.ts .tsx .mts .cts .js .jsx .mjs .cjs`, `.vue`, `.rs`, `.py`, `.swift` | `.d.ts`, test paths, and build/vendor dirs |

If a changed file's language is outside a tool's supported list, record that tool as `N/A` with the reason.

## `ub-check` (Stage-0 `guard`, `deps`, `contract`)

```sh
ub-check --changed --json
```

- Add `--base <ref>` for committed branch diffs, `--only guard,deps,contract` to scope directions, `--fail-fast` to exit immediately after `guard` errors, `--strict` to treat warnings as exit `2`, or `--no-cache` to bypass `UBC1` caches.
- Run `ub-check --full --json` when a whole-repo audit is requested.
- Run `ub-check init-layers` once to generate a starter `.ub-layers.json` boundary config.
- **Exit codes.** `0` passed (or warnings only without `--strict`), `1` usage, git, or configuration error, `2` blocking error (or warning under `--strict`).

## `crapper` (CRAP complexity, default target `< 10`)

```sh
crapper --changed-functions --no-metrics --json --threshold 10
```

- Add `--base <ref>` for committed branch diffs.
- Use `--use-existing-coverage` only when up-to-date coverage is already on disk. If `crapper` prints `[crapper] WARN: coverage report is older than ...` on `stderr`, refresh coverage before claiming a verified `PASS`, or record stale coverage in **Limitations** as `INCOMPLETE`.
- Use `--no-coverage` only if complexity-only scoring is explicitly accepted. It skips on-disk LCOV reports, sets coverage and CRAP to `N/A`, and disables `--threshold` enforcement (exits `0` with `WARN`, never a verified CRAP `PASS`; use `--use-existing-coverage` to reuse existing coverage without rerunning tests, and never combine the two flags).
- `--changed-functions` implies `--no-metrics` and prints untouched over-threshold legacy counts on `stderr`. Record those in **Limitations** without failing unrelated scoped changes.
- Fall back to `--changed` or explicit paths only when whole-file complexity is requested.
- **Exit codes.** `0` within threshold (or no `--threshold` / no coverage), `1` usage, git, or I/O error, `2` worst CRAP exceeded `--threshold` (threshold breach, not a crash).

## `dryer` (structural duplication, default target `< 0.8`)

```sh
dryer --focus-changed --json --threshold 0.8
```

- Add `--base <ref>` for committed branch diffs. Pass `-s <source-root>` or path arguments when targeting a specific source root so duplicates against unchanged code are still detected.
- `--focus-changed` implies `--no-metrics`, reports only pairs overlapping changed lines (plus all forms in new files), skips untouched legacy-only pairing, and prints the skipped untouched-form count on `stderr`.
- Inspect potential intentional duplication before recommending abstraction.
- **Exit codes.** `0` report written (always inspect JSON; exit `0` does not mean zero duplicates), `1` usage error, `2` unknown format.

## `mutator` (High-risk changed decision logic only)

1. **Read-only site scan.**
   ```sh
   mutator --scan --changed-lines --json
   ```
   Add `--base <ref>` for committed branch diffs. Fall back to `--changed` or explicit paths for full files.
2. **Filter to decision logic.** Exclude logging, telemetry, formatting, and non-decision boilerplate. Keep only high-risk changed branches (guards, conditions, retries, state transitions).
3. **Estimate runtime before launching.** Compute `selected_sites * single_run_seconds / workers`. If high-risk sites exceed a ~2 to 3 minute batch, split into sequential `--lines` batches or report remaining untested high-risk lines as `NOT_RUN` / `INCOMPLETE`. Never drop high-risk changed branches or narrow `--test-command` past required assertions just to produce a fast `PASS`.
4. **Run targeted mutations.**
   ```sh
   mutator --lines <n,n,...> --json --no-metrics
   ```
   - Vitest and `vp test` repos automatically scope related tests via the import graph, inject `--bail=1` and single-worker mode, and reuse persistent per-worker Vitest runners (opt out with `--no-persistent-runner` or `UB_TOOLS_NO_PERSISTENT_RUNNER=1`).
   - For other slow runners, pass `--test-command "<scoped unit test cmd>"`. Set `--timeout <seconds>` to cap hanging mutants.
   - Keep `--no-metrics` when verification must leave `.metrics/mutate/` clean. Full runs without `--no-metrics` write `.metrics/mutate/*.edn` with incremental mid-run checkpoints. Live progress streams on `stderr`.
   - Report killed, survived, uncovered, timed-out, and equivalent/unsupported mutants distinctly, and separate `this run` (`executed_killed` / `executed_survived`) from `carried-forward` snapshot outcomes. Do not claim all surviving mutants are defects.
- **Exit codes.** `0` every executed mutant killed (or nothing to run), `1` usage error, `2` baseline tests failed, `3` at least one mutant survived.
