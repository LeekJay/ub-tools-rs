<div align="center">

# ub-tools-rs

Parity-verified pure Rust rewrites (`#![forbid(unsafe_code)]`) of Uncle Bob's quality-gate CLIs with incremental caching, structured JSON output, and multi-agent safeguards.

![Rust Edition 2024](https://img.shields.io/badge/Rust-Edition_2024-dea584?style=flat-square&logo=rust&logoColor=white)
![Unsafe Forbidden](https://img.shields.io/badge/unsafe-forbidden-2ea44f?style=flat-square)
![Tests 211 Passing](https://img.shields.io/badge/tests-211_passing-2ea44f?style=flat-square)
![License 0BSD and MIT](https://img.shields.io/badge/license-0BSD_%2F_MIT-0969da?style=flat-square)

[Quick Start](#quick-start) · [Workspace](#workspace) · [Agent Skills](#agent-skills) · [Safeguards](#safeguards) · [Benchmarks](#benchmarks) · [Configuration](#configuration)

</div>

```mermaid
flowchart LR
    Agent["AI Agents or Terminal"] --> Skills["skills/ub-mode, skills/ub-quality-gate, and skills/ub-close"]
    Skills --> Tools["bouncer, crapper, dryer, and mutator"]
    Agent --> Tools
    Tools --> Runtime["ub-runtime (priority, caps, locks, UBC1 cache)"]
    Runtime --> Outputs["Text reports, v1 JSON stdout, or .metrics/*.edn"]
```

## Quick Start

Requires Rust with edition `2024` support. Build and test the full workspace cleanly without a Python runtime.

```sh
cargo test --workspace
cargo build --release --workspace
```

Compiled binaries land under `target/release/` (`bouncer`, `crapper`, `dryer`, `mutator`), or you can install them into Cargo's bin directory.

```sh
cargo install --path crates/bouncer
cargo install --path crates/crapper
cargo install --path crates/dryer
cargo install --path crates/mutator
```

Run read-only scoped checks from any project root with structured JSON output.

```sh
bouncer --changed --json
bouncer --full --json
bouncer init-layers
crapper --no-metrics --json --changed-functions
dryer --focus-changed --json --threshold 0.8
mutator --scan --changed-lines --json
```

## Workspace

| Crate | Scope and Languages | Output Artifacts | Upstream and PR |
| --- | --- | --- | --- |
| [`crates/bouncer`](crates/bouncer) | Boundaries quality gate (`guard`, `deps`, `contract`) with incremental (`--changed`) and full (`--full`) modes across 8 languages, plus `init-layers` | Text report, `v1` JSON, `.ub-layers.json` | Native workspace crate |
| [`crates/crapper`](crates/crapper) | Cyclomatic complexity and coverage across 8 languages (Clojure, Java, Go, TypeScript/JS, Vue SFC, Rust, Python, Swift) | `.metrics/crap.edn`, text report, `v1` JSON | [unclebob/crapper](https://github.com/unclebob/crapper) ([PR #50](https://github.com/unclebob/crapper/pull/50)) |
| [`crates/dryer`](crates/dryer) | Structural code duplication via normalized AST fingerprints across the same 8 languages | `.metrics/dry.edn`, text, EDN, `v1` JSON | [unclebob/dryer](https://github.com/unclebob/dryer) ([PR #31](https://github.com/unclebob/dryer/pull/31)) |
| [`crates/mutator`](crates/mutator) | Coverage-guided mutation testing across 8 languages (Clojure, Java, Go, TypeScript/JS, Vue SFC, Rust, Python, Swift), links `crapper_lib` | `.metrics/mutate/*.edn`, text, `--scan` / mutate `v1` JSON | [unclebob/mutator](https://github.com/unclebob/mutator) ([PR #47](https://github.com/unclebob/mutator/pull/47)) |
| [`crates/ub-runtime`](crates/ub-runtime) | Shared OS priority, thread/worker caps, global scan throttle, kernel file locks, atomic writes, and `UBC1` cache codec | Shared runtime library | Internal shared crate |

Companion upstream skill repo [unclebob/ub-mode](https://github.com/unclebob/ub-mode) serves as the base for [`skills/ub-mode/`](skills/ub-mode/README.md).

## Agent Skills

Bundled skills under `skills/` preconfigure AI coding agents to pass `--json`, `--changed`, and read-only `--no-metrics` flags automatically.

| Skill | Purpose | Default CLI Flags | License |
| --- | --- | --- | --- |
| [`skills/ub-mode/`](skills/ub-mode/README.md) | Manual incremental coding discipline (`/ub-mode`, `disable-model-invocation: true`) across `bouncer`, `crapper`, `dryer`, and `mutator` | `bouncer --changed --json`, `crapper --changed-functions --json --threshold 10`, `dryer --focus-changed`, `mutator --scan --changed-lines --json`, `--no-metrics` | MIT ([LICENSE](skills/ub-mode/LICENSE)) |
| [`skills/ub-quality-gate/`](skills/ub-quality-gate/README.md) | Model-invoked read-only quality verification after scoped code changes (CLI reference in [`references/ub-tools.md`](skills/ub-quality-gate/references/ub-tools.md)) | `gate_check.py --strict`, `bouncer --changed --json`, `crapper --changed-functions --no-metrics --json --threshold 10`, `dryer --focus-changed --threshold 0.8`, `mutator --scan --changed-lines --no-metrics --json` | 0BSD ([LICENSE](LICENSE)) |
| [`skills/ub-close/`](skills/ub-close/README.md) | User-invoked (`/ub-close`, `disable-model-invocation: true`) fix-until-green closure loop backed by [`gate_check.py`](skills/ub-quality-gate/scripts/gate_check.py) | `gate_check.py --strict --crap-scope touched-packages --mutate-changed` | 0BSD ([LICENSE](LICENSE)) |

Install the skills into your agent's skills directory (for example `~/.claude/skills/`, `~/.codex/skills/`, `~/.cursor/skills/`, `~/.gemini/skills/`, or `~/.grok/skills/`).

```sh
cp -r skills/ub-mode skills/ub-quality-gate skills/ub-close ~/.claude/skills/
```

```powershell
Copy-Item -Recurse skills\ub-mode, skills\ub-quality-gate, skills\ub-close "$HOME\.claude\skills\"
```

## Safeguards

> [!TIP]
> All three CLIs initialize `ub-runtime` automatically so concurrent multi-agent tool calls keep host editors responsive and prevent `.metrics/` corruption.

* **Lowered OS priority** runs processes at `Below Normal` on Windows by default (`UB_TOOLS_PRIORITY`), and spawned test or coverage subprocesses inherit that priority.
* **Bounded CPU pools** cap `rayon` threads at `min(6, cores/2)` (at least `1`) and `mutator` workers at `min(2, cores/4)` on Windows or `min(4, cores/4)` elsewhere (at least `1`).
* **Cross-process scan slots** limit concurrent `crapper`, `dryer`, and `mutator --scan` runs to `2` global slots via OS locks under `ub-tools-locks/` in the system temp directory.
* **Repository kernel locks and atomic `.edn` writes** serialize per-repo coverage runs, mutation runs, and `.metrics/mutate/*.edn` updates while staging writes in unique sibling temp files with Windows sharing retries.
* **Report-only mode** via `--no-metrics` (or `UB_TOOLS_NO_METRICS`) prints `crapper`, `dryer`, and `mutator` reports and preserves exit codes without writing `.metrics/`. Also implied automatically by `crapper --changed-functions` and `dryer --focus-changed`.

### Incremental caching and JSON output

* **Per-repository `UBC1` caches** store parsed AST complexity records in `crapper`, compact 128-bit truncated SHA-256 subtree fingerprint hashes in `dryer`, and discovered mutation sites in `mutator`, placed outside repositories under the cache directory.
* **Stamps, small-diff bypass, and zero-write warm hits** invalidate per file via `(mtime_ns, size)` plus nearest `go.mod`, `Cargo.toml`, and `Package.swift` manifest stamps in `crapper` and `mutator`; warm runs with zero misses skip rewriting cache files, small `git` diff runs (`<= 32` files) bypass `UBC1` cache loading/rewriting in `crapper` and `mutator`, and `dryer --focus-changed` skips rewriting warm caches on small deltas (`<= 32` misses) while keeping exact stdout parity.
* **Bypass, diff scoping, and JSON** support `--no-cache` (or `UB_TOOLS_NO_CACHE=1`), stream `[mutator] START`, `[done/total]`, and `[mutator] DONE` progress plus unified `[crapper]`, `[dryer]`, and `[mutator]` `stderr` status verdicts (separating `this run` vs. `carried-forward` outcomes in `mutator`), support parallel `git` diff scoping (`crapper --changed-functions`, `dryer --focus-changed`, `mutator --changed-lines`, all with optional `--base <ref>`), and emit versioned `v1` JSON on `stdout` via `--json` with matching exit codes.

### Core Rust optimizations

* Parallel `git` status/diff discovery in `ub-runtime`, plus parallel file discovery, parsing, and AST extraction via `rayon` with pruned directory traversal (`SKIP_DIRS`, `lcov-report`).
* Prefix-filtered Jaccard similarity in `dryer` with compact integer token interning, frequency ordering, length-ratio bounds, two-pointer early-exit intersection, and focused pair matching in `--focus-changed` without pairing untouched legacy forms.
* Zero-regex LCOV parsing with basename buckets, language-scoped bundle loading, `lcov-report` HTML skipping, and indexed `O(1)` exact path lookup with lazy `OnceLock` fallback in `crapper`, plus `RwLock` + `NormalizedIndex` coverage caching, single-pass `.metrics/mutate/*.edn` history indexing, skipped SHA-256 form hashing without prior history, persistent `UBC1` alias-aware JS/TS/Vue `ImportGraphCache` with tiered depth escalation (`depth <= 2` default, `--full-graph` for unbounded depth), scoped coverage (`crapper::runners::run_coverage_scoped`), `UB_TOOLS_RUST_BUILD_JOBS` build concurrency caps (defaulting to `min(2, cores/2).max(1)` for `cargo` coverage and mutation runs), external content-addressed `mutator-killers` `UBC1` cache (skipping unchanged killed sites without touching `.metrics/`), zero-overlay in-memory Vitest / Vite+ (`vp test`) Mutant Schemata (`isolate: false` + state guard + canary auto-fallback, side-effect-safe baseline infection probing, disjoint conflict-graph packing up to 16 sites per batch, `ImportGraph` multi-file batch probing, `--isolate`, `--no-schemata`, `--no-persistent-runner`, `--timeout <seconds>` with 1.5x baseline safety guard), single-process persistent in-memory Python Mutant Schemata (`pytest` preferred with `-x`, stdlib `unittest` fallback), compile-once Rust Mutant Schemata (warm external `CARGO_TARGET_DIR`, error-span site pruning, direct test binary execution), baseline hit-probe per-test routing, cross-file persistent worker reuse, and incremental `.metrics/mutate/*.edn` checkpointing in `mutator`.

## Benchmarks

### Cold vs. warm incremental cache

Measured on a 3,559-file static TypeScript monorepo snapshot with warm OS page cache (median of 3 runs per mode, `UB_TOOLS_CACHE_DIR` in an isolated temp directory, 100% byte-for-byte text parity across all modes).

| Workload | `--no-cache` | Cold cache | Warm cache | Speedup vs. uncached | Cache size |
| --- | ---: | ---: | ---: | ---: | ---: |
| `crapper` full `src` (`--no-coverage --no-metrics`, 12,861 fns) | 903.0 ms | 1,046.1 ms | 171.9 ms | 5.25x | 1.61 MB |
| `dryer` full `src` (`--threshold 0.8 --no-metrics`, 4,397 dups) | 1,923.2 ms | 4,488.8 ms | 248.3 ms | 7.75x | 15.00 MB |
| `mutator --scan` full `src` (`--no-coverage`, 66,259 sites) | 1,862.4 ms | 2,040.1 ms | 306.4 ms | 6.08x | 16.07 MB |

### `bouncer` on `ub-tools-rs` (106 source files, median of 3 runs)

Measured on this repository with an isolated temporary `UB_TOOLS_CACHE_DIR` (`--changed` evaluated against the 17-file working-tree diff).

| Mode / Command | Median elapsed | Cache behavior |
| --- | ---: | --- |
| `bouncer --changed --only guard --json` | 968 ms | Zero repo walk, zero cache R/W |
| `bouncer --changed --json` | 2,134 ms | Batched `git cat-file --batch` + cached `RepoIndex` |
| `bouncer --full --no-cache --json` | 837 ms | Full AST scan without cache |
| `bouncer --full --json` (cold cache) | 675 ms | Populates `bouncer-guard` + `bouncer-index` `UBC1` caches |
| `bouncer --full --json` (warm cache) | 98 ms | 212 hits / 0 misses, zero cache writes |

Note: `--changed` runs `git` subprocesses under Windows default `UB_TOOLS_PRIORITY=below_normal` (dropping to ~322 ms for `--only guard` under `UB_TOOLS_PRIORITY=normal`), whereas `--full` warm cache skips `git` completely.

### Python baseline vs. Rust CLI

Measured on a static snapshot of a 3,522-file TypeScript monorepo (`src/domain` holds 217 files and 811 functions; full `src` holds 2,097 non-test files and 10,173 functions; coverage comes from 3.5 MB plus 5.4 MB `lcov.info` files alongside ~5,500 HTML files under `lcov-report`). Rust CLI timings include process startup and file output.

| Workload | Python before | Python after (PRs) | Rust CLI (`ub-tools-rs`) |
| --- | ---: | ---: | ---: |
| `crapper` `src/domain` (`--no-coverage`) | 511.2 ms (in-process) | 701.3 ms (in-process) | 119.2 ms |
| `crapper` full `src` (`--no-coverage`) | 25,330.0 ms (in-process) | 6,453.0 ms (in-process) | 1,238.0 ms |
| `crapper` `src/domain` (with coverage) | 4,387.3 ms (in-process) | 1,566.8 ms (in-process) | 850.3 ms |
| `crapper` full `src` (with coverage) | 40,888.2 ms (in-process) | 5,988.6 ms (in-process) | 6,745.6 ms |
| `dryer` `src/domain` (`--threshold 0.8`) | 3,373.0 ms | 1,016.5 ms | 190.1 ms |
| `dryer` full `src` (`--threshold 0.8`) | timed out (>60s earlier) | 12,373.4 ms | 2,108.3 ms |
| `mutator --scan` `src/types` (with coverage) | timed out (>30s) | 1,113.3 ms | 155.2 ms |
| `mutator --scan` `src/domain` (`--no-coverage`) | 5,704.9 ms | 3,206.9 ms | 368.5 ms |
| `mutator --scan` full `src` (with coverage) | not run | not run | 4,519.9 ms |

## Configuration

| Variable | Default | Purpose |
| --- | --- | --- |
| `UB_TOOLS_PRIORITY` | `below_normal` | Process priority (`below_normal`, `low`, `idle`, or `normal`) for CLIs and children |
| `UB_TOOLS_THREADS` | `min(6, cores/2)` | Override `rayon` global thread pool size (falls back to `RAYON_NUM_THREADS` when unset) |
| `UB_TOOLS_MUTATOR_WORKERS` | `min(2, cores/4)` on Windows, `min(4, cores/4)` elsewhere | Override default `mutator` worker count when `--max-workers` is omitted |
| `UB_TOOLS_MAX_CONCURRENT` | `2` | Global scan lock slots across `crapper`, `dryer`, and `mutator --scan` (`0` disables) |
| `UB_TOOLS_NO_METRICS` | unset | Skip writing `.metrics/crap.edn`, `.metrics/dry.edn`, and `.metrics/mutate/*.edn` when set to `1`, `true`, or `yes` |
| `UB_TOOLS_CACHE_DIR` | OS cache dir (`%LOCALAPPDATA%\ub-tools-cache` or `~/.cache/ub-tools-cache`) | Override directory storing per-repository `UBC1` incremental cache files |
| `UB_TOOLS_NO_CACHE` | unset | Disable reading and writing `UBC1` incremental cache files when set to `1`, `true`, or `yes` |
| `UB_TOOLS_NO_PERSISTENT_RUNNER` | unset | Disable persistent Vitest worker reuse (equivalent to `--no-persistent-runner`) when set to `1`, `true`, or `yes` |

## License

The Rust workspace, [`skills/ub-quality-gate/`](skills/ub-quality-gate/README.md), and [`skills/ub-close/`](skills/ub-close/README.md) use the BSD Zero Clause License (`0BSD`) preserving upstream attribution to Robert C. Martin in [LICENSE](LICENSE), while [`skills/ub-mode/`](skills/ub-mode/README.md) preserves its upstream MIT License in [skills/ub-mode/LICENSE](skills/ub-mode/LICENSE).
