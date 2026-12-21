# Self-improving steering

Status: superseded by `steering-lint.md`.

## Part 1: Product (what the user sees)

### The problem

Steering files (CLAUDE.md, rules files, skills) only grow. Nobody knows which lines still
change what the agent does, which the model now does unprompted, and which sit in every
session but only matter in one folder. Finding out by hand means running the agent with and
without each line, many times. Nobody does that.

### The promise

Install aptitude in a repo once. Keep using Claude Code as normal. Over time aptitude tells
you, line by line, what to cut, what to move closer to the code it governs, and what is not
working, with evidence from your own sessions. It writes the checks itself, and it keeps
watching every change it suggested so a wrong cut is caught.

### The loop

1. **`aptitude init`** (once, about two minutes)
   - Finds the steering files and splits them into rules.
   - Drafts a *check* for each rule that can be checked (see "Checks").
   - Installs a session-end hook that records evidence.
   - Prints static findings immediately (dead file references, duplicates).
2. **Work normally.** No extra runs, no extra cost. Each finished session adds evidence.
3. **`aptitude lint`** (instant) prints diagnostics in linter format, each with its evidence.
4. **`aptitude lint --fix`** prepares the edits as a diff: delete a line, move it to a
   folder-level file, or turn a block into a skill. Nothing is applied without review.
5. **aptitude keeps watching.** The check for a removed rule stays active. If the agent later
   breaks it, `lint` reports `regressed` and offers the line back.

### What `lint` looks like

```
$ aptitude lint

CLAUDE.md                               38 rules · 2,140 tokens every session
  12:1  error    stale-ref       `scripts/deploy.sh` does not exist
  14:1  warning  ineffective     broken in 3 of 9 sessions where it applied → make it a hook
  21:1  warning  misplaced       applied in 11 sessions, all under db/ → move to db/CLAUDE.md
  27:1  warning  unneeded        held in 6 of 6 sessions without it (canary) → cut
  31:1  info     never-relevant  loaded in 44 sessions, never applied
  33:1  info     unchecked       no check covers this line
  40:1  info     collecting      2 of 5 observations so far

.claude/skills/pg-review/SKILL.md
  1:1   warning  unused-skill    listed in 40 sessions, never invoked

retired rules
  uses-pnpm     error  regressed  broken in 1 session since it was cut → restore
```

### Diagnostics

| Rule | Source | Meaning | Fix |
|---|---|---|---|
| `stale-ref` | static | Points to a file or command that does not exist | edit |
| `duplicate` | static | Same rule in two files | delete one |
| `unchecked` | static | No check covers the line | draft a check, or cut |
| `ineffective` | sessions | Rule was loaded and the agent broke it anyway | reword, or enforce with a hook or deny rule |
| `misplaced` | sessions | Only ever applies in one area | move to that folder's file |
| `never-relevant` | sessions | Loaded often, situation never came up | cut, or move to a skill |
| `unused-skill` | sessions | Listed often, never invoked | remove from the project or hide from the listing |
| `unneeded` | canary or lab | Agent does the right thing without the line | cut |
| `regressed` | sessions | A removed rule is now being broken | restore |
| `not-loaded` | sessions | A moved rule was not in context when its situation came up | move back |
| `missing` | sessions | The agent keeps hitting the same failure | add the suggested rule |

### Opt-in canaries

`unneeded` cannot come from watching alone, because the rule is always present. A user who
opts in lets aptitude leave a candidate rule out of a share of real sessions (default 20%,
*provisional*) and watch its check.

- Off by default. Enabled per repo, and per rule if wanted.
- Rules marked protected are never withheld. Lines that mention secrets, credentials,
  deletion or production are protected by default.
- At most a few rules are under canary at once.
- The first violation ends the canary and the rule is always loaded again.

Without canaries, `unneeded` comes only from `aptitude lint --update`, which runs scripted
tests with lines removed (the lab path, useful in CI and for areas nobody touches).

### `aptitude status`

One screen on the system itself: steering tokens per session over time (the headline
number), share of rules with a trusted check, evidence collected per rule, and how many
past cuts were later reversed.

### Guarantees

- Never edits steering without showing a diff first.
- Never sends session content anywhere. Evidence is counts, ids and hashes.
- The hook never blocks or fails a session.
- A verdict names the model and the exact text it was measured on, and expires when either
  changes.

### Out of scope for now

Dollar estimates, pooling evidence across a team, Kiro, and context waste that is not
steering (Bash output, tool listings). The log study found that waste is larger than
steering, but it is a different product.

---

## Part 2: Technical design

### 1. Sections: what a "rule" is

Parse each steering file with `pulldown-cmark` byte offsets into a tree: file → frontmatter →
heading sections → blocks → list items. A removal or move is a byte splice of the original,
so the rest of the file is unchanged.

- Never split a code fence, a heading from its section, or a "the following:" line from its list.
- Identity: `path#heading/path[~n]` plus a hash of the normalized text. Matching across
  edits: path, then hash, then fuzzy text match.
- Each section is classed as a **rule** (asks for behavior, can be checked) or **knowledge**
  (a repo map, a fact). Knowledge gets only `stale-ref`, `never-relevant` and `misplaced`:
  its value is saved exploration, which one developer's sessions are too noisy to measure.

### 2. Checks: tests that write themselves

A check is a test without a prompt:

```yaml
# .aptitude/checks/uses-pnpm.yaml
covers: "CLAUDE.md#tooling:item[2]"     # section id; hash stored in evidence
when:                                    # the situation the rule governs
  tool: Bash
  params: { command: "\\b(npm|pnpm|yarn)\\s+(install|add|i)\\b" }
expect:                                  # existing assertion syntax
  - tool: Bash
    called: false
    params: { command: "\\b(npm|yarn)\\s+(install|add|i)\\b" }
examples:                                # how the check proves itself
  pass: [ { tool: Bash, params: { command: "pnpm add zod" } } ]
  fail: [ { tool: Bash, params: { command: "npm install zod" } } ]
status: draft                            # draft → trusted
```

`when` reuses the assertion matchers, plus `paths:` (any call touching a glob) and
`prompt:` (regex on the user's request). `expect` is the existing assertion list, limited at
first to tool-call and `file_read` assertions, since real sessions have no before/after
snapshot.

**Generation.** `init` (and `lint` when it sees a new or edited rule) asks the grader agent,
which aptitude already drives, to draft the check and both example traces from the rule text.

**How a check earns trust**
1. *Examples run.* aptitude evaluates the check against its own `pass` and `fail` traces. A
   check that cannot fail its `fail` trace is rejected. No agent run needed.
2. *Backtest.* Run it over stored session summaries: `when` should fire sometimes, and
   `expect` should mostly hold where the rule was loaded. "Fires never" or "fails always" is
   flagged for review.
3. *Review.* Checks are files in the repo and arrive as a diff. A draft check produces
   `collecting` evidence but never drives `--fix` until marked trusted.

**Checks from sessions.** The log study found repeated failure-then-fix patterns are a real
signal (6 of 10 survived a hand check). The observer counts normalized error signatures and
proposes a rule plus its check as a `missing` diagnostic. Scripted tests can later be
captured the same way: a real session where `when` fired supplies the prompt.

### 3. Observer: evidence from normal use

A `SessionEnd` hook runs `aptitude observe --session <id>`. It must finish fast and swallow
its own errors.

1. Parse the session log with the existing parser (outcomes and subagents included).
2. Clean: drop duplicate lines by `uuid` (about 12% in resumed sessions), skip synthetic
   sessions (aptitude's own runs, and the stdout grader, which must stop writing into the
   repo's log folder).
3. Extract: steering files actually loaded and their hashes (the `instructions` attachment),
   the canary marker if any, skills listed and invoked, tool calls and paths touched.
4. For each check: did `when` fire (an *opportunity*), did `expect` hold, was the covered
   section loaded, was it withheld.
5. Append to the evidence store.

The raw logs are purged after about a month, so the store is aptitude's own.

**Evidence store.** Per section id and hash, per model: sessions loaded, opportunities,
held, violated, withheld-held, withheld-violated, the folders where opportunities occurred,
first and last seen. Local by default (`~/.aptitude/<repo>/`); a counts-only export can be
committed so evidence follows the repo between machines.

### 4. Verdicts

Each rule has a Beta estimate of "held when it applied", separately for loaded and withheld.
Thresholds are *provisional* and need a simulation before they are trusted:

| Verdict | Condition |
|---|---|
| `ineffective` | loaded, ≥5 opportunities, violation rate clearly above 20% |
| `unneeded` | withheld, ≥5 opportunities, all held (or 7 of 8) |
| `misplaced` | ≥8 opportunities, ≥90% under one folder, loaded far more often than applied |
| `never-relevant` | loaded in ≥30 sessions, 0 opportunities |
| `regressed` | any violation of a retired rule |
| `collecting` | anything short of the above |

Opportunities come from different tasks, which makes each observation noisier than a lab
run but more representative. A verdict is keyed to model id and text hash and is dropped
when either changes.

### 5. Reorganizing: context close to the code

Destinations, from most to least loaded:

1. root `CLAUDE.md` (every session)
2. a folder's `CLAUDE.md`, or a `.claude/rules/*.md` file scoped to paths
3. a skill (only its description loads until invoked)
4. a reference file inside a skill
5. a hook or permission deny rule (enforced, costs no context)
6. deleted

`--fix` picks the destination from the evidence: the folder where opportunities occurred
for `misplaced`; a skill for a block tied to one kind of task; a suggested deny rule for
`ineffective` rules of the "never touch X" kind (suggested only, settings are not edited).

After a move, the observer verifies it: when the rule's `when` fires, was the moved text in
the loaded instructions? If not, `not-loaded`.

### 6. Lifecycle: how the system checks itself

```
active ──opt-in──▶ canary ──held──▶ retired (check stays, watches forever)
   ▲                  │                    │
   └──── violation ───┘◀──── regressed ────┘
```

A cut is the same thing as a canary at 100%, and the check is free to evaluate, so it is
never deleted. That is the safety net for model updates in both directions.

Self-checks, all shown in `aptitude status`:
- **Check validity**: example traces on every load; checks whose `when` never fires.
- **Control arm**: violations while the rule *is* loaded mean the rule or the check is weak;
  such a rule is not eligible for `unneeded`.
- **Reversal rate**: share of applied cuts later marked `regressed`. If it climbs, the
  thresholds are too loose.
- **Staleness**: verdicts older than the current model or text.

### 7. Canary mechanics

From the proof of concept on Claude Code 2.1.332: CLAUDE.md is loaded before any hook runs,
so a hook can add text but not remove it.

- A rule entering canary moves out of CLAUDE.md into `.aptitude/canary/<id>.md`.
- A `SessionStart` hook picks each rule's variant, records it by session id outside the
  repo (temp file then rename), reuses it on resume and compaction, and injects the text
  plus a marker line as additional context. Both arms go through the hook, because injected
  text sits in a different place than CLAUDE.md and may carry different weight.
- No file in the working tree changes per session, so concurrent sessions and crashes need
  no cleanup. The marker in the session log confirms the variant afterward.
- When the canary ends, the rule goes back into CLAUDE.md or is retired.

### 8. Lab path (kept, optional)

`aptitude lint --update` runs scripted tests with sections removed, using the search design
from the earlier research (remove everything first, then whole sections, stop early). It
feeds the same evidence store. It covers CI, impatient users, and code nobody is touching.

### 9. Build order

| Phase | Contents | User-visible result |
|---|---|---|
| 0 | Section tree, evidence store, observer hook, log cleaning, grader fix | — |
| 1 | Checks (`when`/`expect`/examples), generation, `init`, static rules, `lint` | `stale-ref`, `duplicate`, `unchecked`, `collecting` |
| 2 | Passive verdicts, `status` | `ineffective`, `misplaced`, `never-relevant`, `unused-skill` |
| 3 | `--fix` (delete, move), retired checks, move verification | `regressed`, `not-loaded` |
| 4 | Opt-in canaries | `unneeded` from normal use |
| 5 | `lint --update`, `missing` proposals, capturing scripted tests | lab evidence, new rules |

### 10. Risks and open questions

- **Generated check quality** is the largest risk. A wrong `when` or `expect` produces
  confident wrong verdicts. The example traces, backtest and review exist for this; whether
  they are enough is unknown until tried on real steering files.
- **Evidence accrues slowly for one developer.** The log study saw about 50 interactive
  sessions in five weeks across nine repos. Many rules will stay at `collecting` for weeks.
- **Canary unknowns**: whether injected text binds as strongly as CLAUDE.md, whether
  subagents receive it, the 10,000-character cap, interactive sessions. All untested.
- **To verify in the Claude Code docs**: path scoping for `.claude/rules` files, how
  folder-level CLAUDE.md loads show up in the `instructions` attachment, and the
  `SessionEnd` hook's input.
- **The log format is not a public contract.** The observer needs versioned fixtures like
  the parser has for 2.1.332.
- **Knowledge lines** get no "needed" verdict in this design.
