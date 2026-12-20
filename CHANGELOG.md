# Changelog

## Unreleased

### Added
- `profile --flamegraph out.svg`: the profile's flame graph as an SVG image, drawn by aptitude (no Go, browser or network), for a PR or a README. A header with the title and the totals; values in the boxes (a name too long is cut with `…` and keeps its value when 8 characters of it fit), `<title>` tooltips; a footer band with `aptitude vX.Y.Z`, what is measured (`estimated steering tokens per session`), the session counts per side and the colour key. Values are per session when the profile states its session count. `--flamegraph-base <profile.pb.gz>` draws the diff against a profile written earlier (e.g. by `--pprof` in the base branch's checkout): a box is as wide as the larger of its two sides (unchanged text once, removed and added text both visible, unlike pprof's base + new), coloured blue for fewer, orange for more, gray for unchanged, hatched when on one side only. With `--pprof-base` it also writes `<stem>.static.svg` (the static diff), with `--pprof-split` one image per value and the diffs worth drawing (`arm` pairs with `as_is`, or a label with exactly two values). `--label`, `--pprof-base` and `--pprof-split` now work with `--flamegraph` alone. It draws `tokens`; other sample types, widths and titles are `aptitude flamegraph`'s. See `docs/profile.md`.
  - Diffs show the change: a changed box reads `5.27k → 4.98k (−5.6%)`, a box on one side `0 → 35`; a box with nothing changed below it draws no children; and when the deepest frame holding every change is under a quarter of the whole, the graph starts there, with a header line `focus: skill:x › SKILL.md (3.7% of the whole graph)` and the top row marked `… › `.
  - Title: the `task` label, else the test both sides share, else `<repo>: steering` (from the new `repo` label), else the skills when `skill:` frames are at least half the graph, else `steering`.
  - Counts (`actions`, `dispatches`, ...) are whole totals, never `0.2` per session; a count diff whose sides ran different session counts scales the base to the new side's and says so.
  - Unused-file markers are pinned to a readable width with a `∅` and a dotted outline; sibling marker subtrees merge into one `(not opened: 74 files)` box showing `∅74`; the footer counts them (`∅ never opened: 74 files`).
  - `tokens` with sessions adds a footer line pointing at `--sample weighted_cost` for the cost while in context.
- `aptitude flamegraph <profile.pb.gz> [--base <profile.pb.gz>]`: the same image from existing pprof files, with `--sample TYPE`, `--width PX`, `--title TEXT`, `--names BASE,NEW` to name the sides (default: the `variant` label, or the first label that differs) and `--full` to draw every box of a diff from the root. It refuses `effect` (a pass-rate gap is not additive across frames; see `run --stats`).

### Changed
- `--pprof-split` files' comments now carry their session count (`arm=as_is; 6 sessions`).
- `--pprof` files say what each sample type measures, in one comment per type (`measure:tokens=estimated steering tokens`, `go tool pprof -comments`); the flame graph captions its values from them, and from `<type> (<unit>)` for a profile without them.
- `--pprof` samples carry a `repo` label (the repo's directory name), the static view and markers included. `--label repo=…` is refused.

### Fixed
- `profile` with session logs missed skill files read through Bash when the command did not name the file literally: `R=skills/foo/references; cat $R/x.md`, `cd references && for f in *.md; do cat "$f"; done`. Such reads were not counted as opens, so pprof's `tokens` undercounted reference files (in one eval, 1.4k reference tokens per run measured against 6.9k actually read). A Bash result that shows most of a markdown skill file (at least half of its distinct lines of 16 or more characters, and at least 3) now counts as a read of it, beside the reader commands with a literal path. A grep hit or a few lines shown that way do not count. Only the hashes of the output's lines are kept.

## 0.8.0

### Added
- `profile` with session logs now follows subagent dispatches. Each main-session `Agent`/`Task` call is linked to its subagent's log (by the meta's `toolUseId`, else by `toolUseResult.agentId`), with the subagents it started rolled in. For each dispatch it reports the model requested (`(inherit)` when unset), the model the subagent actually ran on, and the tokens it spent. A dispatch is placed on the skill line that set it up, else on the file read that turn, else counted as unattributed. The call's prompt and description pick the block it was written from (a template, or a paragraph) by the text they share; otherwise a `model:` line scores highest, and when the call sets a model, prose about the model ("Specify the model explicitly…") counts too. A template with a `prompt:` the call's prompt does not share is not evidence.
  - Text: a `subagent dispatches` section. `--json`: `dispatches` (`rows`, `unattributed`, `ties`, and every call in `calls`).
  - pprof: two new sample types, `dispatches` (one per call) and `subagent_tokens`, on `<family>.requested` › `<family>.ran on <id>` frames under the line (`inherit.requested (none: inherits session model)` when the call set no model), with the sample labels `requested_model`, `subagent_model` and `subagent_type`. The model frames are coloured by family in the flame graph (opus violet, sonnet blue, haiku green, inherit yellow, other orange); their stored names carry a colour key (`m181/opus.requested`) that the flame graph hides. When the dispatch's line is not the first line of its item, a `<line>: <text>` frame names it (`10: model: [MODEL — REQUIRED…`).
- `profile --label KEY=VALUE` (repeatable, with `--pprof`): a string label on every sample of the file, so profiles stay apart once merged, and a key for `--pprof-split`. Keys aptitude sets itself (`origin`, `arm`, `model`, …) are refused. Two arms side by side, coloured by model: `go tool pprof -http=: -sample_index=dispatches -tagroot=variant A.pb.gz B.pb.gz` (printed after `--pprof` when the sessions have dispatches).
- `profile --base <ref> --annotate[=text|md|svg]`: patch coverage for steering. The steering files changed since `<ref>`, as diff hunks, with the subagent dispatches and tool calls attributed to each line before (`--base-sessions`, attributed against `<ref>`'s text) and after (`--sessions`, against the working tree): `10× not set → opus`, `5× model: sonnet`, `12× Bash: git diff`. Added lines with nothing attributed are flagged untraced. A header gives dispatches that set a model before → after, changed blocks with anything attributed, dispatches and tool calls on changed lines, and dispatches on no line. `md` is a GitHub-rendered `diff` block with `# before` / `! after` lines; `svg` a self-contained figure; `--json` the same content as JSON.

### Fixed
- `profile` with session logs charged every session's `tokens` for the profiled repo's current text, not the text the session read, so sessions run against another version of a skill paid for lines they never saw (two arms run on two versions and profiled against one checkout came out equal). Each time a steering file's text entered context (load, invocation, read), the session is now charged for the version it had, from the log (or git, as for the findings): a line added since costs it nothing, a line it saw that was changed or removed since counts under `(removed since)` beneath its nearest surviving heading. Only a version with unknown text is charged as the working tree's; the text header, `--json` (`charged_text`) and the pprof comment count those.

### Fixed
- A fenced block that quotes a fence of its own indented four or more columns (a prompt template with a ```` ```bash ```` block in its prompt) no longer ends at the inner delimiter: a closing delimiter is indented at most 3 columns past the opening one. The rest of such a template was read as prose, and its last delimiter opened a fence to the end of the file.

## 0.7.1

### Fixed
- A skill invoked as a slash command (`/name` or `/plugin:name`, including `claude -p "/plugin:name ..."`) now counts as an invocation. Claude Code logs no `Skill` call for it, so `profile` reported such skills as never invoked and `--installed` skipped the session; its skill-file reads were not counted either. It is now read as a `Skill` call (id `slash:<uuid>`), which assertions on `tool: Skill` also see.

## 0.7.0

An internal rebuild: each concept that aptitude implemented several times now has one home. There is one session-log decoder, one shell lexer, one markdown line index, one matcher for "which steering line", one run-record type, one config reader and one token counter. Output is the same as 0.6, except for the changes listed below. Run ledgers written by 0.5 and 0.6 still read.

### Changed
- `.aptitude.yaml` is read by one config loader. A key with an invalid value now fails every command that reads the config, with the same error text. Before, some commands ignored keys they didn't use (for example `lint` ignored a bad `recursive`).
- Shell commands in steering and in session logs are read by one lexer. In edge cases this changes findings and attribution:
  - comments and heredoc bodies are never commands;
  - `(cd a && rm x)` and `{ cd a; rm x; }` are reported by `needs-approval` as cd with a write;
  - a `cd` applies only inside its own subshell;
  - scripts run inside `$(...)` are found;
  - a quoted path with spaces is one word.
- `cache_ttl` for a test run comes from the run's config, which `--config` can override. A nested `.aptitude.yaml` next to a test no longer sets it.

### Fixed
- A code fence inside a blockquote (`> ```bash`) is now read as code. Its lines are classified by the fence's language, without the `>` markers, so run evidence and `profile` can trace a command to them. `lint` doesn't check these fences yet.
- Session links in the terminal are used only where the terminal supports them (the same checks as the `supports-hyperlinks` crate; `FORCE_HYPERLINK` overrides). Elsewhere, such as Apple Terminal, the full session path is printed, so it can be copied.
- `aptitude agents` lists agents in a fixed order: claude, then kiro.

### Removed
- Dependencies: `dirs`, replaced by `std::env::home_dir`. `serde_yaml`, which is archived, is replaced by its maintained fork `yaml_serde`. `thiserror` is now loaded only with the `yaml` feature. The minimum Rust version is 1.89.

## 0.6.0

aptitude now covers agent steering (CLAUDE.md, rules, skills, settings) with three verbs:

| Command | Like | Answers |
|---|---|---|
| `aptitude lint` | ESLint | Is my steering broken? Static, free and instant. |
| `aptitude run` | jest | Does it work, and what did it cost? Tests, trigger files, A/B arms and a run ledger. |
| `aptitude profile` | pprof | What does steering cost, and which parts does the agent use? |

In CI: `aptitude lint --base main && aptitude run --changed`

aptitude reports facts and measurements. It doesn't judge what good steering is: thresholds
are config, and opinions belong in your own rules.

### New

**`lint`** (`docs/rules.md`)
- 12 built-in rules, each a fact or a threshold:
  - `stale-ref`, `orphan-file`, `skill-frontmatter`, `skill-dependency`
  - `env-undocumented`, `duplicate`, `budget`, `coverage`
  - `needs-approval`: shell constructs Claude Code always asks about, such as setting a variable
    the same command then reads, or two `cd`s in one command
  - with `--base <ref>`, which reports only findings new since that ref: `section-removed`,
    `moved-to-reference`, `steps-reordered`
- Your own rules, written in YAML (`match` / `match_ref` / `require`) or as scripts.
- `--install-hook` adds a PostToolUse hook, so new findings in a file Claude just edited reach
  Claude straight away.

**`run`**
- Run evidence on every run: skill not invoked, script errors, and denied calls. Each denied
  call shows:
  - Claude Code's reason, in plain text;
  - the steering line that prescribed the command;
  - when no single line wins, the lines that tie;
  - the other lines it was chosen over.
- A run ledger in `.aptitude/runs.jsonl`. It records the input hashes, calls, denials, API calls
  and tokens for each run. Set `ledger: false` to turn it off.
- `--stats` reads the ledger, with no agent runs. It shows:
  - pass rates, calls, denials, API calls and weighted tokens per steering version;
  - which denials are new, still there, or gone;
  - how well each assertion tells the as-is arm from the without-context arm.

  `--by context` pools tests that share their steering.
- Weighted tokens are priced per model (Sonnet 5.5 and Opus 5.5 cache reads ×0.05, and so on).
- `--without <file:line | item-id>` runs three arms (as-is, without context, without that one
  item) to measure whether one instruction matters.
- Trigger files (`tests/<skill>/triggers.yaml`) measure how often a skill fires on prompts that
  should and shouldn't trigger it.
- `--changed[=ref]` runs only the tests and trigger files that cover steering changed since
  `ref`.
- `--list-tests` prints the plan: new runs, runs reused from the ledger, and estimated tokens.
- A spend cap: `run.max_runs` (default 60) and an optional `run.max_tokens`. Over a cap, `run`
  prints the plan, runs nothing and exits 2.
- Test files:
  - `template:` renders dates (`{{today-3d}}`) in prompts and fixtures;
  - `context: {from}` copies steering in from outside the fixture;
  - `mcp: allow`.

**`profile`** (`docs/profile.md`)
- A static view of every steering source: how it loads and how many tokens it costs.
- From session logs (`--runs`, `--sessions`, `--since`), how each source was used: skills
  invoked, files opened, and failed calls and approval prompts traced to the line that
  prescribed them.
- Line numbers from old sessions are mapped onto the current files through git.
- `--pprof out.pb.gz` writes a profile with frames skill › file › heading › line. Open it with
  `go tool pprof -http=: out.pb.gz`.
  - Sample types: tokens, invocations, opens, loads, actions, denials, errors, reads,
    weighted_cost, effect and prompts.
  - Labels for `-tagfocus`: origin, test, arm, model, steering_hash and agent.
  - `--pprof-base <ref>` and `--pprof-split <label>` write extra profiles for `-diff_base`.

**`analyze`** takes a session ID as well as a path.

### Changed (upgrading from 0.5)

| 0.5 | 0.6 | What to do |
|---|---|---|
| `aptitude run <path>` (one path, required) | `aptitude run [PATH]...` (defaults to `.`) | Nothing. |
| `--list-tests` listed matched files | It prints the run plan and token estimates; nothing runs | Scripts that parsed the file list should use `run --json --list-tests`. |
| Runs inherited your user MCP servers and claude.ai connectors | They are isolated by default (`--strict-mcp-config`; the project's `.mcp.json` is kept) | Add `mcp: allow` to a test, or under `defaults:`, to restore the old behaviour. |
| `file_read` / `file_not_read` counted only Read, Grep, Glob and NotebookRead | They also count files read through Bash (`cat`, `sed`, `head`, ...) | A `file_not_read` that passed only because the agent `cat`-ed the file will now fail. That failure is a correct result. |
| No limit on runs | Over 60 planned runs, `run` exits 2 without running | Raise `run.max_runs` in `.aptitude.yaml`, or pass `--max-runs N`. |
| Nothing was written to the repo | Each run appends to `.aptitude/runs.jsonl` | Commit it to keep history for `--stats`, or add `.aptitude/` to `.gitignore`. Set `ledger: false` to stop writing it. |
| Session logs printed as a bare ID when piped | When output isn't a terminal they print as the full path | Nothing; `analyze` accepts either. |

The YAML test format, the assertions and the fluent Rust API are unchanged.
