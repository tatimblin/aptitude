# PRD: aptitude lint — ESLint for agent steering

Status: draft. Nothing here is built. Supersedes `context-profiler.md` and
`self-improving-steering.md`.

## 1. Pitch

CLAUDE.md files, skills and memory grow every week, mostly written by the agent itself.
Nobody checks them. Facts go stale, rules repeat or contradict each other, and the files
only get longer. Everyone has opinions on how to clean steering up, but each would first
have to build the same groundwork.

aptitude provides that groundwork once, done right. It knows what steering a repo has,
broken into individual items. It knows when each item loads, what it costs, and whether
the things it mentions still exist. It can check whether removing or changing an item
changes what the agent does. On top of that it ships built-in rules, and anyone can write
their own in a few lines.

## 2. Usage

```
$ aptitude lint
CLAUDE.md
  12  stale        `scripts/deploy.sh` no longer exists
  21  misplaced    only mentions db/ files; move to db/CLAUDE.md
  30  duplicate    same rule as line 4
  44  budget       always-loaded steering ~2,900 tokens per session, over your budget of 2,000
  50  unverified   no test covers this rule; measure it with `aptitude run --without CLAUDE.md:50`

coverage: 12 of 30 rules are covered by a test
```

It runs whenever steering is edited, including by the agent (`aptitude lint --install-hook`
adds a `PostToolUse` hook on writes to steering files), and in CI (exit code, SARIF).

```
$ aptitude run --without CLAUDE.md:3
CLAUDE.md:3  - Use pnpm.
  changed: without the item, "uses-pnpm" (3/3 -> 0/3) in tests/uses-pnpm/test.aptitude.yaml
  the item costs 6 tokens/session
```

Each item is measured by running the repo's aptitude tests as-is, without their context and
without the item. aptitude reports what changed; it never edits steering.

A custom rule is a YAML file or a script in `.aptitude/rules/`:

```yaml
rule: no-prose-bans
match: "never run `(.+)`"
message: "make `{1}` a permission rule instead"
fix: to-permission
```

### 2.1 One product, two costs

`lint` and the test runner answer one question, "is my steering good?", at two costs:
cheaply by reading the files, or for certain by running the agent. The two halves stay
connected from the first milestone:

- **Steering coverage.** `lint` reports which rules are covered by a test, through the
  tests' `context:` paths. It needs no runs.
- **Findings point to verification.** A finding that needs evidence ("never needed?",
  "unverified") names the `prune` command that checks it, instead of asserting a claim.
- **Early single-item `prune`.** It ships in milestone 2, built on the existing
  `--without-context` machinery.

Like `go vet` and `go test`: one toolchain, one goal.

## 3. Users

- **App developers**: keep a repo's steering short, current and in the right folder.
- **Skill authors**: learn whether a skill triggers, and which parts change behavior.
- **Teams**: share rule sets the way they share ESLint configs.
- **Rule authors**: anyone with an opinion on good steering, including agents asked to
  "write an aptitude rule that flags…".

## 4. Evidence behind the design

From research done in Nov 2026 (practitioner write-ups, skill tooling, papers, and this
developer's own repos and logs):

- Steering grows by small additions and is rarely pruned. In a study of 2,303 files, commits
  mostly add text. One file was cut from 428 to 91 lines and was back at 123 a month later.
- In practice the agent writes the steering: 271 of 301 steering commits here were co-written
  by Claude, and the agent made 27 steering edits and 266 memory writes on its own.
  **So the moment to check steering is when it is written.**
- Stale facts were the largest class of problems found by hand-linting.
- Steering barely moves task pass rates (±2–4 points; 120–200 tasks to detect 10 points),
  but it clearly changes **behavior** (which tools and commands get used), and that
  shows up in a few runs. **So experiments judge behavior, not pass rate.**
- Context cost per steering version can be measured exactly from logs. Attributing an
  outcome to a rule from normal use is noise (1–7 sessions per version, tasks rarely repeat).
  **So any claim of effect comes from controlled runs, never from passive logs.**
- Practitioners and tools each rebuilt the same pieces: token counting, paired workspaces,
  load-order tests. Skill-creator and `plugin eval` can't read each other's test files.
  **So the value is in shared primitives, not one opinionated cleaner.**

## 5. Primitives

| Primitive | Gives a rule | Notes |
|---|---|---|
| Steering model | Every source parsed into items with stable IDs and line ranges | Root and nested CLAUDE.md, AGENTS.md, `.claude/rules`, skills with frontmatter and references, memory, hooks, permissions |
| Load rules | When each item loads, per agent: at start, on reading a folder, on a path glob, on invoke, or only listed | Verified per agent version by canary fixtures that aptitude runs itself |
| Cost | Tokens per item, calibrated against `usage` in logs | Character estimate when there are no logs |
| References | Paths, commands, scripts, skill and tool names found in the text, resolved against the repo | Basis for staleness and placement |
| Session data (optional) | Tool calls with outcomes, joined to the exact steering version loaded (by hash) | Existing parser; used for cost and for picking which tests are affected |
| Typed edits | `remove`, `move(to)`, `replace`, `extract-to-skill`, `to-permission`, by item ID | Produce a patch or an experiment variant; never an LLM rewrite of the file |
| Experiments | Run tests N times with a variant vs the base, judged per task | Existing workspace transforms and runner; cached by (test, steering hash, model); flaky tasks set aside; spend budget |
| Diagnostics | `{rule, item, severity, message, evidence, fixes}` | Text, JSON, SARIF; later editor and PR comment |

### 5.1 Steering model (sketch)

`aptitude profile` prints a summary of it. It is versioned and documented so other tools can read it.

```json
{
  "version": 1,
  "sources": [
    {"path": "CLAUDE.md", "kind": "claude_md", "load": {"when": "always"}, "tokens": 2900},
    {"path": "db/CLAUDE.md", "kind": "claude_md", "load": {"when": "on_read", "dir": "db/"}},
    {"path": ".claude/skills/release/SKILL.md", "kind": "skill",
     "load": {"when": "on_invoke", "listed": {"tokens": 40}}}
  ],
  "items": [
    {"id": "CLAUDE.md#tooling/3f9a", "source": "CLAUDE.md", "lines": [3, 3],
     "kind": "bullet", "section": ["Tooling"], "text": "Use pnpm, never npm",
     "tokens": 18,
     "refs": [{"kind": "command", "value": "pnpm", "resolved": true}]}
  ]
}
```

IDs combine the heading path with a short content hash, so they stay stable when lines move.

## 6. Rules

- **YAML rules**: a pattern match on item text or refs, a message, an optional fix. They cover
  most opinions. A definition needs at least one of `match` (regex over item text),
  `match_ref` (regex over each ref value) or `require`. `require: <regex>` reports an item
  that passes the `in`/`kind` filters (and `match`, if also given) but whose text does NOT
  match it; Rust regex has no lookahead, so this is how to say "must start with". With
  `require` alone, `{0}` in the message is the item text's first line; with `match`, the
  placeholders are `match`'s captures. `require` cannot be combined with `match_ref`.

  ```yaml
  description-leads-with-when:
    in: [skill]
    kind: [frontmatter]
    match: '^description:'
    require: '^description:\s*Use when'
    message: 'description should lead with when to use the skill'
  ```
- **Script rules**: any executable. It reads `{model, config}` as JSON on stdin and writes
  diagnostics as JSON lines on stdout. Script rules run in `aptitude lint` and CI only; the
  `lint --hook` path skips them, since a hook must be fast and free of side effects.
- **Experiment rules**: YAML that asks for an experiment per item. aptitude runs it, caches
  it and enforces the budget. The rule only states when to report.

  ```yaml
  rule: prune
  for_each: item
  experiment: { remove: "{item}", tests: affected, runs: 3 }
  report_if: no_behavior_change
  fix: remove
  ```

Config in `.aptitude.yaml`: enabled rules, severities, budgets, rule packs (local paths or
git URLs). Inline ignores with a reason.

### 6.1 Built-in rules

Built-in rules use the same public API.

| Rule | Kind | Preset | Reports |
|---|---|---|---|
| `stale-ref` | static | facts | A path, script or command that no longer exists. Paths in a layout map (nested bullets that lead with a directory span, or a drawn/indented tree) are joined to their parent first; a path git saw renamed gets "renamed to" and a replace fix |
| `flag-drift` | static | facts | A skill's markdown runs `scripts/X` with a `--flag` X does not declare (argparse/click literals, `parseArgs` keys, shell `case` arms; comments and docstrings don't count) |
| `env-undocumented` | static | facts | An environment variable a skill's scripts read that none of its `.md` files mention: `warning` when read without a fallback, `info` with one; `allow:` replaces the default list (PATH, HOME, ..., CLAUDE_*) |
| `skill-dependency` | static | facts | At `info`: a skill that runs another skill's script, points into its folder or invokes it. With coverage, a `warning` for each test that installs the skill but not the one it calls |
| `skill-mention` | static | none (by name) | A skill that only names another skill in a code span, never calling it |
| `value-mismatch` | static (threshold) | facts | Two items that load together (a skill's `.md` files; the always-loaded set) giving different values (weekday, duration, short quoted literal; bare numbers with `kinds: [number]`) for the same setting: same setting noun and ≥ `min_shared` (2) setting words. Link text, anchors, ratios, times, dates, versions and years are not values. With a base, only pairs touching a new or changed item |
| `pii` | static (opinion) | none (by name) | Email addresses and phone numbers in steering; `allow_domains` (default the reserved example/test domains), `allow_addresses` (e.g. `noreply@*`), `allow_phones`; NANP 555 numbers are fictional and skipped |
| `skill-repo-path` | static | facts | A skill file naming a path by its repo location (`skills/x/references/a.md`, or another skill's folder), which won't exist once the skill is installed; fix rewrites own-skill paths to skill-relative |
| `duplicate` | static | facts | The same rule in two places |
| `budget` | cost | facts | Only with a `budget:` configured: a source or total over **your** limit, at `info` (raise with `rules: budget: warning`); worded as your threshold, not a defect. Silent with no limits: cost is shown by `aptitude model` |
| `coverage` | static | facts | Only once the repo has aptitude tests: files no test covers (via `context:`), with the `run --without` command to measure them |
| `overlong` | static | suggested | Skills over 500 lines, descriptions over the listing limit |
| `misplaced` | static | none (by name) | An always-loaded item whose refs all sit in one folder. Out of `suggested`: no real finding on 20 repos |
| `prose-deny` | static | none (by name) | A "never X" that a permission rule could enforce. Out of `suggested`: no real finding on 20 repos |
| `section-removed` | diff | facts | A SKILL.md heading (and its items) removed while the description is unchanged and names words the body no longer has |
| `moved-to-reference` | diff | facts | Lines removed from SKILL.md and added to an on-demand file of the skill, noting a moved command; `lint`/`check` add the file's measured open rate from session data ("opened in 2/9 invocations") |
| `steps-reordered` | diff | facts | Sibling headings or numbered list items whose relative order changed (matched across renumbering) |
| `modality-weakened` | diff | facts | A matched item that lost `strong` terms (never, must, always, don't) and gained `weak` ones (try not to, avoid, where possible, prefer, should, unless); both lists are params |
| `literal-vanished` | diff | facts (`warning`) | An identifier-shaped code span in a skill's `.md` that was a quoted literal in one of its scripts at the base (a script that still exists) and is in none now |
| `rule-buried` | diff (measurement) | none (by name) | A heading that moved deeper by ≥ `min_shift` (0.30) of its file: "`Ground rules` moved from 9% to 59%" |
| trigger files | `run` | thresholds (`trigger.min_should` 0.8, `trigger.max_should_not` 0.2) | Trigger rate on should and shouldn't prompts (kept with the tests, `tests/<skill>/triggers.yaml`), run by `aptitude run` like tests; prompts that disagree are rerun `trigger.confirm_runs` times and called a confirmed miss only on a majority |
| `run --without` | `run` | | Per assertion: as-is vs without context, as-is vs without the item, in the `--stats` labels |

**Diff rules** need a base: `aptitude lint --base <ref>`
extracts the base commit with `git archive` into a temp directory (the working tree is never
touched), build its model with the same config, and match items by id, then by section path
(step numbers stripped) plus similar text, then by similar text. Without a base they report
nothing. On the mutation simulation (12 realistic degradations of a skills repo) lint catches
11 of 12 with them (pii, rule-buried opted in); on 35 real commits of the same repo the
on-by-default diff rules report 5 findings, all real moves and reorders.

### 6.2 Facts, thresholds and opinions

aptitude enables better steering and skill writing. It is not the judge of what good steering
is. Each rule belongs to one layer:

| Layer | Who decides | Examples | Default |
|---|---|---|---|
| Facts | Nobody; they can be checked | stale refs, what loads where, cost, coverage, measured `run --without` results | Always on |
| Thresholds | You set the numbers | token budgets, duplicate similarity, runs per arm, `stats.min_gap`, trigger rates | On, neutral defaults |
| Opinions | You, a preset you choose, or your own rules | filler phrases, emphasis, placement policy, prose-deny, skill description style | Off unless opted in |

```yaml
extends: [aptitude:facts, ./team-style.yaml]   # aptitude:suggested is an opt-in preset
budget: { always_loaded: 2000 }
prune: { runs: 5 }                              # runs per arm for `run --without`
rules:
  filler: { severity: info, phrases: ["This file provides guidance", "best practices"] }
  emphasis: off
```

Every finding names where its rule came from (`filler (team-style.yaml)`), so measured facts
are never confused with someone's style. An `extends:` list that never reaches
`aptitude:facts` (directly or through an extended file) gets one `info` notice, since
`extends:` replaces the default; `extends: []` is taken as deliberate and gets none.

A heuristic `conflict` rule (a prohibition and a directive about the same action, by word
overlap) was built and removed: 0 true positives in 12 hand-labeled findings on real repos.
Whether rules contradict each other is a judgment, so aptitude leaves it to the agent and the
user. The hook only carries the user's own words: `hook: { note: "Check this edit doesn't
contradict other rules in the file" }` is appended to `lint --hook` output when it reports
findings, and with `note_always: true` also sent alone (exit 2) after a clean steering edit.
Unset by default.

## 7. Correctness

- **Lint is correct the way compiler warnings are.** Built-in fact rules check things that can
  be verified, measured against:
  - a seeded fixture with known findings
  - hand-labeled real repos, which need under 10% false positives before a rule is on by
    default
  - load canaries checked against the agent's own `instructions` and `skill_listing` log
    attachments
- **`run --without` is mutation testing for steering.** "Removing this changed nothing" means
  either the rule is unneeded or no test exercises it. So:
  - Labels are one vocabulary, shared with `run --stats`: `discriminates` (the pass rates
    differ by at least `stats.min_gap`), `guard`, `fails in both`, `no gap`, `insufficient
    data`. Each assertion gets two: *context* (as-is vs without context) and *item* (as-is vs
    without the item).
  - Only an assertion whose context label is `discriminates` can show the item's effect. The
    item *changed* a test when such an assertion also discriminates without the item; "no
    change in discriminating assertions" otherwise. Never "not needed".
  - With no path, the covering tests with an assertion that discriminates or lacks data run;
    tests measured as not discriminating are listed and skipped. A path runs its tests anyway.
  - The *assertion overlap* (the item's code spans, flags, commands, paths and quoted strings
    that the tests' assertions check) is printed as information; it never filters.
  - Every run goes to the run ledger. Earlier runs of the same test, arm and steering hash
    count toward `--runs`, whichever command made them; partial data is topped up. The model
    resolves as for any run (CLI, test, `defaults:`); with none set, runs of any model are
    reused and the report names them. `ledger: false` turns this off.
  - aptitude never edits steering.

## 8. Commands

Three verbs: `lint` (ESLint), `run` (jest), `profile` (pprof).

| Command | Does |
|---|---|
| `aptitude lint [paths]` | Static and cost rules; fast, no agent runs. `--base <ref>` adds the diff rules against that commit. `--install-hook` / `--uninstall-hook` manage the PostToolUse hook that lints steering on write |
| `aptitude run [path]` | Runs YAML tests and trigger files; records every run in the ledger. `--without-context`; `--without <item>` (the three-arm comparison, `--list-tests` prints the plan); `--runs N`; `--changed[=<ref>]` (the tests and trigger files covering steering changed since a base, default the merge-base with `origin/HEAD`, `main` or `master`); `--stats` (assertion discrimination from the ledger). CI: `aptitude lint --base main && aptitude run --changed` |
| `aptitude profile [path]` | Sources, load mode and token cost; with session logs, how often each skill is listed and invoked and each skill file opened |

### Deferred (tag `steering-lint-full`)

Cut from the three-verb surface; the full branch is tagged `steering-lint-full`:

- `aptitude prune --apply` (edit steering on confirm), `--suggest-test` (test skeleton),
  `--all-tests` / overlap-based selection, the `.aptitude/cache/prune.json` migration,
  `prune.counts_as_change`, and prune's own label set (sensitive / flaky / failing as-is).
- `aptitude trigger --generate` (LLM-drafted prompts), `--from-logs` (prompts mined from
  session logs), and reading the old in-skill `aptitude.triggers.yaml`.
- `aptitude check --behavior-diff` (tool-call diff of base vs changed steering) and `check`'s
  lint step (CI runs `lint` and `run` separately).
- `aptitude model` and `aptitude hook` as separate commands (now `profile` and
  `lint --install-hook`).

## 9. Non-goals

- Judging prose quality or rewriting text with an LLM.
- Claiming a rule's effect from passive logs.
- Task pass-rate benchmarks.

## 10. Success metrics

- First `aptitude lint` output in under 10 seconds with no config.
- Built-in static rules: under 10% false positives, hand-checked on the 8 repos with steering
  on this machine.
- A useful custom rule fits in 15 lines of YAML or 30 lines of script.
- Prune proposals that are applied and later reverted: under 10%.

## 11. Milestones

| # | Scope | Result |
|---|---|---|
| 1 | Steering model for Claude Code, `model`, `lint` with static built-ins (including `coverage`) and YAML rules, text/JSON/SARIF, hook | Useful on day one with no runs, already tied to tests |
| 2 | Single-item `prune` on the existing `--without-context` machinery, script rules, cost calibrated from logs, `budget`, load-rule canaries | Findings can be checked; anyone can write rules |
| 3 | Experiment rules, full `prune` (batched, cached, budgeted), `skill-trigger` | Verified cuts at scale |
| 4 | AGENTS.md / Codex and Cursor sources, editor diagnostics, PR check, shareable rule packs | Fits every workflow |

Milestone 1 is validated by running it on this machine's repos. Three rules (`stale-ref`,
`budget`, `prune`) must work on the model without special cases.

## 12. Risks

- **Drifting into two products.** A steering parser with static rules could stand alone, and
  static rules alone are easy to copy. Coverage, verification pointers and early `prune`
  (section 2.1) keep lint tied to the runner; a milestone that ships lint without them is
  off course.
- **Load rules change between agent versions.** Canary fixtures run per version and pin the
  model's assumptions. Claude Code only until users ask for other agents; each agent added is
  ongoing upkeep.
- **Experiments need tests.** `prune` only covers items that tests touch. Without tests it says
  "unverified". Generated behavior tests are a later question.
- **Experiment cost.** Runs × variants × tests. Caching, `affected` selection and a spend cap.
- **Item splitting.** Paragraph-per-line files and lists of facts need a careful parser.
  Built-in rules must be accurate on real files, not only on examples.
