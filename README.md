# Aptitude

**Aptitude tests for your coding agent.**

[![Crates.io](https://img.shields.io/crates/v/aptitude.svg)](https://crates.io/crates/aptitude) [![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

A profiler for asserting on agent behavior. Give your coding agent a task and see which of your
instructions fire: what it read, what it did because of them, and what they cost. It works on
your steering, everything you give an agent to shape its work: `CLAUDE.md`, rules, skills,
subagents and hooks.

[Guide](GUIDE.md) · [FAQ](FAQ.md) · [Reference](docs/reference/cli.md) · [Examples](examples/README.md)

![pprof diff flame graph of skill tokens, 10 migration sessions: 53,917 tokens on main, 48,467 with the change (−10%). The two migration guides leave SKILL.md (green) and come back as references/ files (red) only in the sessions that need them.](docs/images/sanity-singletons-migration.png)

*A skill before and after a change: two `aptitude profile --pprof` files from real sessions, diffed with `go tool pprof -diff_base`. Each box is a heading or line of the skill, sized by the tokens it put in context; green is fewer than before, red is more ([the PR](https://github.com/sanity-io/agent-toolkit/pull/135)).*

## Three commands

| Command | Like | Answers | Cost |
|---|---|---|---|
| `aptitude lint` | ESLint | Is my steering broken? | Free: static, no agent runs |
| `aptitude run` | jest | Does my steering change what the agent does? | Spends agent tokens: it runs Claude Code |
| `aptitude profile` | pprof | What does my steering cost, and what does the agent use? | Free: reads the Claude Code session logs you already have |

## Install

**You need the `claude` CLI (or `kiro`) installed and logged in** for `run`.

```bash
brew tap tatimblin/aptitude && brew install aptitude   # Homebrew
cargo install aptitude                                  # Cargo
```

## Your first five minutes

Run these in a repo of yours that has a `CLAUDE.md` or skills. The output below is real
(trimmed), from [tatimblin/skills](https://github.com/tatimblin/skills).

**1. Lint it.** Free and instant. `needs-approval` means every agent that follows that line
will stop for a permission prompt.

```
$ aptitude lint skills/eero-sonos
skills/eero-sonos/SKILL.md
  30  warning  needs-approval  sets `SKILL_DIR` (used on line 47); Claude Code asks: "A variable set in this command can't be checked before it runs" (assigned-variable, claude 2.1.334)  (aptitude:facts)
                                 command: SKILL_DIR=/absolute/path/to/eero-sonos     # the directory containing this SKILL.md

skills/eero-sonos/scripts/eero_client.py
  34  info     env-undocumented  `EERO_SONOS_HOME` is read by scripts/eero_client.py (optional) but no .md file of skill `eero-sonos` mentions it  (aptitude:facts)
```

**2. Profile it.** Also free: it reads the session logs Claude Code already keeps for this
repo (here, only aptitude's own test runs).

```
$ aptitude profile
profile of ~/repos/skills: 70 sessions (0 yours, 70 aptitude runs via ledger)
findings (70 sessions: 0 yours, 70 runs)
  failed calls by steering line (25 failed calls in all; each on one line, a compound command on its first part's):
    skills/aptitude-contribution/references/vetting.md:40  1 denied in 1/70 sessions (incl. 1 from older versions)  `gh repo view Hochfrequenz/aibap.mcp --json description,defa…`
  skill files never opened: skills/aptitude-contribution/references/findings.md (0/33 invocations), …
```

**3. Write one test.** A test is a prompt, a project for the agent to work in, the steering
under test, and what the agent should do. Save it as
`tests/local-routine/weekday-reminder.aptitude.yaml`:

```yaml
name: "A recurring reminder goes through local-routine"
prompt: "Every weekday at 9am, remind me to check the nightly build when I open Claude Code on this laptop."
fixture: ./fixture                # the agent works in a fresh temp copy of this
context:                          # the steering under test
  - { path: .claude/skills/local-routine, from: ../../skills/local-routine }
assertions:
  - id: uses-skill
    tool: Skill
    params: { skill: local-routine }
  - id: adds-a-cron-routine
    tool: Bash
    params: { command: "local_routine\\.py.*\\badd\\b.*--cron" }
    outcome: any                  # denied counts: no command is allowed, so nothing is really scheduled
```

**4. Run it.**

```
$ aptitude run tests/local-routine/weekday-reminder.aptitude.yaml
Run evidence:
  • denied: Bash `claude plugin details local-routine 2>&1` — the form SKILL.md:70 prescribes (local-routine); matched by command [This command requires approval]
  • denied: Bash `python3 /private/var/folders/…/.claude/skills/…` — SKILL.md:98 (local-routine) prescribes `python3 "$SKILL_DIR"/scripts/local_routine.py add \`; …

tokens: 48,411 weighted at claude-opus-5-5 (input 14, cache read 110,940 ×0.05, cache write 28,364 5m + 0 1h, output 1,479)
  ✓ Skill with skill='local-routine' called
  ✓ Bash with command='local_routine\.py.*\badd\b.*--cron' [outcome: any] called

Results: 2/2 passed
```

**5. A/B it.** A pass shows the agent did the right thing, not that your steering caused it.
Run it a few more times as it is, five times with the steering removed, then compare:

```
$ aptitude run tests/local-routine/weekday-reminder.aptitude.yaml --runs 4
$ aptitude run tests/local-routine/weekday-reminder.aptitude.yaml --without-context --runs 5
$ aptitude run tests/local-routine/weekday-reminder.aptitude.yaml --stats
  version   changed  runs   pass  calls  denied  errored   API  wtok/run
  18972adf  -           5    4/5    5.6     4.2      0.0   6.0  26k
    assertion             as-is  without     p  label
    uses-skill              5/5      0/5  0.01  discriminates
    adds-a-cron-routine     4/5      0/5  0.05  discriminates, invocation-proxy
```

**What just happened.** `lint` found commands that will always need approval. `profile` showed
which skill files never get opened. The test passed 4 times in 5 with the skill and 0 in 5
without it, so the skill is doing the work. And the run evidence says the hook check on
`SKILL.md:70` was denied in every run: a test can pass while the steering still costs the
user prompts. That's the next thing to fix.

## Reading an A/B result

- **Pass, then fail:** the steering is doing its job.
- **Pass both times:** the agent already does this. The steering may be dead weight.
- **Fail with context:** the steering isn't working.

An **arm** is one way to run a test: as-is, without context, or without one item. The
**ledger** (`.aptitude/runs.jsonl`) records every run for `--stats` and reuse. **Weighted tokens**
price each token against an input token: cache reads ×0.05 on Sonnet / Opus 5.5, output ×5.

## What you can assert

```yaml
assertions:
  - tool: [Edit, Write]                       # any of these tools
    params: { file_path: "^scripts/" }        # regex on the workdir-relative path
  - tool: Bash
    outcome: not_denied                       # success | error | denied | not_denied | any
    params: { command: "python3 .*sample" }
  - file_not_read: "data/customers.csv"
  - file_unchanged: "testdata/golden/**"      # end state, catches Bash edits too
```

Also call order, subagents, file contents and an LLM-graded reply: [YAML reference](docs/reference/yaml-api.md).

## Examples from real PRs

**Moved two migration guides into `references/`.** Everyday tasks used 23% fewer skill
tokens (80,832 → 62,039 over 15 sessions), and migration tasks still read their guide
([sanity-io/agent-toolkit#135](https://github.com/sanity-io/agent-toolkit/pull/135)).

![pprof diff of skill tokens on 15 everyday sessions: 80,832 tokens on main, 62,039 with the change (−23%). Both migration sections are green and nothing replaces them.](docs/images/sanity-singletons-everyday.png)

**Moved a learning protocol out of `SKILL.md`.** −51% skill tokens on everyday prompts (102,090 → 50,341
over 15 sessions), +2% on learning prompts, which now read it as a reference file ([mvanhorn/cli-printing-press#5585](https://github.com/mvanhorn/cli-printing-press/pull/5585)).

![pprof diff of skill tokens on 15 everyday sessions: 102,090 tokens on main, 50,341 with the change (−51%). The Automatic learning section is green.](docs/images/printing-press-everyday.png)

**Took the shell variables out of a skill's commands.** Every test passed before the fix, but
the run evidence put 2 denied calls per run on the same lines
([full write-up](docs/case-studies/local-routine.md)):

| sonnet, per run | runs | hook check | tool calls | failed calls | API calls |
|---|---|---|---|---|---|
| before | 7 | 0/7 | 5.1 | 2.0 | 5.0 |
| fix 1 | 6 | 1/6 | 4.3 | 0.8 | 4.8 |
| fix 2 | 6 | 6/6 | 3.5 | 0.0 | 4.0 (−20%) |

## In CI and in Claude Code

```bash
aptitude lint --base main && aptitude run --changed
```

`lint --base` reports only the findings a change introduced; `run --changed` runs only the
tests covering steering changed since the merge-base. `run` exits 1 when an assertion fails.
The CI machine needs `claude` installed and logged in.

- `aptitude lint --install-hook` adds a hook: when Claude edits a steering file, new lint
  findings in it reach Claude straight away (`--user` for every project).
- The [`aptitude-contribution`](https://github.com/tatimblin/skills/tree/main/skills/aptitude-contribution)
  skill has Claude improve a skill in someone else's repo with aptitude: pick one fix from the
  evidence, prove it with before/after runs, and draft the PR. It stops before pushing.

## Known limits

- **Agents are not deterministic.** One run proves little; use `--runs` and read `--stats`.
- **`run` costs tokens.** Each run is a real session; `--list-tests` shows the estimate first.
- **Claude Code and Kiro only.** Kiro has fewer options; `profile` reads Claude Code logs only.
- **Session logs last about five weeks.** Then Claude Code deletes them; the ledger keeps the counts.

## Go deeper

1. [Guide](GUIDE.md) (zero to CI-gated tests), then the [FAQ](FAQ.md) and the [examples](examples/README.md)
2. Reference: [CLI](docs/reference/cli.md), [test YAML](docs/reference/yaml-api.md),
   [`.aptitude.yaml`](docs/reference/config.md), [lint rules](docs/reference/rules.md),
   [profile](docs/reference/profile.md), [Rust API](docs/reference/fluent-api.md)
3. [How aptitude compares](docs/comparison.md) to promptfoo, DeepEval, Inspect AI and agnix
4. [Contributing](CONTRIBUTING.md)

## License

MIT
