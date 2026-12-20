# aptitude profile

What your steering costs, and what the agent actually uses. Like pprof for context: it
counts, it does not judge.

```
aptitude profile [path] [--runs | --sessions <glob>] [--since 14d] [--files] [--json]
                 [--installed [--show-projects]] [--pprof <out.pb.gz> [--pprof-base <ref>] [--pprof-split <label>]]
                 [--flamegraph <out.svg> [--flamegraph-base <profile.pb.gz>]]
aptitude flamegraph <profile.pb.gz> [--base <profile.pb.gz>] [-o <out.svg>] [--sample <type>] [--full]
```

Without session logs you get the static view: every steering source, its load mode
(`always`, `on_read <dir>/`, `path_glob`, `on_invoke`, `on_demand`, `unknown`) and its
token cost. When logs exist, the same tables gain measured columns.

## Data

Both sources are optional and merged (the header shows how many of each):

- **Your sessions**: `~/.claude/projects/<realpath of the repo, non-alphanumerics → '-'>/*.jsonl`
  plus the dirs of the repo's own worktrees (`<repo>/.claude/worktrees/*`), with
  `subagents/*.jsonl`. `--sessions <glob>` reads those files instead.
- **aptitude runs**: the `session_log` of each `.aptitude/runs.jsonl` ledger entry. If no
  entry points at an existing log, a fallback scans the other project dirs and keeps only
  sessions whose cwd is inside the repo (for example, sessions started in a subdirectory).
  Runs in temp workspaces are attributed through the ledger only. `--runs` reads only this
  source.

`--since` filters by log modification time. Claude Code keeps logs about five weeks.
`ledger: false` in `.aptitude.yaml` stops aptitude from writing the ledger.

## Report

All tokens are estimates (`chars / steering.chars_per_token`).

### Findings

With logs, the report starts with findings: facts that point at a steering line.

```
findings (41 sessions: 12 yours, 29 runs)
  failed calls by steering line (162 failed calls in all; each on one line, a compound command on its first part's):
    skills/local-routine/SKILL.md:70  5 denied in 4/41 sessions (variable set at :53 (lint: needs-approval))  `D=skills/local-routine; claude plugin …`
        also: :77 (same calls, counted once on this line)
        [This Bash command contains multiple operations. The following part requires approval: …]
    skills/refresh-calendar/SKILL.md:119  5 denied in 3/41 sessions (incl. 5 from older versions; variable set at old line 76, removed since)  `SKILL_DIR=…`
    skills/x/SKILL.md ## Resolving script paths (line removed since: `SKILL_DIR=/abs…`)  2 denied in 2/41 sessions  `SKILL_DIR=…`
    + 14 more lines with 31 calls (--files or --json lists all)
    + 119 calls traced to no line (no match, or a tie)
  permission prompts you answered, by steering line (6 approved in all):
    skills/x/SKILL.md:30  4 prompts (approved once) in 2/41 sessions  `python3 scripts/x.py add`
  costliest always-loaded sections (weighted tokens):
    CLAUDE.md ## Architecture  254k  (effect: untested → aptitude run --without CLAUDE.md:160)
  skill files never opened: skills/volo-sports/references/auth.md (0/3 invocations)
```

- **Failed calls**: denied or errored tool calls, on the line the call was traced to (the
  hot-line attribution below: the unique best-matching line in context). Per line: denied
  and errored counts, the sessions they happened in, the most frequent command (the
  session's cwd written as `.`), and in brackets the most frequent reason: the first line of
  the tool result, which for a denial is Claude Code's message (for an error, the line
  after `Exit code N`). The header counts every failed call, traced or not.

  One call is one failure. A compound command (`a; b | c && d`) is matched per simple
  command, each part on its own line, but the call is counted once: on its first part's
  line (primary), with the other parts' lines under it as `also: :77` (with a count when
  only some of the row's calls had that part). So the rows, the `+ N more lines with M
  calls` line and the `+ K calls traced to no line` line add up to the header's total.
  (pprof's `actions` and `denials` count the call on every part's line: a line view, not
  a count of calls.)

  The `needs-approval` note names the lint finding that predicted the calls, only for
  calls that exhibit its construct (they set a variable they use, run two `cd`s, ...; or
  the denial reason is that construct's): `lint: needs-approval` when the finding is on the
  row's line; for a variable the docs set on another line, `variable set at :53 (lint:
  needs-approval)`, or `variable set at old line 76, removed since` when the version the
  sessions saw set it on a line the working tree no longer has. A call written without the
  construct (an absolute path, no variable) never inherits its line's finding. `N: ` before
  the note when it covers only N of the row's calls.

  Run evidence (`run`, `analyze`) names a denied Bash call's prescribing line with the
  same function (`src/steering/prescribe.rs`), over the same docs (a skill's `SKILL.md`
  once invoked, a doc once read, each in the version the session log shows), with the same
  tie rule (a tie names no line) and the same `also` and `needs-approval` notes, so the
  two never name different lines for one call.
- **Permission prompts you answered**: calls whose `permissionDecision.source` says the user
  approved them (`user_temporary`, once or for the session; `user_permanent`, saved as a
  rule). Rejections count as failed calls. Calls allowed by a rule, the permission mode or
  the classifier (`source: config`) are not prompts.
- **Costliest always-loaded sections**: each always-loaded file's residency in weighted
  tokens (`weighted_cost` below), split over its sections by token share. Sections are cut
  at the top heading level, or the next one when the top level is a single title. `effect`
  is the largest measured `run --without` effect of an item in the section; untested
  sections name the `run --without` command for their largest item.
- **Skill files never opened**: files of an invoked skill that no invocation's turn opened.

Older versions: line numbers are only meaningful against the text the session saw, so calls
are matched against that text and each hit is mapped onto the working tree's file through a
line diff. The text, best source first: the logged `instructions` / `nested_memory` content
for loaded files, the injected body for SKILL.md (frontmatter stripped, `ARGUMENTS:`
dropped; numbered as the file of the commit whose body it is, else as if after the working
tree's frontmatter, so `old line N` is a line of the file), a successful `Read` result for a markdown file (a ranged read gives a slice); else
git: a commit whose blob has the logged content's hash, or, when nothing was logged and the
file was modified after the session began, the file at the newest commit before it began (an
inference: `via_git_time` in `--json`). A line unchanged since lands on its current line, and
the count says `(incl. N from older versions)`. A line changed or deleted since never lands
on a current line: it is named as `(line removed since: `<old line>`)` under its nearest
enclosing heading that survives. A version whose text is unknown is counted under
`(older version of <file>)`.

Each list shows its top 5 (by calls, then sessions); `--files` prints all of them before the
file table, and `--json` has them all under `findings`.

### Tables

1. **Steering files**: every non-skill source (CLAUDE.md, rules, AGENTS.md, settings) with
   kind, declared load mode and tokens, always-loaded first. With logs: sessions it loaded
   in, sessions it loaded at startup, times it entered context (re-attachments after
   compaction count), and a `!` note where declared and measured disagree, e.g. `declared
   on_demand; loaded at startup in 14/14 sessions` or `declared always; loaded in 3/5
   sessions`. Files from outside the repo that the logs show loading are added at the end
   (`~/` for home files, `workspace:` for run-workspace files not found in the repo).
2. **Skills**: per skill of the repo, listing tokens (loaded in every session), SKILL.md
   tokens (loaded on invoke), markdown files with their tokens (on demand) and other files.
   With logs: sessions whose `skill_listing` named it, sessions it was invoked in, Skill
   calls, how often it was the first skill invoked in its session, median injected tokens,
   transitive tokens (skills invoked later in the same turn, per invocation) and which
   skills those were. Skills outside the repo that were invoked get a row too.
3. **Skill files** (with logs): per skill that was invoked, which of its files the turn
   after the Skill call opened (Read, Grep on the file, Bash reads, Bash execution of the
   script), how often each was the first opened, and by which means. A Bash read is a
   reader command (`cat`, `head`, `sed`, `grep`, ...) with the file as a literal operand, or
   a Bash result that shows a markdown file of the skill however the command named it
   (`R=dir; cat $R/x.md`, `cd dir && for f in *.md; do cat "$f"; done`): at least half of
   the file's distinct lines of 16 or more characters (and at least 3 of them) appear as
   whole lines of the output. Half, not all, because Claude Code cuts a long Bash result in
   the middle. A grep hit or a `head -5` shown that way is not a read; with a literal path
   the command itself still counts it. Only the hashes of the output's lines are kept. Files never opened are
   named (or counted, past five). SKILL.md is injected on invoke, so it is never listed as
   "not opened". `__pycache__/` and `*.pyc` are skipped everywhere. The turn ends at the next
   user prompt or the next invocation of the same skill.

The last line is the always-loaded total: always-loaded files plus skill listings.

The hot-line attribution (the findings, and pprof's `actions` and `reads`, below) considers
only Bash and the path tools; a call is traced when one line is its unique best match, and
the rest are ties (two or more lines matched equally) or no match. How many were traced is
in `--json` (`hot_lines`) and in the pprof comment, e.g. `hot lines: 62 of 112 tool calls
traced to a steering line (15 ties, 35 no match)`.

Tokens charge each session for the text it had, not the working tree's: each time a steering
file's text entered a session's context (a load, a skill invocation, a read), the version it
had is found as for the findings (see Older versions above), and pprof's `tokens` count that
version's lines. A line unchanged since counts on its current line; a line added since costs
that session nothing; a line changed or deleted since counts on a `(removed since)` frame
under its nearest surviving heading, with the old line as its leaf (its tokens estimated
from its text). Only a version whose text is unknown (no logged copy, no commit with its
hash) is charged as the working tree's. The text report's header, `--json` (`charged_text`:
`{entries, other_version, on_current, on_current_sessions, on_current_files}`) and the pprof
comment say how many entries were charged as another version and how many fell back to the
working tree's text, e.g. `25 entries, each charged as the version the session had: 15
another version than the working tree's, 0 of unknown text charged as the working tree's`.
So two arms run on two versions of a skill and profiled against one checkout differ in
`tokens` exactly by the lines that differ.

`--files` lists every steering file (`path kind load tokens items`), plus a `used` column
with logs: `loaded in N/M sessions`, `invoked N times` (SKILL.md) or `opened in N/M
invocations` (skill files). With logs, all findings come first.

`--json` prints the summary above (sources, skills, skill files, totals, session counts),
not the item model. With logs it adds `hot_lines`: `{considered, traced, ties, no_match}`,
and `findings`: `{sessions, failed_calls, failures, prompted_calls, prompts,
costly_sections, unopened}`, each line entry with `path`, `line` (`null` for a removed line
or an older version), `removed` (`{heading, heading_line, text}`, for a removed line),
`calls`, `from_older`, `via_git_time` (when not 0), `denied`, `errored`, `sessions`,
`decided_by`, `example`, `reason`, `also` (other parts' lines → calls) and `lint` (the
`needs-approval` note → calls); `failed_untraced` and `prompted_untraced` count the calls
traced to no line.

## Other projects (`--installed`)

`--installed` also scans every other project's session logs for invocations of this repo's
skills. An invocation counts when its "Base directory for this skill:" path

- canonicalizes into one of the repo's skill dirs (the repo itself, or a symlink such as
  `~/.claude/skills/<name>` → the repo), or
- lies in the plugin cache (`~/.claude/plugins/cache/<marketplace>/<plugin>/...`, a copy,
  not a link), names a repo skill (`skills/<name>`, `.claude/skills/<name>` or
  `plugins/<name>/skills/<name>`), and its `SKILL.md` is byte-identical (git blob hash) to
  the repo's SKILL.md in the working tree, at HEAD, or at one of its last 500 commits
  (renames followed). A cached copy named after no repo skill is compared against every
  skill. The header reports these as `<skill>: N invocations via plugin cache (matches
  repo@<sha>)`; copies that name a repo skill but match no version are counted, not used.

Paths under a cached copy are mapped back to the repo skill, so its skill-file table fills
in. Only skill invocations and skill-file opens are kept, in aggregate; no prompt text is
read into the report, and projects are named only with `--show-projects`.

## Annotated steering diff (`--annotate`)

Patch coverage for steering: the diff of a steering PR, with what the agent did on each line
before and after the change. For a reviewer of a steering change.

```
aptitude profile [path] --base <ref> --annotate[=text|md|svg] \
    [--base-sessions '<before glob>'] [--sessions '<after glob>']
```

- `--base <ref>`: the diff's old side. Files are the steering sources (either side's model)
  changed since `<ref>`: committed, staged, unstaged and untracked, as `lint --base` reads
  them. `<ref>`'s tree is extracted to a temp dir (the working tree is never touched).
- `--base-sessions`: sessions that ran on `<ref>`'s steering (the **before** column),
  attributed against `<ref>`'s tree. Without it the column is empty.
- `--sessions` (or the repo's default logs, like the rest of `profile`): sessions on the
  working tree's steering (the **after** column), attributed against the working tree.
- Output goes to stdout: `text` (the default), `md`, `svg`, or JSON with `--json`
  (`--annotate --json`; `--annotate=md --json` is an error). Not with `--files`.

Each changed hunk shows with 2 lines of context, plus every unchanged line something landed
on in either arm; the lines between collapse to `⋮ N unchanged lines`. Each line carries
what was attributed to it in each arm:

- the [subagent dispatches](#subagent-dispatches), grouped as `N× <requested> → <model
  family it ran on>`: `10× not set → opus` (the call set no model), `5× model: sonnet` (it
  set one and ran on it), `model: sonnet → opus` (it set one and ran on another);
- the tool calls traced to the line (its hot-line hits, main agent and subagents), grouped
  by tool and short shape: `12× Bash: git diff` (a Bash part's command and subcommand, or
  the script it runs: `ab.sh`, `local_routine.py add`), `2× Read: skills/x/t.md` (a path
  tool's repo-relative target). A compound command counts once per line its parts land on.

Dispatches come first, then tool calls, most first. The before column is numbered by the
old text, the after column by the new.

An added line with dispatches or tool calls is a hit; the other added lines of that block
show `↑ same block`. A block whose added lines have nothing attributed after is
**untraced**: no dispatch or tool call was placed on it. That is not "ineffective": a call
lands on the one line that best names it (a `model:` line, the `subagent_type`, the
command), and a paragraph of prose can work through another line. Dispatches that landed on
no line go in a note under the file when their session had only that changed file in
context, else under the whole annotation, as do dispatches on files outside the diff. Tool
calls on no line are not noted (most calls name no steering line).

The header: sessions, dispatches and tool calls traced to a steering line (anywhere in the
repo) per arm; dispatches that set a model (before → after, of all dispatches); changed
blocks with anything attributed after (blocks with added text); after-dispatches and after
tool calls on changed lines (a call counted once however many changed lines it hit); and
dispatches on no line per arm. Per file: sessions with it in context (loaded, invoked or
opened) per arm.

```
steering diff HEAD (d4b6d3b) → working tree · 15 sessions before, 15 after · subagent dispatches: 25 before, 25 after · tool calls on a steering line: 41 before, 39 after
dispatches that set a model: 0/25 before → 25/25 after
changed blocks with anything attributed after: 1 of 2 · on changed lines after: 10/25 dispatches, 0/39 tool calls
dispatches on no line: 0 before, 3 after

skills/requesting-code-review/code-reviewer.md   in context: before 10/15 sessions, after 10/15
before              after                              old  new
10× not set → opus  .                                    8    8   Subagent (general-purpose):
.                   .                                    9    9     description: "Review code changes"
.                   5× model: opus, 5× model: sonnet         10 +   model: [MODEL — REQUIRED: choose per ...
.                   ↑ same block                             11 +          Model Selection; an omitted model ...
                                                                  ⋮ 17 unchanged lines
9× Bash: git diff   12× Bash: git diff                  29   32       git diff --stat [BASE_SHA]..[HEAD_SHA]
```

`md` is the same as a fenced `diff` block per file (GitHub colours it), with annotation
lines under the line they belong to: `# before: …` and `! after: …`, and one
`! after: untraced — …` after an untraced block. The fence is longer than any backtick run
in the file. `svg` is a self-contained figure (no scripts, no fonts fetched): before and
after chips per line. Dispatch chips: colour = the model family it ran on (opus `#6a4ce2`,
sonnet `#257de0`, haiku `#008a17`), solid when the call set a model, dashed outline when it
did not. Tool-call chips: grey outline, square corners; at most 3 per cell, then `+N more`
(text, md and JSON list them all). A gutter bar per line (green: added line with something
attributed, amber: untraced, grey: unchanged line with something attributed); header
figures and a legend. All four forms are deterministic.

### JSON

`--annotate --json` prints the same content:

```json
{
  "base": "HEAD (d4b6d3b)",
  "summary": {
    "sessions": {"before": 15, "after": 15},
    "dispatches": {"before": 25, "after": 25},
    "dispatches_set_model": {"before": 0, "after": 25},
    "dispatches_on_no_line": {"before": 0, "after": 3},
    "tool_calls_on_steering": {"before": 41, "after": 39},
    "changed_blocks": 2,
    "changed_blocks_hit": 1,
    "after_on_changed_lines": {"dispatches": 10, "tool_calls": 0}
  },
  "files": [{
    "path": "skills/requesting-code-review/code-reviewer.md",
    "in_context": {"before": 10, "after": 10},
    "lines": [
      {"kind": "context", "old": 8, "new": 8, "text": "Subagent (general-purpose):", "mark": "attributed",
       "before": {"dispatches": [{"n": 10, "requested": null, "ran": "opus", "label": "not set → opus"}], "tool_calls": []},
       "after": {"dispatches": [], "tool_calls": []}},
      {"kind": "added", "old": null, "new": 10, "text": "  model: [MODEL — REQUIRED: …", "mark": "hit",
       "before": {"dispatches": [], "tool_calls": []},
       "after": {"dispatches": [{"n": 5, "requested": "opus", "ran": "opus", "label": "model: opus"}, …], "tool_calls": []}},
      {"kind": "gap", "lines": 17},
      {"kind": "context", "old": 29, "new": 32, "text": "    git diff --stat [BASE_SHA]..[HEAD_SHA]", "mark": "attributed",
       "before": {"dispatches": [], "tool_calls": [{"n": 9, "tool": "Bash", "shape": "git diff", "label": "Bash: git diff"}]},
       "after": {"dispatches": [], "tool_calls": [{"n": 12, "tool": "Bash", "shape": "git diff", "label": "Bash: git diff"}]}}
    ],
    "notes": []
  }],
  "notes": [{"arm": "after", "what": "on CLAUDE.md:2, outside the diff", "dispatches": […]}]
}
```

A line's `kind` is `added`, `removed`, `context` or `gap` (`lines`: unchanged lines
skipped); `old` / `new` are null on the side a line is absent from. `mark` is `hit` (added,
something attributed after), `same_block`, `untraced`, `attributed` (an unchanged or
removed line with something in either arm) or null. `requested` is null when the call set
no model; `ran` is the model family (`no log` without a subagent log). `in_context` is null
for an arm with no sessions.

## pprof

```
aptitude profile [path] [--installed] --pprof profile.pb.gz
                 [--pprof-base <ref>] [--pprof-split <label>]
go tool pprof -http=: profile.pb.gz        # from the repo root
```

`--pprof` also writes the profile as a gzipped pprof protobuf, from the same data as the
report: the steering model, plus whatever sessions were read (your sessions, ledger runs,
and other projects with `--installed`; nothing else), plus the run ledger for `effect`.
Without logs it is the static view. The text and `--json` output do not change. The
profile's comment (`-comments`, or the header of `-top`) carries the session counts and the
hot-line share. After writing, aptitude prints two `go tool pprof` commands: the web UI, and
`-list` of the file the top finding points at (by `denials`, `errors` or `prompts`).

### Stacks

Stacks go into the markdown the way pprof stacks go into functions, root first:

```
skill:local-routine › skills/local-routine/SKILL.md › # Local routines › ## Workflow › ### 3. Register it › ```bash …
skill:local-routine › skills/local-routine/SKILL.md › # Local routines › ## Hooks › → references/hooks.md › skills/local-routine/references/hooks.md › # Hook › …
skill:local-routine › (listing)
loaded › CLAUDE.md › # Project › ## Build › - Run `make check` before…
other › <file> › …
```

One frame per heading on the path to the item, named by the heading line; the leaf is the
item, named by its first ~50 characters: a bullet or paragraph by its first line, a table by
its header row, a code block by its first non-empty, non-comment line (`$ `-prefixed in a
`bash`/`sh`/`shell`/`zsh`/`console` block, e.g. `$ claude plugin details local-routine`). A heading's
own tokens sit on its frame. `(listing)` is the skill's listing entry (name + description,
line 1). `loaded` holds CLAUDE.md, rules, AGENTS.md and files from outside the repo that the
sessions loaded. `other` holds attributed lines of files placed nowhere else.

**Names.** pprof's UI takes frame names for Go, C++ or Java symbols: the flame graph would
shorten `skills/x/SKILL.md` to `SKILL.md`, show only `md` in a narrow box, and cut `(…)` or
`<…>` out of names with brackets. So in frame names every `.` is written as `․` (U+2024),
`::` as `∶∶` and the `/` of `/v2/` as `∕`; they look the same and names render whole in the
flame graph, `-top` and `-list`. A regexp `.` matches them (`-focus='SKILL.md'` works),
a literal `\.` does not. Each frame's `filename` is the real repo path.

**Lines.** Every frame of a repo file has `filename` = the repo-relative path. An item's
values are spread over its lines (by characters per line; the parts sum to the item's
value), one location per line of the same function, so the flame graph shows one box per
item while `-list` and the source view (run from the repo root) put a value on each
markdown line. `-list` matches function names (the headings and items), not files, so pick
a file's frames with `-show`, which also matches the filename:

```
go tool pprof -list . -show='skills/local-routine/SKILL\.md$' profile.pb.gz   # one file, per line
go tool pprof -list . -show='SKILL\.md$' profile.pb.gz                       # every SKILL.md
go tool pprof -list '^## Workflow$' profile.pb.gz                            # one heading
```

In the web UI, VIEW › Source does the same for the current focus. Scripts have no items:
their tokens are spread over their lines on the file frame. Hot lines and reads sit on their
exact line, mapped from the version the session saw (see Older versions above); a hit on a
line removed since sits on a `(removed since)` frame under its nearest surviving heading, at
the heading's line, and a hit from a version with unknown text on an `(older version)` frame
under the file.

**References.** A skill file reached through a reference is a child of that reference:
`SKILL.md › ## Heading › → references/x.md › references/x.md › …`, where the `→` frame is at
the reference line. With session logs, a file's opens are split by which reference line led
to each open (`attrib` edges); opens with no known reference stay directly under
`skill:<name>`. Without logs, a file hangs under the first reference to it in the model
(SKILL.md first, then the skill's other files in path order). Tokens are never counted
twice: each part carries tokens × its share of the opens, and the parts sum to the file's
total. When a file has several parts, its hot lines and residency sit on the part with the
most opens. Only references inside the same skill make edges. CLAUDE.md `@imports` are not
in the steering model, so they make no edges.

### Sample types

Pick one with `-sample_index=<name>` or the SAMPLE menu. Every sample carries all of them;
unused ones are zero. The profile says what each measures, one comment per type
(`measure:tokens=estimated steering tokens`, `measure:actions=tool calls traced to a steering
line`, ...; `go tool pprof -comments`), so a renderer need not guess from the name.

| type | unit | meaning |
|---|---|---|
| `tokens` (default) | tokens | item tokens × times the text entered context: loads for `loaded` files, invocations for SKILL.md, opens for other skill files (reads, not script executions), sessions listing the skill for `(listing)`. Each time counts the lines of the version the session had (see Tables, after the hot lines): a line added since not at all, a line removed since under `(removed since)`. Where nothing was measured (the static view; `loaded` files when only `--installed` sessions were read) the multiplier is 1. |
| `invocations` | count | Skill calls, on the `skill:<name>` frame. |
| `opens` | count | invocations whose turn opened the file, on the file frame (split across reference frames, see above). |
| `loads` | count | times a `loaded` file entered context, SKILL.md was injected, or the listing was shown. |
| `actions` | count | tool calls traced to the line that names them (script, subcommand, flag, path, command), any outcome. |
| `denials` | count | of those, denied. |
| `errors` | count | of those, errored. |
| `reads` | count | times the line was read: a `Read` covering it (whole file or `offset`/`limit`), a Bash read covering it (`cat`, `head`, `sed -n` of a literal path; a Bash result showing a skill file covers the lines from the first to the last it shows), a `Grep` content hit. |
| `prompts` | count | of the traced calls, those the user approved at a permission prompt (`decided_by` `user_once`, `user_session`, `user_permanent`). |
| `weighted_cost` | tokens | file tokens × API calls the file stayed in context after each load (to the session's end or the next compaction), in input-token equivalents: the first call writes the cache (×1.25), later ones read it (×0.1); spread over the file's items by their tokens. |
| `effect` | percent | for an item removed by `run --without`: \|as-is pass rate − variant pass rate\| × 100, pooled over the experiments (same test, steering hash and model) that have both arms. Only items actually tested get a value; num labels `n` (variant runs) and `n_as_is`. |
| `subagent_tokens` | tokens | raw tokens (every kind summed, no price weights) the subagent of a main-session `Agent`/`Task` call spent, with the subagents it started rolled in; on a `<family>.ran on <id>` leaf under the line that set the dispatch up (see Subagent dispatches). `tokens` never includes them. |
| `dispatches` | count | main-session `Agent`/`Task` calls, 1 each, on the same frames as `subagent_tokens`: what the agent did, whatever the subagent spent. |

`actions`/`denials`/`errors`/`reads`/`prompts` carry a string label `agent` (`main` or `subagent`).
`subagent_tokens` and `dispatches` carry `requested_model` (the call's `model`, `(inherit)`
when unset), `subagent_model` (the model the subagent ran on) and, when the call set one,
`subagent_type`; they are sample labels, not group labels (not in `--pprof-split`).
A call is attributed only when one line is its unique best match; the rest are counted, not
placed.

With session logs, a file never opened, a file never loaded and a skill never invoked still
appear, as a 1-token `(not opened)`, `(not loaded)` or `(not invoked)` leaf: a narrow sliver
rather than a missing box. Each marker is emitted once per profile, without labels, and only
when no session group used the file.

`effect` 0 means "tested, no change", and `-top` hides zero values. To list every tested
item, 0 included, with its runs: `go tool pprof -traces -sample_index=effect -tagfocus=n=1: profile.pb.gz`.

### Subagent dispatches

Each `Agent`/`Task` call of the main session is a dispatch. Its spend is its subagent's API
calls (`<session>/subagents/agent-<id>.jsonl`, tied to the call by the meta's `toolUseId`,
else by the main log's result line naming `toolUseResult.agentId`), once per message, with
subagents it started (`parentAgentId`, any depth) rolled in; messages a log repeats from its
parent's log and `<synthetic>` messages are left out. The model is the first real
`message.model` of the subagent's own log. Subagents' own dispatches are never separate rows.

A dispatch lands on the line of an in-context skill doc (SKILL.md, or a skill file once read)
that set it up. The call's text comes first: each block of those docs (a fenced block or a
paragraph) is scored by the word trigrams it shares with the call's `prompt` and
`description`. When one block shares the most, and at least 5, the dispatch was written from
it and lands there: on its best line by the scores below (a template's `model:` line), else on
its line that shares the most text. So a review dispatch whose prompt is the reviewer
template lands in that template, and a fix wave written from a "dispatch one fix subagent"
paragraph lands on that paragraph, not on the latest `model:` line in context.

Otherwise each line scores 4 for `model:` when the call sets a model, 2 for naming the call's
`subagent_type`, 1 for `Task tool` / `Agent tool`, 1 for `description:` (frontmatter
excluded). When the call sets a model, a paragraph about the model (the word `model`) scores
3 on its line that says it most, 4 when that line names the call's model or its family
(`opus`, `sonnet`, `haiku`): prose guidance such as "Specify the model explicitly on each
dispatch" is where a dispatch that sets a model came from, even without a `subagent_type`. A
fenced template that spells out a `prompt:` scores nothing when the call has a prompt of its
own (20 words or more) that does not share its text: that template was not used. The unique
best line wins; a tie goes to the doc the main agent read last when one of its lines is tied,
else (all tied lines in one doc) to the heading enclosing them all. With no match it lands on
the file (`(dispatch)` frame) when the main agent read exactly one skill file in that turn;
otherwise it is unattributed. The stack ends in
the model the call asked for › the model its subagent ran on, at the line. When the line is
not the one its item is named by (items are named by their first line), a `<line>: <text>`
frame under the item names it:

```
skill:requesting-code-review › SKILL.md › … › → code-reviewer.md › code-reviewer.md › … › Subagent (general-purpose): › 10: model: [MODEL — REQUIRED: choose per subagent-driv… › sonnet.requested › sonnet.ran on claude-sonnet-5-5
(unattributed dispatch) › inherit.requested (none: inherits session model) › opus.ran on claude-opus-5-5
```

The model frames are coloured by model family in the flame graph: opus violet, sonnet blue,
haiku green, `inherit` (the call set no model) yellow, anything else orange; every other
frame is pink. pprof colours a box by a hash of the "package" part of its name, so these
names carry a colour key: stored as `m181/opus.requested`, `m48/sonnet.ran on <id>`,
`m44/haiku.…`, `m87/inherit.…`, `m11/other.…`. The flame graph hides the `m<N>/` part; `-top`,
`-traces` and `-list` show it. The requested frame is `<family>.requested`, plus the model
when the call named more than the family (`haiku.requested claude-haiku-5-5`). To filter,
use the sample labels (`-tagfocus=requested_model=haiku`) or a regexp
(`-focus='haiku\.requested'`).

**Behavior view, before and after a steering change.** Profile each arm's sessions with a
`--label` that names it, then open both files at once: pprof merges them, and `-tagroot`
puts each arm under its own root frame, side by side.

```
aptitude profile ~/repos/skills-before --sessions 'before/*.jsonl' --label 'variant=A: before' --pprof A.pb.gz
aptitude profile ~/repos/skills-after  --sessions 'after/*.jsonl'  --label 'variant=B: after'  --pprof B.pb.gz
go tool pprof -http=: -sample_index=dispatches -tagroot=variant A.pb.gz B.pb.gz
```

With dispatches in the sessions, `--pprof` prints this command.

```
go tool pprof -http=: -sample_index=dispatches profile.pb.gz        # what was asked for, what ran
go tool pprof -http=: -sample_index=subagent_tokens profile.pb.gz
go tool pprof -top -lines -sample_index=subagent_tokens profile.pb.gz   # which line, which model
go tool pprof -http=: -sample_index=subagent_tokens -tagroot=subagent_model profile.pb.gz
```

The text report lists them in a `subagent dispatches` section (skill, `file:line`, requested
model, `(inherit)` when unset, the model it ran on, subagent tokens), and `--json` as
`dispatches`: `rows` (per spot and model), `unattributed`, `ties`, and `calls` (every
dispatch with its session, tool_use id, `requested`, `actual`, `tokens`, `usage` by kind,
`api_calls`, `agents` and `at`).

### Labels

Sessions are grouped by their labels, and each group's samples carry them as pprof string
labels: `origin` (`user`, `run`, `installed`), and for runs `test`, `arm` (`as_is`,
`without_context`, `variant`, `trigger`), `model` and `steering_hash`. The static view has no
labels but one: every sample, markers and the static view included, carries `repo`, the
repo's directory name (a codebase profile's flame graph title). `effect` samples carry
`origin=run` and `test`.

`--label KEY=VALUE` (repeatable) adds a string label to every sample of the file, the
unlabeled ones (markers, `effect`, the static view) included: use it to tell profiles apart
once merged (`go tool pprof A.pb.gz B.pb.gz`). `--pprof-split` accepts its keys. Keys are
letters, digits, `_` and `-`. Keys aptitude sets itself are refused: `origin`, `test`, `arm`,
`model`, `steering_hash`, `agent`, `requested_model`, `subagent_model`, `subagent_type`, `n`,
`n_as_is`, `repo`. (`arm` already holds `as_is` / `without_context` / … on runs; use `variant`, say.)

```
go tool pprof -tags profile.pb.gz                          # every label and its values
go tool pprof -http=: -tagfocus=arm=as_is profile.pb.gz   # only as-is runs
go tool pprof -http=: -tagignore=origin=installed profile.pb.gz
go tool pprof -http=: -tagroot=origin,test profile.pb.gz  # one pseudo-frame per label value at the root
go tool pprof -http=: -tagleaf=agent -sample_index=actions profile.pb.gz
```

`effect` sums across the samples shown: focus on one test (`-tagfocus=test=<path>`) to read
one experiment.

### Diffs

```
aptitude profile --pprof p.pb.gz --pprof-base main
go tool pprof -http=: -diff_base p.base.pb.gz p.static.pb.gz
go tool pprof -top -diff_base p.base.pb.gz p.static.pb.gz
```

`--pprof-base <ref>` also writes `<stem>.base.pb.gz`, the static profile of the steering at
`<ref>` (extracted with `git archive`, as `lint --base` does), and `<stem>.static.pb.gz`, the
static profile of the working tree. pprof matches frames by function name and file, not by
line, and headings and items are named by their text, so the diff shows token change per
heading and item even when lines moved. A renamed heading shows as one removed and one added.

```
aptitude profile --runs --pprof p.pb.gz --pprof-split arm
go tool pprof -http=: -diff_base p.arm-without_context.pb.gz p.arm-as_is.pb.gz   # what the steering adds
go tool pprof -http=: -diff_base p.arm-variant.pb.gz p.arm-as_is.pb.gz           # what the removed item adds
go tool pprof -top -sample_index=actions -diff_base p.arm-without_context.pb.gz p.arm-as_is.pb.gz
```

`--pprof-split <label>` (one of `origin`, `test`, `arm`, `model`, `steering_hash`) also
writes one file per value of that label, `<stem>.<label>-<value>.pb.gz` (`none` for groups
without it), for measured diffs between arms or models. `effect` is in the main file only.
For `arm`, aptitude suggests the two diffs above when both files exist; the `trigger` arm
comes from other tests (trigger files), so it is never paired with `as_is`.

### What is not measurable

- **Attention.** Session logs show what entered context and what the agent did, not what it
  read closely or weighed. `tokens` and `weighted_cost` are exposure, not
  influence.
- **Hot lines are acted-on instructions, not causes.** `actions` says a tool call matches the
  line that names it; the agent may have done it anyway. `reads` says the line was read.
- **`effect` is the only causal number**: it comes from runs with the item removed. It is as
  good as the runs behind it (`n`, `n_as_is`); a few runs give a coarse percentage.
- **Tokens are estimates** (`chars / steering.chars_per_token`), per item and per file; the
  per-line split is by characters.

## Flame graph images (`--flamegraph`)

```
aptitude profile [path] ... --flamegraph out.svg [--flamegraph-base base.pb.gz]
aptitude flamegraph new.pb.gz [--base base.pb.gz] [-o out.svg] [--sample TYPE] [--width PX]
                    [--title TEXT] [--names BASE,NEW] [--full]
```

`--flamegraph` writes the profile's flame graph as an SVG image, drawn by aptitude from the
same stacks as `--pprof` (it needs neither Go nor a browser), for a PR or a README. It works
with or without `--pprof`, and draws `tokens` at the default width and title. `aptitude
flamegraph` draws a `--pprof` file you already have, or the diff of two, without reading the
repo or any logs; it takes the drawing options (`--sample`, `--width`, `--title`, `--names`,
`--full`).

A before/after diff of a steering change, the way a PR shows it: profile each version's
sessions in its own checkout, then draw the diff.

```
aptitude profile ~/src/skills-main --sessions 'main/deploy-*.jsonl' \
  --label variant=main --label task=deploy --pprof main-deploy.pb.gz
aptitude profile ~/src/skills-pr --sessions 'pr/deploy-*.jsonl' \
  --label variant=pr --label task=deploy --flamegraph deploy.svg --flamegraph-base main-deploy.pb.gz
# or, from two existing profiles:
aptitude flamegraph pr-deploy.pb.gz --base main-deploy.pb.gz -o deploy.svg
```

![deploy: SKILL.md moved two step-specific sections into references/](profile-flamegraph.svg)

*A skill that moved its rollback and migration sections into `references/`: 6 sessions per
side. The moved text is gone from SKILL.md (blue, hatched: only in main); the reference read
in one session of six is new (orange, hatched: only in pr). `## Workflow` did not change, so
its items are not drawn.*

**What is drawn.** Root on top, as pprof draws it: `all` › `skill:<name>` › file › headings ›
item, with `→ <reference>` frames as in [Stacks](#stacks). Frames merge by name. Boxes show
their name and value (`1.78k`; in a diff `854 → 176 (−79%)`, or `0 → 35` for a box on one
side only) when they fit; else the name is cut with `…` and keeps its value when 8 characters
of it still fit; else the name alone, cut. Every box has a `<title>` tooltip with its whole
path and values, shown when the SVG is opened directly. The header is the title and the
totals; the footer band names aptitude and its version, what is measured, the session counts
per side and the colour key. Default width 1400 px; light background; labels in the system
monospace font, so they fit the boxes on any platform.

**Title.** `--title`; else the `task` label, else the test both sides share (its file stem),
else `<repo>: steering` from the `repo` label, else the skills (`deploy`, `deploy + 2 more
skills`) when `skill:` frames are at least half of the graph, else `steering`.

**Values.** `tokens` by default (`aptitude flamegraph --sample`: any [sample
type](#sample-types), e.g. `dispatches`, except `effect`, which it refuses: a pass-rate gap
does not add up across frames; read it with `run --stats`). The subtitle and footer say what
is measured from the profile's `measure:<type>=` comment, else `<type> (<unit>)` (profiles
from before this release, or another tool's). When the profile's comment gives its session
count (aptitude writes `N sessions`), values are per session, so arms with different run
counts compare directly. The static view and diffs where a side gives no count show totals,
and the footer says so. `tokens` is exposure (text that entered context), not what it cost
while it stayed there: with sessions the footer points at `--sample weighted_cost`.

**Counts.** A count type (`actions`, `dispatches`, `denials`, ...) is drawn as whole totals,
never `0.2` per session: `actions, total over 5 sessions`. In a diff whose sides ran
different session counts the base is scaled to the new side's, and the subtitle says so
(`totals (main scaled to 5 sessions)`).

**Unused files.** The 1-token `(not opened)`, `(not loaded)` and `(not invoked)` markers are
pinned to 10 px (all markers together at most a tenth of the width), near-white with a dotted
outline and a `∅`. Sibling subtrees that are only markers merge into one box, `(not opened:
74 files)` drawn as `∅74`, its tooltip listing the files. The footer counts them: `∅ never
opened: 74 files · never invoked: 11 skills`.

**Diff width.** pprof's `-diff_base` draws each box as base + new: unchanged text is twice as
wide and the total reads near 200%. A Gregg-style differential graph draws only the new
profile, so text that was removed disappears. Here a box is as wide as the larger of its two
sides' own value, plus its children: unchanged text is drawn once at its size, removed text
at its base size, added text at its new size. A block moved from SKILL.md to a reference shows
twice, gone from one place and new in the other.

**Diff colour.** The change of a box's total, relative to the larger side: blue = fewer than
the base, orange = more, gray = unchanged (under 0.5%); the deeper, the larger the change. A
box on one side only is hatched. Blue and orange, not pprof's green and red: next to a code
diff, green reads as "added", the opposite of pprof's "fewer". The footer states the key with
the two sides' names.

**Diff focus.** A box with nothing changed below it (by 0.5% of its size) draws no children:
in a repo of a dozen skills, the unchanged ones are one box each, and the changed one stands
out. When the deepest frame holding every change spans under a quarter of the graph, the
graph starts there: a header line names it (`focus: skill:x › skills/x/SKILL.md › # X (3.7% of
the whole graph)`), its top row reads `… › # X`, and the subtitle keeps the whole profile's
totals. `aptitude flamegraph --full` draws every box, from the root.

**Names.** The sides are named by the first label whose single value differs between the two
profiles: `variant`, then other `--label` keys, `arm`, `model`, ...; two tests that differ in
one path part (`tests/before/x` vs `tests/after/x`) give `before` / `after`; else `base` and
`new`. `aptitude flamegraph --names main,pr` sets them.

**With the other flags.** `--label` and `--pprof-base` / `--pprof-split` work with
`--flamegraph` alone as with `--pprof`:

- `--pprof-base <ref>` also writes `<stem>.static.svg`: the static profile at `<ref>` against
  the working tree's (`<ref> → working tree`).
- `--pprof-split <label>` also writes one image per value, `<stem>.<label>-<value>.svg`, and a
  diff for each pair worth drawing, `<stem>.<label>-<a>-vs-<b>.svg`: for `arm`,
  `without_context` and `variant` against `as_is`; for another label, only when it has exactly
  two values (two models, two `--label` arms).

**On GitHub.** The SVG has no scripts, fonts or external references. `raw.githubusercontent.com`
serves `.svg` files as `image/svg+xml`, and GitHub shows them in a PR body or a README
(`![](https://raw.githubusercontent.com/<owner>/<repo>/<branch>/<path>.svg)` or a relative
path), as an image: tooltips do not show there, the in-box values do.

