# aptitude profile

What your steering costs, and what the agent actually uses. Like pprof for context: it
counts, it does not judge.

```
aptitude profile [path] [--runs | --sessions <glob>] [--since 14d] [--files] [--json]
                 [--installed [--show-projects]] [--pprof <out.pb.gz> [--pprof-base <ref>] [--pprof-split <label>]]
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
   script), how often each was the first opened, and by which means. Files never opened are
   named (or counted, past five). SKILL.md is injected on invoke, so it is never listed as
   "not opened". `__pycache__/` and `*.pyc` are skipped everywhere. The turn ends at the next
   user prompt or the next invocation of the same skill.

The last line is the always-loaded total: always-loaded files plus skill listings.

With logs, the header also says how many tool calls the hot-line attribution (pprof's
`actions` and `reads`, below) could place: `hot lines: 62 of 112 tool calls traced to a
steering line (15 ties, 35 no match)`. Only Bash and the path tools are considered; a call
is traced when one line is its unique best match, and the rest are ties (two or more lines
matched equally) or no match.

`--files` lists every steering file (`path kind load tokens items`), plus a `used` column
with logs: `loaded in N/M sessions`, `invoked N times` (SKILL.md) or `opened in N/M
invocations` (skill files).

`--json` prints the summary above (sources, skills, skill files, totals, session counts),
not the item model. With logs it adds `hot_lines`: `{considered, traced, ties, no_match}`.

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
hot-line share. After writing, aptitude prints the `go tool pprof` commands that open what
it wrote.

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
exact line.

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
unused ones are zero.

| type | unit | meaning |
|---|---|---|
| `tokens` (default) | tokens | item tokens × times the text entered context: loads for `loaded` files, invocations for SKILL.md, opens for other skill files (reads, not script executions), sessions listing the skill for `(listing)`. Where nothing was measured (the static view; `loaded` files when only `--installed` sessions were read) the multiplier is 1. |
| `invocations` | count | Skill calls, on the `skill:<name>` frame. |
| `opens` | count | invocations whose turn opened the file, on the file frame (split across reference frames, see above). |
| `loads` | count | times a `loaded` file entered context, SKILL.md was injected, or the listing was shown. |
| `actions` | count | tool calls traced to the line that names them (script, subcommand, flag, path, command), any outcome. |
| `denials` | count | of those, denied. |
| `errors` | count | of those, errored. |
| `reads` | count | times the line was read: a `Read` covering it (whole file or `offset`/`limit`), a `Grep` content hit. |
| `token_calls` | tokens | file tokens × API calls the file stayed in context after each load (to the session's end or the next compaction), spread over the file's items by their tokens. |
| `weighted_cost` | tokens | the same in input-token equivalents: the first call writes the cache (×1.25), later ones read it (×0.1). |
| `effect` | percent | for an item removed by `run --without`: \|as-is pass rate − variant pass rate\| × 100, pooled over the experiments (same test, steering hash and model) that have both arms. Only items actually tested get a value; num labels `n` (variant runs) and `n_as_is`. |

`actions`/`denials`/`errors`/`reads` carry a string label `agent` (`main` or `subagent`).
A call is attributed only when one line is its unique best match; the rest are counted, not
placed.

With session logs, a file never opened, a file never loaded and a skill never invoked still
appear, as a 1-token `(not opened)`, `(not loaded)` or `(not invoked)` leaf: a narrow sliver
rather than a missing box. Each marker is emitted once per profile, without labels, and only
when no session group used the file.

`effect` 0 means "tested, no change", and `-top` hides zero values. To list every tested
item, 0 included, with its runs: `go tool pprof -traces -sample_index=effect -tagfocus=n=1: profile.pb.gz`.

### Labels

Sessions are grouped by their labels, and each group's samples carry them as pprof string
labels: `origin` (`user`, `run`, `installed`), and for runs `test`, `arm` (`as_is`,
`without_context`, `variant`, `trigger`), `model` and `steering_hash`. The static view has no
labels. `effect` samples carry `origin=run` and `test`.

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
  read closely or weighed. `tokens`, `token_calls` and `weighted_cost` are exposure, not
  influence.
- **Hot lines are acted-on instructions, not causes.** `actions` says a tool call matches the
  line that names it; the agent may have done it anyway. `reads` says the line was read.
- **`effect` is the only causal number**: it comes from runs with the item removed. It is as
  good as the runs behind it (`n`, `n_as_is`); a few runs give a coarse percentage.
- **Tokens are estimates** (`chars / steering.chars_per_token`), per item and per file; the
  per-line split is by characters.
