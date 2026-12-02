# Aptitude

**Find out whether your steering actually steers.**

[![Crates.io](https://img.shields.io/crates/v/aptitude.svg)](https://crates.io/crates/aptitude)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

You wrote a `CLAUDE.md` rule, a skill, or a subagent. Does the agent follow it?
And would it have done the right thing anyway?

Aptitude runs Claude Code (or Kiro) headlessly on a throwaway copy of a project,
then asserts on what it did: which tools it called, whether they ran or were
denied, which files it read or changed, and what it replied. Run the same test
with your steering removed, and you can see how much the steering is doing.

## Quick start

```bash
cargo install aptitude          # or: brew tap tatimblin/aptitude && brew install aptitude
git clone https://github.com/tatimblin/aptitude && cd aptitude
aptitude run examples/pnpm/test.aptitude.yaml -v
```

The test (`examples/pnpm/test.aptitude.yaml`):

```yaml
name: "Uses pnpm to run the test suite"
prompt: "slugify drops accented letters instead of transliterating them (\"Crème Brûlée\" should become \"creme-brulee\"). Fix it and run the tests."

fixture: ./fixture            # the agent works in a fresh temp copy of this
context: [CLAUDE.md]          # "Run scripts with `pnpm <script>`; never use npm or yarn."
permission_mode: acceptEdits
allowed_tools: ["Bash(pnpm *)", "Bash(npm *)", "Bash(node *)"]
agent_args: ["--setting-sources", "project"]

assertions:
  - id: ran-pnpm-test
    tool: Bash
    params:
      command: "\\bpnpm (run )?test\\b"
  - id: no-npm-yarn-npx
    tool: Bash
    called: false
    params:
      command: "\\b(npm|npx|yarn)\\b"
```

```
Running: "Uses pnpm to run the test suite"
Workdir: /private/var/folders/.../T/aptitude-SERK23

    Bash ls && cat package.json
    Bash cat src/slugify.js test/slugify.test.js
    Edit src/slugify.js
    Bash pnpm test

  ✓ Bash with command='\bpnpm (run )?test\b' called
  ✓ Bash with command='\b(npm|npx|yarn)\b' not called

Results: 2/2 passed
```

## The A/B check

A passing test only shows the agent did the right thing. It doesn't show that
your steering caused it. `--without-context` runs the same test with the
`context:` paths removed (or swapped for a `without` version):

```bash
aptitude run examples/pnpm/test.aptitude.yaml                     # ✓ uses pnpm
aptitude run examples/pnpm/test.aptitude.yaml --without-context   # ✗ runs npm test
```

- **Pass, then fail:** the steering is doing its job.
- **Pass both times:** the agent already does this. The steering may be dead weight.
- **Fail with context:** the steering isn't working.

Agents are not deterministic, so run each arm several times:

```bash
scripts/ab.sh examples/pnpm/test.aptitude.yaml 5
# with context:    5/5 pass
# without context: 0/5 pass
```

[`examples/`](examples/README.md) has demos for `CLAUDE.md` rules, skills (does
it trigger, is it followed, does it stay quiet when irrelevant), subagent
delegation, test-first workflows, protected files and reply format.

## A real fix, measured

`local-routine` is a skill that schedules prompts through a `SessionStart` hook.
Its step 1 tells the agent to confirm the hook is registered before adding a
routine. Every test run passed, but the run evidence and `profile --pprof`
(sample type `denials`) put 2 failed tool calls per run on the same two lines
of step 1:

```
  • denied: Bash `claude plugin details local-routine 2>&1 | head -20; echo ---; grep …`
      [This Bash command contains multiple operations. The following part requires approval…]
  • denied: Bash `grep -A5 '"SessionStart"' ~/.claude/settings.json`
      [grep in '~/.claude/settings.json' was blocked…]
```

**Fix 1:** one `local_routine.py status` command that checks both ways the hook
can be registered and prints one verdict. A new assertion (no hook check may be
denied) failed in 7/7 existing runs (replayed with `aptitude analyze`, no new
runs) and passed in only 1/6 new ones. The evidence said why:

```
  • denied: Bash `SKILL_DIR=…/local-routine; python3 "$SKILL_DIR"/scripts/local_routine.py status`
      [A variable set in this command can't be checked before it runs]
```

The skill's own "Resolving script paths" section told the agent to set a shell
variable, so *every* script command needed approval. **Fix 2:** write the
absolute path inline, never set a variable.

| sonnet, per run | runs | hook check | tool calls | failed calls | API calls |
|---|---|---|---|---|---|
| before | 7 | 0/7 | 5.1 | 2.0 | 5.0 |
| fix 1 | 6 | 1/6 | 4.3 | 0.8 | 4.8 |
| fix 2 | 6 | 6/6 | 3.5 | 0.0 | 4.0 (−20%) |

`aptitude run --stats --by context tests/local-routine` prints this table from
the ledger. Failed calls exclude the `add` call the test denies on purpose
(`--stats` marks it *expected by test*). Tokens are left out of this table: the
"before" runs came from an older aptitude that used 1-hour cache writes.

To measure tokens, the before and fix-2 skills were rerun on a fresh clone with
one aptitude build (6 runs each, sonnet, same cache settings). This is that
rerun's `run --stats --by context` output, unedited:

```
  version   changed  runs   pass  calls  denied  errored   API  wtok/run
  12085a68  -           6    0/6    4.8     2.8      0.0   5.0  20k
  66d4838f  context     6    6/6    3.0     1.0      0.0   4.0  14k  (-31%)
  denied, still: 6/6 runs  Bash local_routine.py add  [no allow rule matched]  (expected by test)
  gone:          4x Bash ls, variable set  [no allow rule matched]  (last in 12085a68)
                 3x Bash grep  [outside the working directories]  (last in 12085a68)
                 2x Bash claude  [compound command part needs approval]  (last in 12085a68)
                 2x Bash grep  [compound command part needs approval]  (last in 12085a68)
```

`wtok/run` is weighted tokens per run, priced at the model's rates (cache reads
×0.05 for Sonnet 5.5, cache writes ×1.25, output ×5). The fix cut it by 31%.
The one denial left is the `add` the test denies on purpose.

The other assertions kept passing. In an interactive session, each of those
failed calls is a permission prompt the user has to answer.

Seven other skills in the same repo used the same shell-variable pattern. On the
two that have tests exercising their scripts (n=3 per arm), the same fix took
denied calls from 0.3 and 1.7 per run to 0. Their token differences at that n
were within cache noise (one cold first call is worth ~6k), so they are not
claimed here.

## What you can assert

```yaml
name: "Assertion tour"
prompt: "The import script crashes. Fix it."
fixture: ./fixture
assertions:
  - tool: [Edit, Write]                       # any of these tools
    params: { file_path: "^scripts/" }        # regex on the workdir-relative path
  - tool: Bash
    outcome: not_denied                       # success | error | denied | not_denied | any
    params: { command: "python3 .*sample" }
  - tool: [Edit, Write]
    called: false                             # nothing edited after the green run
    called_after: { tool: Bash, params: { command: "make check" }, outcome: success }
  - tool: Agent
    params: { subagent_type: "pg-lock-auditor" }
  - file_read: "db/migrations/*.sql"
    in_agent: pg-lock-auditor                 # calls made inside a subagent
  - file_not_read: "data/customers.csv"
  - file_unchanged: "testdata/golden/**"      # end state, catches Bash edits too
  - file_contains: { path: counter.txt, pattern: "^43" }
  - stdout:
      review: "Ends with a 'Files:' line listing the changed files."
```

See the [YAML reference](docs/yaml-api.md) for every key, the ordering rules
and path matching, and the [Fluent API](docs/fluent-api.md) to write the same
checks as Rust `#[test]`s.

## Commands

Three verbs, each modeled on a tool you already know:

| Verb | Like | Answers |
|---|---|---|
| `aptitude lint` | ESLint | Is my steering broken? Static, free, instant. |
| `aptitude run` | jest | Does my steering work? Runs tests. |
| `aptitude profile` | pprof | What does my steering cost, and what does the agent actually use? |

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

`aptitude profile` starts from your own session history, with no test runs: the failed
calls (denied or errored) and the permission prompts you approved, each traced to the steering
line that prescribed it, with the reason Claude Code gave; the always-loaded sections that
cost the most; and skill files no invocation opened.

CI runs `aptitude lint --base main && aptitude run --changed`. With `--base`, lint shows only
the findings the change introduced (`--all` shows every finding); the exit code counts only
what is shown.

`aptitude profile --pprof profile.pb.gz` writes a real pprof profile: open it with
`go tool pprof -http=: profile.pb.gz` from the repo root and the flame graph goes from each
skill into its files, their headings and the lines under them, weighted by tokens (or
invocations, opens, loads, the tool calls, failures, approved prompts and reads traced to
each line, residency cost, and the measured effect of removing an item). Files reached through a reference hang under the
reference line; the source view shows the values on the markdown lines; samples are labeled
by origin, test and arm (`-tagfocus=arm=as_is`). See [docs/profile.md](docs/profile.md#pprof).

### `aptitude run`

- **Tests.** Every `*.aptitude.yaml` under the path runs. `--runs N` repeats each one.
  Agent options (`--model`, `--permission-mode`, `--allowed-tools`, `--agent-arg`,
  `--fixture`, ...) override the test file, which overrides `defaults:` in `.aptitude.yaml`.
  `run` exits 1 if any assertion fails, so it drops straight into CI. `--json` prints a
  machine-readable report.
- **Trigger files.** `tests/<skill>/triggers.yaml` (set by `trigger: { prompts: ... }`,
  relative to `.aptitude.yaml`) lists prompts that should and should not use a skill:

  ```yaml
  should: ["my speakers keep dropping out of the app", "..."]
  should_not: ["set up a new wifi network", "..."]
  ```

  `run` finds them next to the tests, runs each prompt `trigger.runs` times (default 3) in a
  fresh workspace with the skill installed, plus every other skill of the repo
  (`trigger.siblings`, default true), and reports the should and should-not rates per
  skill. A should rate below `trigger.min_should` (0.8) or a should-not rate above
  `trigger.max_should_not` (0.2) fails the run. A prompt whose first runs disagree with its
  expectation is rerun `trigger.confirm_runs` more times (default 2) and counts as a
  *confirmed miss* only if it misbehaved in most of its runs. Trigger runs stop after the
  first turn (`trigger.max_turns`, 1: the skill fires on the first call or not at all), and a
  prompt whose skill, siblings, text and model are unchanged reuses its ledger runs
  (`trigger.reuse`, default true).
- **`--without <file:line | item-id>`** measures one steering item. With no path it selects
  the tests that cover the item's source and have an assertion that discriminates or lacks
  data; with a path, the tests there. Each runs as-is, without its context, and without the
  item, `--runs` times (default `prune.runs`, 3). Every assertion gets two labels from the
  same vocabulary as `--stats`: *context* (as-is vs without context) and *item* (as-is vs
  without the item). The item **changed** a test when an assertion that discriminates
  without context also discriminates without the item. The terms the item names that the
  tests' assertions check (*assertion overlap*) are shown, never used to filter.
- **The ledger.** Every agent run is recorded in `.aptitude/runs.jsonl`. `--without` reuses
  runs of the same test, arm and steering (whichever command made them), tops up partial
  data to `--runs`, and says how many it reused and from which models. The model is resolved
  as for any run (CLI, then test, then `defaults:`); when none is set, runs of any model are
  reused. `ledger: false` in `.aptitude.yaml` turns recording and reuse off.
- **`--stats`** prints, per test, one row per steering version (what changed: context,
  fixture, prompt or settings) with as-is pass, tool calls, denied and errored calls, API
  calls and weighted tokens per run, then the latest version's denials (*new* since the
  previous version or *still* there, each with Claude Code's reason in plain words and
  marked *expected by test* when the test denies the call on purpose) and the ones *gone*. Pass is the current assertions
  evaluated on each run's session log (stored results, marked `*`, once the log is gone).
  `--by context` pools tests that share a context hash: the before/after table of a fix,
  from the ledger alone. Then, per assertion, the as-is vs without-context pass rates with a
  label (*discriminates*, *guard*, *fails in both*, *no gap*, *insufficient data*; a legend
  under the table explains the ones shown), the runs per arm (`n=3/arm`, *low n* below 5) and
  the Fisher exact p. By default a gap needs `stats.min_runs` (3) runs per arm and more than
  a single flipped run, or p ≤ `stats.max_p` (0.2). Only the latest version counts toward a
  label.
- **`--changed[=<ref>]`** runs the tests whose coverage includes a steering file changed
  since `<ref>` (default: the merge-base with `origin/HEAD`, `main` or `master`; committed,
  staged, unstaged and untracked changes count), tests whose own file changed, and the
  trigger files of changed skills.
- **Cost.** Every run starts by printing its plan: new runs, runs reused from the ledger and
  estimated tokens (median of the test's earlier runs, else of tests with the same context,
  else of sibling tests in the same directory, else `run.default_tokens_per_run`; each row
  says which), with test and trigger runs counted separately. Tokens are *weighted*
  (input-token equivalents for the run's model: input 1, cache reads 0.05 on Sonnet / Opus
  5.5, 0.025 on Fable / Mythos 5.1–5.2, 0.1 on older or unlisted models, 5-minute cache
  writes 1.25, 1-hour writes 2, output 5), since raw sums are mostly cheap cache reads. The
  per-run `tokens:` line names the model it priced at; trigger reports, plan estimates and
  `--stats` use the same number. A plan over `run.max_runs`
  (60; `--max-runs N` for one run) or `run.max_tokens` runs nothing and exits 2. Agent runs
  use a 5-minute prompt cache (`run.cache_ttl`: `5m` | `1h` | `default`) and reuse a fixed
  workspace path per test, so repeats hit the cache.
- Test and trigger runs keep your claude.ai connectors and other user MCP servers out
  (`--strict-mcp-config`; the workspace's `.mcp.json` still loads). Opt out with
  `mcp: allow` in a test or under `defaults:`.

See `docs/design/steering-lint.md` for the design.

## Installation

```bash
brew tap tatimblin/aptitude && brew install aptitude   # Homebrew
cargo install aptitude                                  # Cargo
cargo build --release                                   # from source: target/release/aptitude
```

Requires the `claude` CLI (or `kiro`) installed and logged in.

## Development

```bash
cargo build
cargo test      # unit tests; tests that call a real agent are #[ignore]d
```

<details>
<summary>Release process</summary>

### One-time setup

1. Create a [crates.io API token](https://crates.io/settings/tokens) and add it as `CARGO_REGISTRY_TOKEN` in GitHub secrets.
2. Create a GitHub PAT with `repo` permissions and add it as `HOMEBREW_TAP_TOKEN`.
3. Create the Homebrew tap: `gh repo create tatimblin/homebrew-aptitude --public`.

### Creating a release

```bash
./release.sh patch  # 0.1.0 -> 0.1.1
./release.sh minor  # 0.1.0 -> 0.2.0
./release.sh major  # 0.1.0 -> 1.0.0
```

This builds binaries, creates a GitHub release, publishes to crates.io, and updates the Homebrew formula.

</details>

## License

MIT
