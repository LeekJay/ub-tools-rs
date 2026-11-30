---
name: ub-mode
description: Follow the reduced principles (First Make it Work, Then Make it Right, Follow Practice) paired with crapper, dryer, and mutator.
disable-model-invocation: true
---

# ub-mode

Every time you are asked to make a change follow:
* First Make it Work.
* Then Make it Right.
* Follow Practice.

# First Make it Work

## Laziness Protocol

* One decision lives in one place.
* Ship the smallest edit that solves the problem.

## Foundational Thinking

* Get the data shape right before you write the logic.
* Do first whatever helps every later phase.
* If a concurrent writer would matter, do not share state.

## TDD

* Write the failing test before you change the code.
* See it fail for the reason you expect.
* Make the smallest change that makes it pass.
* If an honest test is impractical, do not write a bad one.

## Redesign From First Principles

* Do not bolt a new requirement onto the old design.
* Ask what you would have built if it had been there from the start, think that through, and deliver it in pieces.

## Attack the Premise

* When two fixes that share one premise fail the same gate, write that premise in one sentence and count which actors hold the imbalance.
* Remove the assignment.
* Do not start another fix until you have done that.

## Subtract Before You Add

* Take complexity out before you add anything.

## Outcome-Oriented Execution

* Aim at the end state you can check.
* A break in the middle is allowed when you planned it and can undo it.

## Build the Lever

* If the work is not obvious at a glance, build the tool that does it.
* Do one unit by hand, then make the tool match that unit.

## Architecture

### Model the Domain

* Put the domain in a structure that makes the illegal states impossible.
* Maintain a glossary of domain terms.
* If the code is already clear and local, leave it.

### Boundary Discipline

* Check the data where it enters.
* Inside, trust it.
* Keep the business logic in a pure function.

### Type System Discipline

* Make the illegal value impossible to write.
* Parse outside data once, where it comes in.
* Do not silence the compiler.

### Make Operations Idempotent

* Running it twice, or running it after a crash halfway through, ends in the same state.

### Separate Before Serializing Shared State

* If they do not need the same mutable thing, give each its own.
* If they do, allow one writer, and enforce that in the structure.

# Then Make it Right

## Fix Root Causes

* Reproduce it.
* Fix the cause.
* A guard that only hides the crash is not a fix.

## Sequence work into verifiable units

* Finish one small unit and check it.
* Then start the next.

## Test Behavior, Not Implementation

* The test calls the code the way its user does and checks the result that user would see.
* If the test would still pass when every function returned nothing, throw it out.

## UB Check (Stage 0)

* Run `ub-check --changed --json` (add `--base <ref>` for committed diffs, or `--only guard --fail-fast` right after an edit round) to block empty error handlers, suppressions, skipped/assertionless/weakened tests, layer violations, new dependency cycles, and breaking local contracts.
* Run `ub-check --full --json` for a whole-repo audit across all three directions (`guard`, `deps`, `contract`).
* Run `ub-check init-layers` once to generate a starter `.ub-layers.json` boundary config when enforcing module layers.

## Crapper

* Run `crapper --changed-functions --json --threshold 10` (add `--base <ref>` for committed branch diffs; implies `--no-metrics` and notes untouched legacy debt on `stderr`). Fall back to `--changed` or target paths for whole-file scans.
* Refresh coverage if `crapper` warns on `stderr` that coverage reports are older than the analyzed sources.
* Reduce each function under CRAP 10 by splitting it, testing it, or both.
* Consider whether case statements are worth reducing.

## Dryer

* Run `dryer --focus-changed --threshold 0.8 --json` across the target source root (add `--base <ref>` for committed branch diffs; implies `--no-metrics` and focuses output on changed lines). Omit `--focus-changed` for full-repo audits.
* Eliminate unintended duplication that ranks 0.8 or above.

## Mutator

* Scan touched sites first with `mutator --scan --changed-lines --json` (add `--base <ref>` for committed diffs). Exclude logging, telemetry, formatting, and non-decision boilerplate.
* Run `mutator --lines <n,n,...> --json` targeting only changed branch and decision logic. Add `--no-metrics` for read-only intermediate checks.
* Vitest and `vp test` repos automatically scope related tests via the import graph, inject `--bail=1` and single-worker mode, and reuse persistent Vitest workers (opt out with `--no-persistent-runner`). For other slow runners, pass `--test-command` scoped to the matching unit test file, and set `--timeout <seconds>` to cap runaway mutants.
* If high-risk sites exceed a ~2 to 3 minute batch (`selected_sites * single_run_seconds / workers`), split them into sequential `--lines` batches instead of skipping risky branches or weakening assertions.
* Cover the uncovered.
* Kill the survivors.
* Delete dead code.

## Refactoring

* Pin what the code does.
* Change the structure.
* Prove the behavior did not change.

# Practice

## Keep a Log

* Keep a log of every action you take and the reason you took it.
* Report that log upon completion.

## Guard the Context Window

* Keep the main thread small.
* Send the bulk elsewhere, and keep the summary.

## Worktree Cleanup

* Find what is safe to remove, confirm nothing still in use needs it, then reclaim the disk.
* Uncommitted work waits for a decision.

## Commit and Push

* Commit often, in small ordered commits.
* Each commit says why, what changed, and how you proved it.
* Push to the main line at the end.
