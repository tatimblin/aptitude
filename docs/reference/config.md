# `.aptitude.yaml`

One optional file at the repo root configures all three commands. aptitude looks for
`.aptitude.yaml` in the current directory, then in each parent, and uses the first one it
finds (`aptitude run --config <file>` names one). With none, the built-in defaults apply
([`default.aptitude.yaml`](../../default.aptitude.yaml), embedded in the binary).

Every key is optional. A missing key takes its default; unknown keys are ignored. A key with
an invalid value fails every command that reads the config, with the same error.

```yaml
# Test discovery (aptitude run)
test_pattern: "*.aptitude.{yaml,yml}"
recursive: true
exclude: [target, node_modules, .git]
# root: tests                      # where discovery starts

# Agent options for every test: CLI flags > test file > these
defaults:
  permission_mode: acceptEdits
  allowed_tools: ["Bash(make *)"]
  disallowed_tools: [WebFetch]
  model: sonnet
  agent_args: ["--setting-sources", "project"]
  mcp: allow                       # default: isolated

ledger: true                       # write and reuse .aptitude/runs.jsonl

run:
  max_runs: 60
  max_tokens: 5000000              # off unless set
  default_tokens_per_run: { test: 50000, trigger: 8000 }
  cache_ttl: 5m                    # 5m | 1h | default

prune:   { runs: 3 }
trigger: { runs: 3, max_turns: 1, reuse: true, prompts: "tests/{skill}/triggers.yaml",
           confirm_runs: 2, min_should: 0.8, max_should_not: 0.2, siblings: true }
stats:   { min_gap: 0.5, min_runs: 3, max_p: 0.2, last: 10 }

# Lint
extends: [aptitude:facts]
rules:
  duplicate: warning
  budget: { always_loaded: 2000 }

# What counts as steering (lint, profile, run --changed)
steering: { include: [], exclude: [], chars_per_token: 4.0 }
```

## Test discovery

| Key | Default | Meaning |
|---|---|---|
| `test_pattern` | `*.aptitude.{yaml,yml}` | Glob for test files. `run -p` overrides it. |
| `root` | none | Directory discovery starts from. `run -r` overrides it. |
| `recursive` | `true` | Scan directories recursively. `run --no-recursive` turns it off. |
| `exclude` | `[target, node_modules, .git]` | Directories skipped by discovery and by workspace snapshots. |

## `defaults:`

Agent options applied to every test. The precedence is CLI flags, then the test file, then
`defaults:`. Scalars and lists from a higher layer replace the lower one; `agent_args` are
appended (config, then test, then CLI).

| Key | Meaning |
|---|---|
| `permission_mode` | Claude Code permission mode, e.g. `acceptEdits`. |
| `allowed_tools` | Tools allowed without prompting, e.g. `"Bash(make *)"`. |
| `disallowed_tools` | Tools the agent may not use. |
| `model` | Model name or id. |
| `agent_args` | Extra arguments for the agent CLI. |
| `mcp` | `isolated` (default): your claude.ai connectors and user MCP servers stay out of runs (`--strict-mcp-config`; the workspace's `.mcp.json` still loads). `allow`: they load. Claude only. |

Kiro accepts only `model` and `agent_args`. See
[run options and precedence](yaml-api.md#run-options-and-precedence).

## `ledger`

`true` by default: every agent run appends a line to `.aptitude/runs.jsonl` at the project
root, and `--without`, `--stats`, trigger reuse and the plan's estimates read it. `false`
turns recording and reuse off. When aptitude creates `.aptitude/`, it writes a `.gitignore`
containing `*` there, so the ledger is not committed unless you choose to. See
[run ledger](yaml-api.md#run-ledger-and-discrimination).

## `run:`

| Key | Default | Meaning |
|---|---|---|
| `max_runs` | 60 | Most new agent runs one `aptitude run` may start, across tests, trigger prompts and `--without` arms. Over it, `run` prints the plan, runs nothing and exits 2. `--max-runs` overrides it. `trigger.max_runs` is read as an old name for it. |
| `max_tokens` | off | The same cap on the plan's estimated weighted tokens. |
| `default_tokens_per_run` | `{ test: 50000, trigger: 8000 }` | The estimate for a test or trigger prompt with no ledger history. |
| `cache_ttl` | `5m` | Prompt cache TTL for agent runs: `5m`, `1h`, or `default` (set nothing; Claude Code's own default). |

## `prune:`

| Key | Default | Meaning |
|---|---|---|
| `runs` | 3 | Runs per arm for `run --without` when `--runs` is not given. |

## `trigger:`

Settings for trigger files (`tests/<skill>/triggers.yaml`).

| Key | Default | Meaning |
|---|---|---|
| `runs` | 3 | Runs per prompt unless `--runs` is given. |
| `max_turns` | 1 | Agent turns per run. A skill fires on the first call or not at all. |
| `reuse` | `true` | Reuse ledger runs of an unchanged prompt (same skill, siblings, prompt text, model and Claude Code version). |
| `prompts` | `tests/{skill}/triggers.yaml` | Where each skill's prompts file lives, relative to `.aptitude.yaml`. |
| `confirm_runs` | 2 | Extra runs for a prompt whose first runs disagree with its expectation; 0 turns this off. |
| `min_should` | 0.8 | A should-trigger rate below this fails the run. |
| `max_should_not` | 0.2 | A should-not-trigger rate above this fails the run. |
| `siblings` | `true` | Install the repo's other skills next to the one under test, so competition between skills shows up. |
| `max_runs` | 60 | Old name for `run.max_runs`; `run.max_runs` wins when both are set. |

## `stats:`

Thresholds for the labels `run --stats` and `run --without` print.

| Key | Default | Meaning |
|---|---|---|
| `min_gap` | 0.5 | Smallest as-is vs without-context pass-rate difference labeled `discriminates`. |
| `min_runs` | 3 | Fewest runs per arm for a measured label. |
| `max_p` | 0.2 | A gap of a single run counts only when its two-sided Fisher exact p is at most this. |
| `last` | 10 | The as-is pass rate (and the `FLAKY` mark) covers this many latest runs. |

`min_gap` and `max_p` must be between 0 and 1.

## Lint: `extends:` and `rules:`

| Key | Default | Meaning |
|---|---|---|
| `extends` | `[aptitude:facts]` | Presets and rule files, in order. Setting it replaces the default, so list `aptitude:facts` yourself to keep the built-in rules. |
| `rules` | `{}` | Per-rule overrides: `off`, a severity (`error`, `warning`, `info`), or a map with `severity` and the rule's parameters. Also where your own rules are defined. |

Rule files in `.aptitude/rules/*.yaml` load too. Details and examples: [rules.md](rules.md).

## `steering:`

| Key | Default | Meaning |
|---|---|---|
| `include` | `[]` | Extra repo-relative globs to treat as steering, besides the built-in locations (CLAUDE.md, `.claude/rules/**`, skills, AGENTS.md, settings). |
| `exclude` | `[]` | Globs to drop even when a built-in location matches. |
| `chars_per_token` | 4.0 | Characters per token for the token estimates in `lint` and `profile`. |
