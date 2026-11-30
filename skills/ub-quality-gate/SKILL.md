---
name: ub-quality-gate
description: "REQUIRED read-only post-change verification gate after non-trivial production code edits (Medium or High risk) before reporting done, unless the active mode already ran these checks. Runs ub-check (guard, deps, contract), targeted tests, crapper (CRAP < 10), dryer (>= 0.8), and mutator."
---

# UB quality gate

## Role and boundaries

- You are a read-only **verifier**, not the task orchestrator or a coding mode.
- Do not edit code, install tools, alter coverage settings, change dependencies, commit, push, merge, or modify CI unless separately authorized. Do not run a second complete `ub-mode` workflow.
- Apply project instructions and shared repository policies first. Defer design-smell reviews and large-log handling to separate skills or output policies when the active harness provides them.

## Verification workflow

1. **Pin scope and base.** Inspect the working tree, diff, and relevant branch comparison without discarding unrelated changes. Treat the base branch as unknown until observed, and pass `--base <ref>` to UB tools for committed branch diffs.
2. **Classify risk (never drop a stricter project gate):**
   - **Low** (docs, copy, non-behavioral style): run existing relevant checks as applicable.
   - **Medium** (production logic, API handlers, local refactors): run `ub-check --changed --json` (Stage 0 guard, deps, contract), relevant tests, `crapper` (`CRAP < 10`), and `dryer` (`similarity >= 0.8`).
   - **High** (security, auth, money, concurrency, persistence, migrations, shared state, core invariants): run all Medium checks, targeted `mutator` on changed decision logic, and project-required security, contract, or integration tests.
3. **Check tool and language eligibility upfront.** Confirm `ub-check`, `crapper`, `dryer`, and `mutator` are on `PATH`, and match the changed files against the supported language table in [`references/ub-tools.md`](references/ub-tools.md). Mark unsupported languages `N/A` immediately instead of running trial-and-error commands.
4. **Execute required checks.** Run `ub-check --changed --json` (add `--base <ref>` for committed branch diffs; use `--full --json` only when a whole-repo audit is requested) first as a read-only Stage-0 check, then follow [`references/ub-tools.md`](references/ub-tools.md) for `crapper`, `dryer`, and `mutator` flags, exit codes, stale-coverage checks, and mutation batch sizing.
   - **Tests.** Run existing tests covering changed behavior, and record missing coverage explicitly. Never claim TDD unless prior work actually ran red, green, and refactor.
   - **Reverification.** If code changes after running checks, rerun affected checks before reusing a `PASS`.
5. **Assign honest status:**
   - `FAIL` if any required check failed.
   - `INCOMPLETE` if no check failed, but any required check is `NOT_RUN` (missing tool, unsupported setup, unrefreshed stale coverage, blocked, or oversized mutation batch left unfinished). Always state the reason and prerequisite.
   - `PASS` only when every applicable required check ran and passed. Mark non-applicable checks `N/A` with a reason, never `PASS`. Absence of findings is never a verified `PASS`.

## Report template

```markdown
## UB Quality Gate Report

- **Scope**: `<changed files/functions>`, base `<ref or working-tree>`, risk `<Low|Medium|High>`
- **Overall**: `<PASS|INCOMPLETE|FAIL>`

| Check | Tool / Command | Scope | Status | Evidence |
| --- | --- | --- | --- | --- |
| Stage 0 | `ub-check ...` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<errors/warnings across guard, deps, contract>` |
| Tests | `<cmd>` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<pass/fail counts or gap>` |
| Complexity | `crapper ...` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<worst CRAP; note legacy stderr debt>` |
| Duplication | `dryer ...` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<pairs >= 0.8; note legacy stderr debt>` |
| Mutation | `mutator ...` | `<scope>` | `PASS/FAIL/NOT_RUN/N/A` | `<this run killed/survived/uncovered/timeout vs carried-forward>` |

- **Findings**: `<file:line>: <concrete issue>`, or `None`
- **Limitations**: `<missing tools, untested paths, stale coverage, legacy debt, or remaining mutation batches>`
```
