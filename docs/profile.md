# aptitude profile

What your steering costs, and what the agent actually uses. Like pprof for context: it
counts, it does not judge.

```
aptitude profile [path] [--runs | --sessions <glob>] [--since 14d] [--files] [--json]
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
