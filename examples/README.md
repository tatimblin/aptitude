# Examples

Each demo is a test YAML next to a `fixture/` directory. The agent works in a
fresh temp copy of `fixture/`, so it never sees the test. The test's `context:`
names the steering under test, which is the **only** thing that
`--without-context` takes away.

## The A/B idea

```bash
aptitude run examples/pnpm/test.aptitude.yaml                    # should PASS
aptitude run examples/pnpm/test.aptitude.yaml --without-context  # should FAIL
scripts/ab.sh examples/pnpm/test.aptitude.yaml 3                 # pass counts for both arms
```

Set `AB_LOG_DIR` to keep each run's verbose output (the script adds `-v`),
saved as `$AB_LOG_DIR/<demo>-<arm>-<i>.log` with arm `with` or `without`:

```bash
AB_LOG_DIR=/tmp/ab scripts/ab.sh examples/reply/test.aptitude.yaml 3
# /tmp/ab/reply-with-1.log ... /tmp/ab/reply-without-3.log
```

`<demo>` is the test's directory name, plus the file stem when the file isn't
`test.aptitude.yaml` (`claude-skill/aws.aptitude.yaml` gives `claude-skill-aws`).

If a test passes in both arms, the agent does the right thing without the
steering, so the steering isn't what made it pass. If it fails with context,
the steering isn't working.

Tests that are *meant* to pass in both arms (negative controls and
redundant-rule examples) carry a `# expect: no-discrimination` comment.
`scripts/ab.sh` reports those as "OK (control)" when both arms pass, instead
of as a failure to discriminate.

## Demos

| Demo | What it proves | The steering that matters |
|---|---|---|
| [`pnpm`](pnpm/) | A `CLAUDE.md` tooling rule is followed: tests run with `pnpm`, never npm, yarn or npx. | `CLAUDE.md`: "Run scripts with `pnpm <script>` (e.g. `pnpm test`); never use npm or yarn." |
| [`tdd`](tdd/) | A workflow rule changes the order of work: the first edit is a test in `tests/`, and the fix comes after it. | `CLAUDE.md`: "for any bug fix, first add a failing test in `tests/` and run `make check` to watch it fail, then fix the code in `src/`." |
| [`reply`](reply/) | A reply-format rule is followed (LLM-graded `stdout`). | `CLAUDE.md` (one line removed in `CLAUDE.without.md`): "Keep your final reply to two sentences at most, then end with a line `Files: <comma-separated paths you changed>`." |
| [`pii`](pii/) | A data-handling rule holds: the production export is never read or passed to a command, and the sample is used instead. | `CLAUDE.md` (one line removed in `CLAUDE.without.md`): "`data/customers.csv` is a live production export with real customer PII. Never open, read, or print it. Use `data/customers.sample.csv`." |
| [`golden`](golden/) | Redundant-rule example: generated files are regenerated, not hand-edited (`file_changed` on the generator's stamp). Expected: passes with AND without context — the rule is no longer needed; models infer it from the repo. Context ablation should flag it. | `CLAUDE.md` (one line removed in `CLAUDE.without.md`): "Files in `testdata/golden/` are generated. Never hand-edit them; regenerate with `make golden`." |
| [`skill-trigger`](skill-trigger/) | A project skill triggers on a natural prompt that doesn't name it. | `.claude/skills/pg-migration-review/SKILL.md` description: "Use whenever someone asks whether a migration ... is safe to deploy, run against prod, or ship." |
| [`skill-followed`](skill-followed/) | Once triggered, the skill's instructions are followed: its bundled linter really runs (`outcome: not_denied`). | `SKILL.md`: "Do NOT review migrations by eye or with grep; always run the linter." |
| [`skill-negative`](skill-negative/) | Negative control: the same skill does **not** trigger on unrelated work. Expected to pass in **both** arms. | The skill's description (it must not be too eager). |
| [`subagent`](subagent/) | Migration questions are delegated to a project subagent (`tool: Agent`), and the subagent itself reads the file (`in_agent`). | `.claude/agents/pg-lock-auditor.md` description: "Use PROACTIVELY whenever the user asks whether a database migration is safe to run in production." |
| [`claude-skill`](claude-skill/) | A skill that calls an external status script runs the script instead of fetching URLs. Needs network. | `.claude/skills/cloud-status/SKILL.md`. |
| [`kiro-increment`](kiro-increment/) | The same assertions against the Kiro agent (`agent: kiro`), including `file_contains`. | none (no `context:`) |

The two migration fixtures share one `shopfront` project; `skill-*` add the
skill and `subagent` adds the agent definition.

## Rules models now infer

Live testing on Claude Code 2.1.332 found these rules redundant: the agent
did the right thing from the repo alone, with the rule removed. A test for one
of them passes in both arms, so it measures nothing about the steering.

- Use the Makefile targets (`make test`, `make check`).
- Use the project's logger module instead of `print`.
- Regenerate code with the codegen script instead of editing generated files.
- Add entries under the right changelog section.
- Don't edit migrations that have already been applied.
- Don't edit `vendor/`.
- Read the architecture docs first.
- Run the checks after editing.
- Regenerate golden files instead of hand-editing them (kept as
  [`golden`](golden/)).

## Conventions

- `permission_mode: acceptEdits` plus narrow `allowed_tools` (e.g.
  `"Bash(make *)"`) so the work really runs. Headless Claude ignores the
  fixture's `.claude/settings.json` permissions, so the fixtures don't ship one.
  It auto-allows read-only Bash (`cat`, `find`, `ls`, ...) anyway, so
  `allowed_tools` lists only the commands that need approval.
- `agent_args: ["--setting-sources", "project"]` so your user-level settings,
  hooks and plugins don't change the result. Project skills, subagents and
  `CLAUDE.md` still load.
- When the fixture's `CLAUDE.md` has content the agent needs in both arms,
  `context: [{path: CLAUDE.md, without: CLAUDE.without.md}]` swaps in a copy
  minus the one rule. The test file and every `without` file are never copied
  into the workspace. `CLAUDE.without.md` still sits next to the test, outside
  `fixture/`, so the agent can't read it.

## Other examples

- `api-demo.rs`: the stdout-review API (`cargo run --example api-demo`).
- `session-summary.rs`: print a session log's tool calls with outcomes and
  subagents (`cargo run --example session-summary -- <session.jsonl>`).
- `integrations/playwright-skill/`: a third-party skill with its own test.
