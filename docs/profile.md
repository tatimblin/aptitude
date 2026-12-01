# aptitude profile

What your steering costs, and what the agent actually uses. Like pprof for context: it
counts, it does not judge.

```
aptitude profile [path] [--runs | --sessions <glob>] [--since 14d] [--files] [--json]
                 [--installed [--show-projects]] [--pprof <out.pb.gz>]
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

`--files` lists every steering file (`path kind load tokens items`), plus a `used` column
with logs: `loaded in N/M sessions`, `invoked N times` (SKILL.md) or `opened in N/M
invocations` (skill files).

`--json` prints the summary above (sources, skills, skill files, totals, session counts),
not the item model.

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
go tool pprof -http=: profile.pb.gz        # from the repo root
```

`--pprof` also writes the profile as a gzipped pprof protobuf, from the same data as the
report: the steering model, plus whatever sessions were read (your sessions, ledger runs,
and other projects with `--installed`; nothing else). Without logs it is the static view.

Stacks go into the markdown the way pprof stacks go into functions, root first:

```
skill:local-routine › skills/local-routine/SKILL.md › # Local routines › ## Workflow › ### 3. Register it › ```bash …
skill:local-routine › skills/local-routine/references/hooks.md › # Hook › ## … › item
skill:local-routine › (listing)
loaded › CLAUDE.md › # Project › ## Build › - Run `make check` before…
```

One frame per heading on the path to the item, named by the heading line; the leaf is the
item (bullet, paragraph, code block, table), named by its first ~50 characters. A heading's
own tokens sit on its frame. Every frame of a repo file has `filename` = the repo-relative
path and `line` = the heading's or item's line, so the source view and `go tool pprof
-list <regexp> profile.pb.gz` (run from the repo root) put the values next to the markdown
lines. `(listing)` is the skill's listing entry (name + description, line 1). Scripts have
no items: their tokens sit on the file frame. `loaded` holds CLAUDE.md, rules, AGENTS.md
and files from outside the repo that the sessions loaded.

Sample types (pick one with `-sample_index` or the SAMPLE menu):

| type | meaning |
|---|---|
| `tokens` (default) | item tokens × times the text entered context: loads for `loaded` files, invocations for SKILL.md, opens for other skill files (reads, not script executions), sessions listing the skill for `(listing)`. Where nothing was measured (the static view; `loaded` files when only `--installed` sessions were read) the multiplier is 1, so the flame graph still shows where the cost sits. |
| `invocations` | Skill calls, on the `skill:<name>` frame. |
| `opens` | invocations whose turn opened the file, on the file frame. |
| `loads` | times a `loaded` file entered context, SKILL.md was injected, or the listing was shown. |

With session logs, a file never opened, a file never loaded and a skill never invoked still
appear, as a 1-token `(not opened)`, `(not loaded)` or `(not invoked)` leaf: a narrow sliver
rather than a missing box. Try `?f=skill:<name>` (focus) in the flame graph, `top` with
`invocations` or `opens`, and the source view on a SKILL.md.
