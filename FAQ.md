# FAQ

- [What does it cost?](#what-does-it-cost)
- [How many runs do I need?](#how-many-runs-do-i-need)
- [My test passes both ways. Now what?](#my-test-passes-both-ways-now-what)
- [Why are my MCP servers missing from test runs?](#why-are-my-mcp-servers-missing-from-test-runs)
- [Where do the session logs come from, and how long do they last?](#where-do-the-session-logs-come-from-and-how-long-do-they-last)
- [How do I open the pprof output?](#how-do-i-open-the-pprof-output)
- [Does it work with Kiro?](#does-it-work-with-kiro)
- [Should I commit `.aptitude/`?](#should-i-commit-aptitude)

## What does it cost?

`lint` and `profile` cost nothing: they read files and logs and never call a model.

`run` starts a real Claude Code session per test run, billed to whatever account `claude` is
logged in with. The size depends on the test. In the README's walkthrough, one run of a small
skill test on Opus 5.5 was 13k–28k weighted tokens, and 48k for the first run, which had a
cold cache. Before
anything runs, `run` prints its plan with an estimate; `--list-tests` prints only the plan. A
plan over 60 runs (`run.max_runs`) or over `run.max_tokens` runs nothing and exits 2.

Ways to spend less:

- Reuse. `--without` and trigger files reuse earlier runs of the same steering from the
  ledger, and `--stats` and `analyze` run nothing.
- `run --changed` in CI runs only the tests that cover what changed.
- Set a cheaper `model:` in the test or under `defaults:` when the model is not what you are
  testing.
- Keep the prompt cache warm: runs use a 5-minute cache and a fixed workspace path per test,
  so repeated runs mostly read the cache.

"Weighted" tokens are input-token equivalents at the model's prices (cache reads ×0.05 on
Sonnet / Opus 5.5, cache writes ×1.25, output ×5), so they track cost better than raw totals.
See [Guide: cost](GUIDE.md#9-cost).

## How many runs do I need?

Agents are not deterministic, so one run can't tell a real effect from luck. `--stats` won't
label an assertion until each arm has `stats.min_runs` runs (3), and it marks anything below 5
runs per arm *low n*. A useful default:

- **3 per arm** to see whether there is an effect at all.
- **5 per arm** before you believe it. 5/5 vs 0/5 gives a Fisher p of about 0.008; 3/3 vs 0/3
  gives 0.1.
- **More** when the gap is small (4/5 vs 2/5 is not a finding).

`--stats` prints the p value and runs per arm next to every label, so you can judge for
yourself. To change the thresholds, see `stats:` in [`.aptitude.yaml`](docs/reference/config.md#stats).

## My test passes both ways. Now what?

The agent does the right thing without your steering, so this test can't show the steering
matters. Three possibilities:

1. **The steering is redundant.** The model infers it from the repo. Try deleting the rule
   (and keep the test: it now guards the behavior). [examples/README.md](examples/README.md)
   lists rules that live testing found redundant on Claude Code 2.1.332.
2. **The test is too easy.** The prompt or fixture gives the answer away: the fixture's
   Makefile only has one target, the prompt names the tool. Make the right move less obvious.
3. **Something else in the fixture carries the rule.** Another file in the fixture says the
   same thing, so removing `context:` removes nothing. Put that file in `context:` too, or use
   `without:` to swap in a copy minus the rule.

If you want a test that passes both ways on purpose (a negative control, or a guard like "never
reads the production data"), that's fine: `--stats` labels an always-passing assertion `guard`.
In this repo's examples, `# expect: no-discrimination` marks those tests for `scripts/ab.sh`.

## Why are my MCP servers missing from test runs?

On purpose. In `claude -p`, your claude.ai connectors (Gmail, Calendar, Drive, ...) and
user-scope MCP servers load even with `--setting-sources project`. A test could read your
mail, and its result would depend on what is in your account. So `run` passes
`--strict-mcp-config` for tests and trigger files. The project's own servers still load: when
the workspace has a `.mcp.json`, aptitude passes it with `--mcp-config`.

To let them in, set `mcp: allow` in the test, or under `defaults:` in `.aptitude.yaml`. The
Rust API and `aptitude log` don't isolate unless you ask them to.

## Where do the session logs come from, and how long do they last?

Claude Code writes every session to `~/.claude/projects/<the project's path, with every
non-alphanumeric character as ->/<session id>.jsonl`, with subagent logs beside it. aptitude
reads those files.

- `profile` reads the repo's project directory (and its worktrees'), plus the logs of any
  aptitude runs recorded in the ledger. `--sessions '<glob>'` reads other files instead,
  `--runs` only aptitude's runs, `--since 14d` only recent ones.
- `run` reads the log of the session it just started, then records its counts in the ledger.

Claude Code deletes old logs, after about five weeks by default. `profile` only sees what is
left. The ledger keeps each run's counts and stored results after its log is gone, so
`--stats` still works, but it can no longer evaluate *new* assertions on those runs.

## How do I open the pprof output?

You need Go installed (`go tool pprof` ships with it).

```bash
aptitude profile --pprof profile.pb.gz
go tool pprof -http=: profile.pb.gz
```

Run it from the repo root, so the source view can find your markdown files. `-http=:` opens
the web UI on a free port; VIEW → Flame Graph shows the skill › file › heading › line tree.
Other useful forms:

```bash
go tool pprof -top profile.pb.gz                          # the biggest items as text
go tool pprof -http=: -sample_index=denials profile.pb.gz # failed calls by line
go tool pprof -tags profile.pb.gz                         # labels you can filter on
go tool pprof -http=: -diff_base before.pb.gz after.pb.gz # green = less than before, red = more
```

After writing the file, aptitude prints the commands worth running for it. The full list of
sample types and labels is in [profile](docs/reference/profile.md#pprof).

## Does it work with Kiro?

Partly. Set `agent: kiro` in a test (or `--agent kiro`) and `run` drives `kiro chat
--no-interactive`, reads its session database, and maps its tool names (`fs_read`,
`execute_bash`, ...) to the same names Claude Code's tools have, so the same assertions work.
The limits:

- Kiro accepts only `model` and `agent_args`; other agent options are an error.
- Kiro's logs carry no call outcomes, so an `outcome:` filter other than `any` fails with a
  message instead of silently matching nothing.
- `profile` reads Claude Code logs only, and MCP isolation applies to Claude only.

See [`examples/kiro-increment`](examples/kiro-increment/).

## Should I commit `.aptitude/`?

When aptitude creates `.aptitude/`, it puts a `.gitignore` with `*` in it, so by default the
ledger stays local. Commit it if you want run history shared (for `--stats` and reuse across
machines); it holds hashes, counts and session log paths, not prompt or file text. Your own
lint rules can also live in `.aptitude/rules/*.yaml`; adjust the `.gitignore` to commit those.
