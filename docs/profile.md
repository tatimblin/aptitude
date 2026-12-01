# aptitude profile

A measured profile of how a repo's steering is actually used, read from Claude Code
session logs. Like pprof for context: it counts, it does not judge. Ordering and row
limits are flags.

```
aptitude profile [path] [--sessions <glob> | --runs | --no-runs] [--since 14d]
                 [--sections] [--sort count|tokens|name] [--top N]
                 [--json] [--pprof out.pb.gz]
```

## Data

Both sources are optional and merged (the header shows how many of each):

- **Your sessions**: `~/.claude/projects/<realpath of the repo, non-alphanumerics → '-'>/*.jsonl`
  plus the dirs of the repo's own worktrees (`<repo>/.claude/worktrees/*`), with
  `subagents/*.jsonl`. `--sessions <glob>` reads those files instead.
- **aptitude runs**: the `session_log` of each `.aptitude/runs.jsonl` ledger entry. If no
  entry points at an existing log, it falls back to scanning `~/.claude/projects/*aptitude-*/`
  sessions that show one of the repo's skills installed in the workspace: a Skill call whose
  injected `Base directory for this skill:` is `<cwd>/.claude/skills/<name>`, or a
  project-only skill listing (no `plugin:` names) that names the skill.

`--since` filters by log modification time. Claude Code keeps logs about five weeks.

## Report

All tokens are estimates (`chars / steering.chars_per_token`).

1. **Loaded steering**: each file in an `instructions` (startup) or `nested_memory` (lazy)
   attachment, mapped back to a repo-relative path where possible (`~/` for home files,
   `workspace:` for run-workspace files not found in the repo). Columns: declared load mode
   from `aptitude model`, sessions it loaded in / sessions read, sessions it loaded at
   startup, times it entered context (re-attachments after compaction count), tokens per
   load. `!` marks a disagreement between declared and measured, e.g. `declared unknown;
   loaded in 14/14 sessions` (AGENTS.md) or `declared always; loaded in 3/5 sessions`.
   Repo CLAUDE.md / rules / AGENTS.md files that never loaded get a `0/N` row.
2. **Skills**: per skill of the repo, and any other skill that was invoked: sessions whose
   `skill_listing` named it, sessions it was invoked in, Skill calls, how often it was the
   first skill invoked in its session, median injected tokens (the `isMeta` message after
   the Skill call), transitive tokens (skills invoked later in the same turn, at their
   median injected size, per invocation) and which skills those were. With trigger runs in
   the ledger, the other skills that fired in this skill's trigger runs.
3. **Skill files**: per file under a repo skill, in how many invocations the turn after the
   Skill call opened it (Read, Grep on the file, Bash reads per `shell_reads`, Bash
   execution of the script), how often it was the first of the skill's files opened, and
   by which means. A file never opened is shown as "not opened in any of N invocations".
   The turn ends at the next user prompt or the next invocation of the same skill.
4. **Sections** (`--sections`): per SKILL.md section, the names it mentions (paths,
   scripts, commands, make/npm targets, skills, `--flags`) and in how many invocation turns
   a tool call's input contains one of them. This is name matching, not attribution.

## pprof

`--pprof out.pb.gz` writes a standard pprof profile (gzipped protobuf). Sample types:
`loads`, `tokens` (default), `opens`, `invocations`, `mentions` (section 4). Stacks, root
first:

| Kind | Stack | Values |
|---|---|---|
| `loaded` | `loaded › <file> › <file>#<section>` | `loads` on the file, `tokens` per item line |
| `skill` | `skill › skill:<name> › SKILL.md#<section>` | `invocations`, `tokens` per item line |
| `skill_file` | `skill_file › skill:<name> › <file>` | `opens` |
| `section` | `section › SKILL.md › SKILL.md#<section>` | `mentions` |

Functions are named by `path#heading/path` with `filename` = repo-relative path and
`start_line`/line numbers from the file, so from the repo root:

```
go tool pprof -top out.pb.gz
go tool pprof -sample_index=opens -top out.pb.gz
go tool pprof -list 'skills/foo/SKILL.md' out.pb.gz
```

Item tokens in the pprof come from the steering model (per item × loads or invocations);
the text report shows the measured per-load size.
