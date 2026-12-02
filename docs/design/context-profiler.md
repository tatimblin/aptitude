# PRD: Context profiler

Status: superseded by `steering-lint.md`.

## 1. Summary

`aptitude prof` turns the Claude Code sessions you already have into a profile in the
**pprof file format**: what context was loaded, what it cost, and which steering lines
guided which tool calls. Three tools read that one profile:

- a **viewer** that annotates CLAUDE.md and skills line by line in the editor,
- a **linter** that reports problems in CI,
- a **rearranger** that proposes cuts and moves (profile-guided optimization for context).

Before anything is applied, the existing aptitude test runner checks that behavior is
unchanged (the **gate**). Standard pprof tooling (`go tool pprof`, flame graphs, Grafana
Pyroscope) works on the profile without any aptitude code.

## 2. Problem

People write a CLAUDE.md or a skill, it seems to work, and it grows. They cannot see:

- which lines the agent actually acts on, and which it never needs,
- which lines apply only in one part of the repo but load in every session,
- which rules are loaded and broken anyway,
- what all of it costs, next to the much larger costs from tool output and listings.

Evidence from this machine's logs (proofs of concept, Nov 2026):

- Steering files are about 3% of context cost. Bash output is 39%, harness listings 25–29%
  of each context's first prompt. Cost is concentrated: the top 10% of items carry 78% of
  token-turns.
- Of 138 advertised skills, 7 were invoked.
- In `~/repos` memory, 2.5 of 22 bullets applied per session on average.
- Hand-linting the real steering found about 26 issues, mostly stale facts.

## 3. Goals and non-goals

Goals

1. Show where context goes and what it guides, from normal use, at no extra agent cost.
2. Make every steering line answer: what does it cost, when does it apply, what did it
   guide, was it followed.
3. Turn that into concrete, reviewable edits: cut, move closer to the code, split into a
   skill, or enforce with a hook.
4. Never apply an edit that changes behavior without the gate passing.
5. Use a standard format so existing profiling tools work for free.

Non-goals

- Explaining model internals. "Guided" means deterministic evidence in the log, not what
  the model attended to. No LLM decides attribution.
- A general token-cost dashboard. Cost per session, day or model is covered by other tools.
- Uploading anything. Profiles stay local unless the user shares them.

## 4. Users

- **Steering author**: maintains a repo's CLAUDE.md or `.claude/` folder.
- **Skill author**: maintains a skills repo; wants to know which parts of a skill do work.
- **Team lead**: wants a merged view across developers without sharing session content.

## 5. User experience

### 5.1 First run

```
$ aptitude prof record                 # reads existing logs for this repo
recorded 31 sessions (2,140 tool calls) → .aptitude/prof/2026-11-29.pb.gz

$ aptitude prof top
 token-turns    share   item
    41.2M      38.9%   tool_output › Bash › sed -n
     9.8M       9.3%   harness › skill_listing (106 skills)
     6.1M       5.8%   file_read › src/fluent/builder.rs
     2.9M       2.7%   steering › CLAUDE.md
```

No setup and no agent runs. Raw logs are purged after roughly five weeks, so an optional
`SessionEnd` hook (`aptitude prof hook install`) records each session as it ends.

### 5.2 Annotated steering (`list` and the viewer)

```
$ aptitude prof list CLAUDE.md
 tokens  loaded  applied  guided  broken   line
     18      31       12      42       0      3  Use pnpm, never npm
     25      31        9       9       3      4  Run make check before finishing
    140      31        0       0       -      9  ## Architecture overview
     30      31        2       2       0     21  Migrations need a lock audit
                                                  (applied only in db/)
```

The viewer shows the same numbers in the editor gutter, like a coverage report. Hover
shows the evidence: the calls, sessions and evidence kind. Lines that never applied are
greyed out. Diagnostics from the linter appear inline.

### 5.3 Linter

```
$ aptitude lint
CLAUDE.md
   9:1  info     never-applied  loaded in 31 sessions, never applied        (profile)
  21:1  warning  misplaced      applied 2/2 times under db/ → db/CLAUDE.md (profile)
   4:1  warning  ineffective    broken 3 of 9 times it applied → hook      (profile)
  12:1  error    stale-ref      `scripts/deploy.sh` does not exist          (static)
  17:1  warning  prose-deny     "never run wrangler deploy" → deny rule     (static)
```

Exit code, inline ignores with a reason, rule severities in `.aptitude.yaml`, SARIF output.

### 5.4 Rearranger

```
$ aptitude arrange
3 proposals
  1. move  CLAUDE.md:21-24  → db/CLAUDE.md       saves ~30 tokens in 29 of 31 sessions
  2. split CLAUDE.md:40-71  → skill "release"    saves ~410 tokens per session
  3. cut   CLAUDE.md:9-14                          saves ~140 tokens per session
apply with: aptitude arrange --apply 1,2        (runs the gate first)
```

### 5.5 Diff between steering versions

```
$ aptitude prof diff --base 2026-11-01.pb.gz 2026-11-29.pb.gz
```

Or with standard tools: `go tool pprof -diff_base old.pb.gz new.pb.gz`.

## 6. The profile format

The file is a standard pprof `Profile` (gzipped protobuf, `profile.proto`). aptitude
writes one profile per session and merges them on read, the way pprof already does.

### 6.1 Sample types

Every sample carries all values; unused ones are zero.

| `sample_type` | Unit | Meaning |
|---|---|---|
| `token_turns` (default) | tokens | Item tokens × API calls it stayed in context |
| `tokens` | tokens | Item size when it entered context |
| `loads` | count | Times the item entered context |
| `applied` | count | Times a steering line's situation came up |
| `guided` | count | Tool calls with evidence they followed the line |
| `broken` | count | Tool calls that broke the line while it was loaded |

### 6.2 Stacks

Frames run from the agent down to the item. Names are deterministic, built from the
source of the item, never generated. Large blocks get the same kind of name as small ones.

```
main › steering › CLAUDE.md › #Tooling › CLAUDE.md:3
main › tool_output › Bash › cargo test
main › file_read › Read › src/fluent/builder.rs
main › harness › skill_listing
subagent:Explore › tool_output › Bash › sed -n
```

- Steering lines are pprof `Function`s named by section path (`CLAUDE.md#Tooling`) with
  `filename` set to the repo-relative file and `Line.line` set to the line number. That
  makes `pprof -list CLAUDE.md` annotate the real file from the repo root.
- Section names are stable across edits (heading path plus a tie-breaker), so diffs at
  `-granularity=functions` line up even when line numbers move.
- Bash commands are normalized (command plus subcommand, arguments dropped). Paths are
  relative to the workdir.

### 6.3 Labels

`session`, `model`, `claude_version`, `steering_hash`, `agent_type`, `dir` (folder a call
touched), `evidence` (cited, skill, hook, matched), `call_id`. These support standard
filtering (`-tagfocus dir=db/`), label frames (`-tagroot session`) and lookups from the
viewer back to the session log. Content is never stored; the viewer reads it from the
local log by `call_id` when it is still there.

### 6.4 Evidence for `guided`, `applied`, `broken`

Deterministic only, strongest first:

1. **cited**: the agent's text refers to the rule or the file it came from.
2. **skill**: a skill was invoked; its SKILL.md lines guide the calls that follow.
3. **hook**: a hook or permission decided the call (log field, or Claude Code's
   OpenTelemetry `tool_decision.source`).
4. **matched**: the call acts on what the rule names (command, path, tool), with terms
   that appear in most sessions filtered out. About 80% accurate on a 10-case hand check.

`applied` uses the same matching to decide that a line's situation came up. `broken` needs
the rule's polarity ("never npm" and an `npm install` call).

### 6.5 Metadata

`comment`: aptitude version, source log paths, token calibration. `doc_url`: link to this
format's docs. `time_nanos` and `duration_nanos`: session start and length.

## 7. Components

| Component | Command | Reads | Writes |
|---|---|---|---|
| Recorder | `aptitude prof record`, hook | session logs, steering files | `.pb.gz` per session |
| Built-in views | `prof top`, `prof list`, `prof diff` | profiles | text |
| Viewer | `aptitude lsp` | profiles, lint results | editor diagnostics, inlay hints, hovers |
| Linter | `aptitude lint` | profiles, repo, steering | diagnostics, SARIF, exit code |
| Rearranger | `aptitude arrange` | profiles, steering | proposed diffs |
| Gate | `aptitude gate` | tests, proposed diff | pass or fail per task |

### 7.1 Recorder

- Parse with the existing session parser (outcomes, subagents). Drop duplicate lines by
  `uuid` (about 4% of lines). Skip synthetic sessions, including aptitude's own runs.
- Steering content comes from the log's `instructions` attachment, so each session is
  attributed to the exact text that was loaded, and its hash becomes `steering_hash`.
- Token sizes: characters divided by about 2.35, calibrated against `usage` per session
  (the proof of concept matched logged usage within about 6% overall). Thinking text is
  mostly hidden in logs and is left out.
- Context lifetime ends at session end or compaction.

### 7.2 Linter rules

Profile rules: `never-applied`, `misplaced`, `ineffective`, `heavy` (high token-turns per
guided call), `unused-skill`. Static rules: `stale-ref`, `stale-fact` (claims checked
against the repo), `duplicate`, `prose-deny` (a "never X" that a permission rule could
enforce), `wrong-scope`, `overlong`. A profile rule needs a minimum number of sessions
before it reports anything.

### 7.3 Rearranger

Placement follows the profile, the way profile-guided compilers place hot and cold code:

| Evidence | Proposal |
|---|---|
| Applies only under one folder | move to that folder's CLAUDE.md |
| Applies rarely, to one kind of task | split into a skill |
| Never applies over N sessions | cut |
| Broken while loaded, "never X" form | suggest a permission or hook |
| A tool output is heavy | suggest a quieter command |

Each proposal is a typed edit applied by code, never an LLM rewrite of the file. Moves and
cuts change behavior only if the profile is wrong, so `--apply` runs the gate first.

### 7.4 Gate

`aptitude gate <diff>` runs the repo's aptitude tests with the current and proposed
steering. It judges each task separately (pooling hid a broken task 47% of the time in
simulation), caches the baseline, and sets flaky tasks aside. Without tests for the
affected lines, the gate reports "unverified" and the user decides. Replay of captured
past tasks can supply tests later.

## 8. Privacy

Profiles hold names, counts, hashes and labels. They never hold file contents, prompts or
tool output. Merging profiles across a team shares only that.

## 9. Success metrics

- Time from install to first `top` and `list` output: under one minute, from existing logs.
- Share of steering lines with profile evidence after a month of normal use.
- Hand-checked precision of `guided` and `applied`: at least 80%.
- Steering tokens per session after accepted proposals, with gate pass rates unchanged.
- Share of applied proposals later reversed: under 10%.

## 10. Milestones

| # | Scope | Result |
|---|---|---|
| 0 | Prototype: Python script writes a pprof file from this repo's logs; open in `go tool pprof` | Format and views validated |
| 1 | Recorder in Rust, `prof top/list/diff`, hook | Profiles from normal use |
| 2 | Linter (static plus profile rules) | `aptitude lint` in CI |
| 3 | Viewer (`aptitude lsp`) | Annotated steering in the editor |
| 4 | Rearranger plus gate | Reviewed, verified cuts and moves |

## 11. Risks and open questions

- **pprof assumptions to verify in milestone 0**: profiles without addresses but with a
  `Mapping` marked `has_functions`, `-list` on non-code files, `-granularity=functions`
  diffs across edited files, and which flame-graph viewers read the format.
- **Matching accuracy**: `applied` and `guided` rest on matching at about 80%. Wrong matches
  produce wrong diagnostics; the hover must always show the evidence.
- **Knowledge lines** (repo maps, facts) are rarely cited or matched, so they will look
  unused. They need their own treatment, probably static checks only.
- **Sample size**: one developer has few sessions per repo, so profile rules will often
  wait for more data.
- **Log format** is not a public contract. The recorder needs versioned fixtures.
- **Existing aptitude bug**: the stdout grader writes its sessions into the repo's log
  folder, which pollutes profiles. Fix before milestone 1.
