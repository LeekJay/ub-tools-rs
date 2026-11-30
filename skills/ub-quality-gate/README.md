[Back to ub-tools-rs](../../README.md)

# ub-quality-gate

Read-only evidence-based verification skill for scoped code changes, backed by the pure Rust `ub-tools-rs` CLIs.

![Skill /ub-quality-gate](https://img.shields.io/badge/skill-%2Fub--quality--gate-2ea44f?style=flat-square)
![License 0BSD](https://img.shields.io/badge/license-0BSD-blue?style=flat-square)

Acts strictly as an objective verifier (never modifying code, installing tools, committing, or running a second full coding workflow).

## Verification Workflow

* Classifies change risk (Low, Medium, or High) from the working tree, diff, or branch comparison.
* Checks `PATH` availability and the supported language matrix in [`references/ub-tools.md`](references/ub-tools.md) upfront, marking unsupported languages `N/A`.
* Runs `ub-check` Stage-0 checks (`guard`, `deps`, `contract`), relevant tests, CRAP complexity (`crapper`), structural duplication (`dryer`), and targeted mutation checks (`mutator`) matched to the repository's setup.
* Formats findings in a fixed Markdown report template with `PASS`, `FAIL`, `NOT_RUN`, or `N/A` per gate so missing coverage or unrun checks never pass silently.

## Read-Only CLI Flags

CLI flags, supported language extensions, exit codes, stale-coverage rules, and mutation batch sizing live in [`references/ub-tools.md`](references/ub-tools.md) so `SKILL.md` loads them on demand.

| Gate | Tool | Configured Read-Only Flags in `references/ub-tools.md` |
| --- | --- | --- |
| Stage 0 | [`ub-check`](../../crates/ub-check) | `--changed --json` (optional `--base <ref>`, `--only`, `--fail-fast`, `--strict`, `--no-cache`; use `--full --json` for whole-repo audits and `init-layers` for `.ub-layers.json`) |
| Complexity | [`crapper`](../../crates/crapper) | `--changed-functions --no-metrics --json --threshold 10` (implies `--no-metrics`, optional `--base <ref>`, prints untouched legacy debt and stale-coverage warnings on `stderr`) |
| Duplication | [`dryer`](../../crates/dryer) | `--focus-changed --json --threshold 0.8` across the relevant source root (implies `--no-metrics`, optional `--base <ref>`, focuses output on pairs overlapping changed lines) |
| Mutation sites | [`mutator`](../../crates/mutator) | `--scan --changed-lines --json` first to filter out non-decision lines, then `--lines`, `--json`, and `--no-metrics` (automatic Vitest / `vp test` persistent runner unless `--no-persistent-runner`, scoped `--test-command`, `--timeout <seconds>`, and `this run` vs. `carried-forward` verdicts) |

## Installation

Copy the full `skills/ub-quality-gate` directory (both `SKILL.md` and [`references/ub-tools.md`](references/ub-tools.md)) into your agent's skills directory (for example `~/.claude/skills/ub-quality-gate/`, `~/.codex/skills/ub-quality-gate/`, `~/.cursor/skills/ub-quality-gate/`, `~/.gemini/skills/ub-quality-gate/`, or `~/.grok/skills/ub-quality-gate/`), then invoke `/ub-quality-gate` or let the agent trigger it automatically.

```sh
cp -r skills/ub-quality-gate ~/.claude/skills/
```

```powershell
Copy-Item -Recurse skills\ub-quality-gate "$HOME\.claude\skills\"
```

## License

Licensed under `0BSD` in [../../LICENSE](../../LICENSE).
