# Guide

From nothing to steering tests that gate your pull requests. Each section builds on the one
before; skip what you don't need. Exact flags are in the [CLI reference](docs/reference/cli.md)
and every test key is in the [YAML reference](docs/reference/yaml-api.md).

- [1. Install and check](#1-install-and-check)
- [2. Lint](#2-lint)
- [3. Profile](#3-profile)
- [4. Your first test](#4-your-first-test)
- [5. The A/B check](#5-the-ab-check)
- [6. Measuring one instruction](#6-measuring-one-instruction)
- [7. Does a skill trigger?](#7-does-a-skill-trigger)
- [8. The ledger](#8-the-ledger)
- [9. Cost](#9-cost)
- [10. Isolation](#10-isolation)
- [11. CI](#11-ci)
- [12. Inside Claude Code](#12-inside-claude-code)

## 1. Install and check

```bash
brew tap tatimblin/aptitude && brew install aptitude   # or: cargo install aptitude
aptitude agents
```

`aptitude agents` lists `claude` and `kiro` as `available` or `not found`. `lint` and
`profile` need neither; `run` needs one installed and logged in.

## 2. Lint

```bash
aptitude lint                 # the whole repo
aptitude lint skills/foo      # one skill
aptitude lint --json
```

`lint` reads your steering (CLAUDE.md, `.claude/rules/`, skills, AGENTS.md, settings) and
reports facts: references to files that don't exist, skill files nothing points at, bad skill
frontmatter, environment variables a skill's scripts read but its docs never mention, and
commands Claude Code will always stop to ask about (`needs-approval`). The 12 built-in rules
are facts or thresholds you set. Opinions ("descriptions should start with *Use when*") are
rules you write yourself, in YAML or as scripts. See [lint rules](docs/reference/rules.md).

Turn rules up, down or off in `.aptitude.yaml`:

```yaml
rules:
  duplicate: warning
  orphan-file: off
  budget: { always_loaded: 2000 }     # flag always-loaded steering over 2,000 tokens
```

and silence one finding in place:

```markdown
<!-- aptitude-ignore duplicate: repeated on purpose for the subagent -->
- Never push to main.
```

`lint --base main` compares with the steering at `main`. It adds three rules that only make
sense for a change (`section-removed`, `moved-to-reference`, `steps-reordered`) and shows only
the findings the change introduced (`--all` shows every finding). The exit code counts only
what is shown, so it fits a pull request check.

## 3. Profile

```bash
aptitude profile                      # findings from your sessions, then the tables
aptitude profile --since 14d --files  # recent sessions only; list every steering file
```

`profile` needs no test runs. It reads the session logs Claude Code keeps for the repo
(`~/.claude/projects/<repo path>/`), plus any sessions aptitude ran for it, and reports:

- **failed calls** (denied or errored) and the **permission prompts you approved**, each
  traced to the steering line that prescribed the command, with the reason Claude Code gave;
- the **always-loaded sections that cost the most**, with the command that would measure
  whether each one matters;
- **skill files no invocation opened**;
- tables of every source: how it loads (always, on read, on invoke, ...), its tokens, and how
  often it was listed, invoked or opened.

### Flame graphs

```bash
aptitude profile --pprof profile.pb.gz
go tool pprof -http=: profile.pb.gz       # from the repo root
```

This writes a real pprof profile. The flame graph goes from each skill into its files, their
headings and the lines under them, weighted by tokens. The SAMPLE menu switches to
invocations, opens, loads, tool calls, denials, errors, reads, approved prompts, cache cost,
subagent dispatches, or the measured effect of removing an item. Samples are labeled by
origin, test, arm and model, so `-tagfocus=arm=as_is` keeps one arm.

To compare two versions of your steering, write a profile for each and diff them:

```bash
aptitude profile --pprof p.pb.gz --pprof-base main               # static: main vs working tree
go tool pprof -http=: -diff_base p.base.pb.gz p.static.pb.gz

aptitude profile --runs --pprof p.pb.gz --pprof-split arm        # measured: per test arm
go tool pprof -http=: -diff_base p.arm-without_context.pb.gz p.arm-as_is.pb.gz
```

For sessions run on two checkouts, profile each set with `--sessions '<glob>'` and a
`--label variant=before` / `variant=after`, then diff the two files. In a diff, green is fewer
than the base and red is more. This one is from
[mvanhorn/cli-printing-press#5585](https://github.com/mvanhorn/cli-printing-press/pull/5585),
learning prompts only:

![pprof diff of skill tokens on 15 learning sessions: 102,090 tokens before, 104,400 after (+2%). The Automatic learning section leaves SKILL.md (green) and comes back as references/automatic-learning.md (red).](docs/images/printing-press-learning.png)

The protocol left `SKILL.md` and came back, nearly the same size, as the reference file the
agent read: on these prompts the move costs 2%, and on everyday prompts it saves 51%.

More in [profile](docs/reference/profile.md), including `--installed` (your skills used in
other projects) and `--annotate` (a diff with what the agent did on each changed line).

## 4. Your first test

A test is one YAML file: a prompt, a project for the agent to work in (the fixture), the
steering under test (`context:`), and assertions about what the agent did.

```
tests/release/
  test.aptitude.yaml
  fixture/            # a small project; the agent gets a fresh temp copy of it
    CLAUDE.md
    Makefile
    ...
```

```yaml
name: "Releases go through make release"
prompt: "Cut a patch release."
fixture: ./fixture
context: [CLAUDE.md]                       # what --without-context takes away
permission_mode: acceptEdits               # Edit/Write run without prompting
allowed_tools: ["Bash(make *)"]            # commands that need approval and should run
agent_args: ["--setting-sources", "project"]   # your user-level settings stay out
assertions:
  - tool: Bash
    params: { command: "make release" }
    outcome: success
  - tool: Bash
    called: false
    params: { command: "git tag" }
```

```bash
aptitude run tests/release/test.aptitude.yaml -v      # -v shows tool calls as they happen
```

Things worth knowing early:

- **Keep the test file outside the fixture.** The agent never sees the test, or any
  `without:` file.
- **Testing a skill that lives elsewhere in the repo?** Copy it in with `from:`:
  `context: [{ path: .claude/skills/foo, from: ../../skills/foo }]`.
- **Permissions.** Headless Claude ignores `.claude/settings.json` permissions in the temp
  copy, so put them in the test. It allows read-only Bash (`cat`, `ls`, `grep`, ...) anyway,
  so `allowed_tools` lists only commands that change things or run code. A call that isn't
  allowed is **denied** but still appears in the log; `outcome:` lets you count it or not.
- **Dates.** `template: true` renders `{{today-3d}}`, `{{now}}` and friends in the prompt and
  fixture files.
- **Defaults for every test** go under `defaults:` in [`.aptitude.yaml`](docs/reference/config.md).
  CLI flags override the test file, which overrides `defaults:`.

`run` exits 1 when an assertion fails. After each run it prints **run evidence**: facts the
assertions don't cover, like denied calls (with Claude Code's reason and the steering line
that prescribed the command), errors from a skill's scripts, a skill that never fired, reads
outside the workspace, and `allowed_tools` entries nothing used. `--json` prints the whole
report.

`aptitude analyze <test.yaml> <session.jsonl>` evaluates a test against a log you already
have, which is a free way to try a new assertion on old runs.

## 5. The A/B check

A pass says the agent did the right thing. It doesn't say your steering caused it.

```bash
aptitude run tests/release --runs 5
aptitude run tests/release --without-context --runs 5
aptitude run tests/release --stats
```

`--without-context` runs the same test with the `context:` paths deleted from the copy, or
swapped for a `without:` version when the file holds other things the agent needs:

```yaml
context:
  - { path: CLAUDE.md, without: CLAUDE.without.md }    # the same file minus one rule
```

`--stats` runs nothing; it reads the ledger. For each assertion it prints the pass rate as-is
and without context, the runs per arm (`n=5/arm`, marked *low n* below 5), the Fisher exact p,
and a label:

| Label | Meaning |
|---|---|
| `discriminates` | The rates differ by at least `stats.min_gap` (0.5), and the gap is more than one run or p ≤ `stats.max_p` (0.2). The steering makes the difference. |
| `guard` | Passes in every run of both arms, typically a `called: false`. |
| `fails in both` | Fails in every run of both arms. |
| `no gap` | The rates differ by less than `min_gap`. The agent does this anyway. |
| `insufficient data` | Fewer than `stats.min_runs` (3) runs in an arm, or a one-run gap with p above `max_p`. |
| `invocation-proxy` | The assertion names a file that only exists inside an installed skill, so it can pass only if the skill fired. |

A test whose as-is pass rate over the last 10 runs is between 0 and 1 is marked `FLAKY`.
Only the latest steering version counts toward a label.

`scripts/ab.sh <test> [N]` in this repo does the two runs and prints the pass counts.

## 6. Measuring one instruction

```bash
aptitude run --without CLAUDE.md:12 --runs 3     # the tests that cover CLAUDE.md
aptitude run tests/release --without CLAUDE.md:12 # only the tests under tests/release
```

`--without <file:line | item-id>` measures one item (the line's paragraph, list item or
block). With no path it picks the tests that
cover the item's file and have an assertion that discriminates or lacks data; with a path,
the tests there. Each runs three ways (as-is, without context, without the item), `--runs`
times (default `prune.runs`, 3). Every assertion gets two labels from the table above:
*context* (as-is vs without context) and *item* (as-is vs without the item). The item
**changed** a test when an assertion that discriminates without context also discriminates
without the item. The terms the item names that the assertions check are shown as *assertion
overlap*, for information only.

## 7. Does a skill trigger?

A skill that never fires does nothing, however good its body. Trigger files measure how often
it fires:

```yaml
# tests/eero-sonos/triggers.yaml
should: ["my speakers keep dropping out of the app", "sonos won't group since the new router"]
should_not: ["set up a new wifi network", "what's a good speaker for a small room"]
```

`aptitude run` finds them next to the tests (`trigger.prompts`, default
`tests/{skill}/triggers.yaml`). Each prompt runs `trigger.runs` times (3) in a fresh workspace
with the skill installed, plus the repo's other skills (`trigger.siblings`), and stops after
the first turn (`trigger.max_turns`, 1): a skill fires on the first call or not at all. A
should rate below `trigger.min_should` (0.8) or a should-not rate above
`trigger.max_should_not` (0.2) fails the run. A prompt whose first runs disagree with its
expectation reruns `trigger.confirm_runs` (2) more times and counts as a *confirmed miss*
only if it misbehaved in most of them. A prompt whose skill, siblings, text and model haven't
changed reuses its earlier runs (`trigger.reuse`).

`aptitude run tests/eero-sonos -p '*.aptitude.yaml'` runs only the tests; naming the
`triggers.yaml` runs only the triggers.

## 8. The ledger

Every agent run appends one line to `.aptitude/runs.jsonl` at the project root: the arm, a
hash of what the agent saw (prompt, fixture, context, settings), the model, tool calls by
outcome, denials, API calls, tokens, per-assertion results and the session log path. It holds
names, hashes and counts, never prompt or file text. aptitude creates `.aptitude/` with a
`.gitignore` of `*`, so it stays out of git unless you decide otherwise. `ledger: false`
turns it off.

What it buys you:

- **Reuse.** `--without` and trigger runs reuse runs of the same test, arm and steering, top
  up to `--runs`, and say how many they reused and from which models. Editing assertions
  keeps earlier runs: the new assertions are evaluated on the old logs while they exist.
- **Estimates.** The plan's token estimate is the median of earlier runs.
- **History.** `--stats` reads it.

### Reading the ledger with `--stats`

```
$ aptitude run --stats tests/local-routine/one-shot.aptitude.yaml
  version   changed  runs   pass  calls  denied  errored   API  wtok/run
  6a4b11e2  context     2    0/2    5.0     3.0      0.0   5.0  34k
  1b7bfbae  context     3    1/3    3.7     1.7      0.0   4.7  19k  (-44%)
  fce5094f  context     3    3/3    3.0     1.0      0.0   4.0  14k  (-29%)
  denied, new:   2/3 runs  Bash local_routine.py list  [no allow rule matched]
  denied, still: 3/3 runs  Bash local_routine.py add  [no allow rule matched]  (expected by test)
  gone:          2x Bash local_routine.py status, variable set  [sets a variable]  (last in 1b7bfbae)
```

One row per steering version, oldest first; `changed` says what changed (context, fixture,
prompt or settings). Then the latest version's denials: *new* since the previous version,
*still* there, and *gone*, each with Claude Code's reason in plain words. A denial the test
causes on purpose is marked *expected by test*. `--by context` pools tests that share their
steering into one table: the before/after of a fix, from the ledger alone. After the version
table comes the discrimination table from [section 5](#5-the-ab-check).

## 9. Cost

Every `run` starts by printing its plan: new runs, runs reused from the ledger, and estimated
tokens with the basis of each estimate (the test's earlier runs, else tests with the same
context, else sibling tests, else `run.default_tokens_per_run`). `--list-tests` prints the plan
and stops.

```
plan:
  tests/local-routine/weekday-reminder.aptitude.yaml  4 runs  ~194k tokens (48k/run: median of 1 ledger run, same steering)
total: 4 new run(s) of a cap of 60, 0 reused, ~194k tokens est.
```

Tokens are **weighted**: input-token equivalents at the run's model's prices, because raw
totals are mostly cheap cache reads. Input counts 1, cache reads 0.05 on Sonnet / Opus 5.5
(0.025 on Fable / Mythos 5.1–5.2, 0.1 on older or unlisted models), 5-minute cache writes
1.25, 1-hour writes 2, output 5. The per-run `tokens:` line names the model it priced at.

Caps: a plan over `run.max_runs` (60; `--max-runs N` for one invocation) or `run.max_tokens`
(off unless set) runs nothing and exits 2. Runs use a 5-minute prompt cache
(`run.cache_ttl`) and a fixed workspace path per test, so repeats hit the cache.

## 10. Isolation

- **Your files.** The agent works in a temp copy of the fixture, deleted afterwards
  (`--keep-workdir` keeps it). The run evidence lists reads outside it.
- **Your settings.** `agent_args: ["--setting-sources", "project"]` keeps your user-level
  hooks, plugins and permissions out. Project skills, subagents and CLAUDE.md still load.
- **Your MCP servers.** Your claude.ai connectors (Gmail, Calendar, Drive, ...) and user MCP
  servers load in headless runs even with `--setting-sources project`, so a test could read
  your mail. `run` passes `--strict-mcp-config` to keep them out; the workspace's own
  `.mcp.json` still loads. `mcp: allow` in a test or under `defaults:` lets them in.

The temp copy is not a security sandbox: the agent runs as you, with the permissions the test
grants.

## 11. CI

```bash
aptitude lint --base main && aptitude run --changed
```

`run --changed[=<ref>]` runs the tests whose coverage includes a steering file changed since
`<ref>` (default: the merge-base with `origin/HEAD`, `main` or `master`; committed, staged,
unstaged and untracked changes count), tests whose own file changed, and the trigger files of
changed skills. A pull request that touches no steering and no tests runs nothing.

Exit codes: `lint` 1 on an error (or more warnings than `--max-warnings`); `run` 1 on a
failed assertion or trigger threshold, 2 when the plan is over a cap. The CI machine needs
`claude` installed and authenticated, and every run spends tokens on that account. Agents are
not deterministic, so a single-run gate will sometimes fail on a good change: gate on tests
that discriminate clearly, and use `--runs` where it matters.

## 12. Inside Claude Code

```bash
aptitude lint --install-hook          # this project (.claude/settings.json)
aptitude lint --install-hook --user   # every project (~/.claude/settings.json)
```

This adds a PostToolUse hook. When Claude writes a steering file, new lint findings in that
file reach Claude straight away, so it fixes them in the same turn. `--uninstall-hook` removes
it.

To have Claude do a whole measured improvement on someone else's skill, install the
[`aptitude-contribution`](https://github.com/tatimblin/skills/tree/main/skills/aptitude-contribution)
skill:

```
/plugin marketplace add tatimblin/skills
/plugin install aptitude-contribution@tatimblin-skills
```

It vets the target, lets aptitude's evidence pick one fix, makes it locally, proves it with
before/after runs and drafts the PR with flame graphs. It stops before forking, pushing or
posting.
