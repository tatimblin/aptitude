# CLI reference

Every command and flag, from `aptitude <command> --help` at 0.8.0. The help text is the
source of truth; this page groups it and links to the details.

```
aptitude lint     [OPTIONS] [PATHS]...         Is my steering broken? Static, no agent runs.
aptitude run      [OPTIONS] [PATH]...          Does my steering work? Runs the agent.
aptitude profile  [OPTIONS] [PATH]             What does my steering cost, and what does the agent use?
aptitude analyze  [OPTIONS] <TEST> <SESSION>   Assert on an existing session log (no agent run).
aptitude log      [OPTIONS] <PROMPT>           Run a prompt and print the tool calls (no assertions).
aptitude agents                                Which agents are installed.
aptitude --version
```

## Common recipes

```bash
aptitude lint [paths] [--base <ref>] [--json]          # static checks on CLAUDE.md, rules, skills
aptitude lint --install-hook [--user]                  # Claude sees new findings in files it edits
aptitude lint --rule needs-approval                    # commands your steering prescribes that Claude Code always stops to ask about
aptitude run [PATH]...                                 # tests and trigger files (default: .)
aptitude run tests/x -p '*.aptitude.yaml'              # only the tests; name tests/x/triggers.yaml for only triggers
aptitude run --without-context                         # the same tests with their steering removed
aptitude run --without CLAUDE.md:12 [--runs N]         # does removing one item change the results?
aptitude run --changed[=<ref>]                         # only what covers steering changed since <ref>
aptitude run --stats [--by context]                    # per steering version: pass, calls, denials, tokens
aptitude run ... --list-tests                          # the plan: runs, reused runs, est. tokens
aptitude profile [path]                                # findings from your logs, then sources, load mode, cost
aptitude profile --pprof profile.pb.gz                 # flame graph: skill › file › heading › item
aptitude profile --pprof p.pb.gz --pprof-base main     # + static profiles at main and now, for -diff_base
aptitude profile --installed                           # + this repo's skills used in other projects
aptitude analyze <test.yaml> <session.jsonl>           # assert on an existing session log
aptitude log "<prompt>" [-w DIR] [--model M]           # just print the tool calls
aptitude agents                                        # which agents are installed
```

CI: `aptitude lint --base main && aptitude run --changed`.

## `aptitude lint`

| Flag | Meaning |
|---|---|
| `[PATHS]...` | Steering files or directories to lint (default: the whole repo). |
| `--json` | Print the result as JSON. |
| `--max-warnings <N>` | Exit non-zero when there are more than N warnings. |
| `--rule <RULE>` | Only run these rules (repeatable). |
| `--base <REF>` | Compare with the steering at this commit. Enables the diff rules (`section-removed`, `moved-to-reference`, `steps-reordered`) and shows only findings the base does not have. The base is extracted to a temp dir; the working tree is not touched. |
| `--all` | With `--base`: show every finding, not only the new ones. |
| `--install-hook` | Add a Claude Code PostToolUse hook that runs `aptitude lint --hook` on steering writes, to the project's `.claude/settings.json` (or the user's with `--user`). |
| `--uninstall-hook` | Remove that hook. |
| `--user` | With `--install-hook` / `--uninstall-hook`: use `~/.claude/settings.json`. |
| `--hook` | Hook mode: read a PostToolUse payload on stdin and lint the written file. The installed hook calls this; you don't. |

Exit code: 1 when there is any error, or more warnings than `--max-warnings`; else 0. With
`--base`, only the findings shown count. Rules and configuration: [rules.md](rules.md).

## `aptitude run`

`[PATH]...` takes test files (`*.aptitude.yaml`), trigger files (`triggers.yaml`) or
directories (default: the current directory).

**Test selection**

| Flag | Meaning |
|---|---|
| `-p, --pattern <PATTERN>` | Test file pattern (overrides config). Trigger files are skipped when set. |
| `-r, --root <ROOT>` | Root directory for test discovery (overrides config). |
| `--no-recursive` | Don't scan directories recursively. |
| `-c, --config <CONFIG>` | Config file (default: auto-discover `.aptitude.yaml`). |
| `--changed [<REF>]` | Only the tests and trigger files covering steering changed since REF (default: the merge-base with `origin/HEAD`, `main` or `master`). Committed, staged, unstaged and untracked changes count. |
| `--list-tests` | Print the plan (new runs, reused runs, estimated tokens and their basis) and stop. |
| `--max-runs <N>` | Most new agent runs this invocation may start (default `run.max_runs`, 60). Over it, print the plan, run nothing and exit 2. |

**Steering variants**

| Flag | Meaning |
|---|---|
| `--without-context` | Remove or replace the tests' `context:` paths in the workspace before running. Needs a fixture. |
| `--without <ITEM>` | Measure one steering item (`path:line` or item id): run as-is, without context and without the item, and compare per assertion. With no PATH, the tests that cover the item. |
| `--runs <N>` | Runs per test (default 1; `prune.runs` with `--without`; `trigger.runs` for trigger files). With `--without`, ledger runs of the same steering count toward N. |
| `--stats` | Run nothing. Print the as-is runs per steering version (pass, calls, denials, API calls, tokens) and each assertion's discrimination (as-is vs `--without-context`), from the run ledger. |
| `--by <test\|context>` | With `--stats`: one table per test (default), or per group of tests sharing a context hash, their runs pooled. |

**Agent options** (override the test file, which overrides `defaults:` in `.aptitude.yaml`)

| Flag | Meaning |
|---|---|
| `-a, --agent <AGENT>` | `claude` (default) or `kiro`. |
| `-m, --model <MODEL>` | Model for the agent. |
| `--permission-mode <MODE>` | Agent permission mode, e.g. `acceptEdits`. |
| `--allowed-tools <T>` | Tools the agent may use without prompting (comma-separated or repeatable). |
| `--disallowed-tools <T>` | Tools the agent may not use (comma-separated or repeatable). |
| `--agent-arg <ARG>` | Extra raw argument for the agent CLI (repeatable; appended). |
| `-w, --workdir <DIR>` | Working directory for the agent when the test has no fixture. |
| `--fixture <DIR>` | Fixture to copy into the temp workdir (overrides the test's `fixture:`). |
| `--keep-workdir` | Keep the temp workdir after the run. |

**Output**

| Flag | Meaning |
|---|---|
| `-v, --verbose` | Show tool calls as they happen. |
| `--json` | Print the result as JSON and nothing else. |

Exit code: 0 when every assertion and trigger threshold passes, 1 when one fails, 2 when the
plan is over `run.max_runs` or `run.max_tokens` (nothing runs). What each mode prints:
[GUIDE.md](../../GUIDE.md); the test format and the `--json` report:
[yaml-api.md](yaml-api.md).

## `aptitude profile`

`[PATH]` is the repo root (default: the enclosing git repo, else the current directory).

| Flag | Meaning |
|---|---|
| `--sessions <GLOB>` | Read these session files instead of the repo's Claude Code project dirs. |
| `--runs` | Only aptitude runs (from the ledger, or the fallback scan). |
| `--since <DURATION>` | Only logs modified within this long (`14d`, `12h`, `2w`). |
| `--files` | List every steering file (path, kind, load, tokens, items, and use when measured) after the findings. |
| `--json` | Print the summary as JSON (with `--annotate`, the annotation). |
| `--installed` | Also scan other projects' session logs for invocations of this repo's skills (installed or symlinked). Counts only; no prompt text is kept or printed. |
| `--show-projects` | With `--installed`: name the projects. |
| `--pprof <FILE>` | Also write a pprof profile (gzipped protobuf): skill › file › headings › item. Open with `go tool pprof -http=: FILE` from the repo root. |
| `--pprof-base <REF>` | With `--pprof`: also write the static profile at REF (`<stem>.base.pb.gz`) and of the working tree (`<stem>.static.pb.gz`), for `go tool pprof -diff_base`. |
| `--pprof-split <LABEL>` | With `--pprof`: also write one profile per value of a session label (`origin`, `test`, `arm`, `model`, `steering_hash`, or a `--label` key). |
| `--label <KEY=VALUE>` | With `--pprof`: a string label on every sample (repeatable), to tell profiles apart once merged. Keys aptitude sets itself are refused. |
| `--annotate[=<FORMAT>]` | Annotate the steering diff since `--base` with the dispatches and tool calls on each line, before and after. `text` (default), `md` or `svg`. |
| `--base <REF>` | With `--annotate`: the ref the steering changed from. |
| `--base-sessions <GLOB>` | With `--annotate`: sessions that ran on the `--base` steering (the "before" column). |

Details, tables, sample types and labels: [profile.md](profile.md).

## `aptitude analyze`

```
aptitude analyze [-a <AGENT>] <TEST> <SESSION>
```

Evaluates a test's assertions against an existing session log, without running the agent.
`<SESSION>` is a session JSONL path or a session id (looked up under `~/.claude/projects`).
`-a, --agent` names the agent that produced the log, for tool-name mapping. There is no
before/after snapshot, so `file_changed` / `file_unchanged` report "unavailable". It prints
the run evidence too.

## `aptitude log`

```
aptitude log [-w <DIR>] [-a <AGENT>] [-m <MODEL>] <PROMPT>
```

Runs the agent with a prompt and prints its tool calls. No assertions, no fixture copy: it
runs in `-w` (or the current directory).

## `aptitude agents`

Lists the registered agents (claude, then kiro) and whether each is installed.
