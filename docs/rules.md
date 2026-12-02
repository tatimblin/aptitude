# Lint rules

`aptitude lint` reports facts about your steering (CLAUDE.md, `.claude/rules`, skills,
settings) and measurements against thresholds you set. It does not judge style: what counts
as good steering is your call, so opinions are rules you write yourself (see
[Your own rules](#your-own-rules)).

```bash
aptitude lint                     # the whole repo
aptitude lint skills/report/      # only findings in these paths
aptitude lint --base main         # only findings new since main, plus the diff rules
aptitude lint --base main --all   # every finding, pre-existing ones included
aptitude lint --json              # machine-readable
aptitude lint --max-warnings 0    # fail on any warning (errors always fail)
aptitude lint --rule stale-ref    # only this rule (repeatable)
aptitude lint --install-hook      # lint steering after each agent edit (see below)
```

## Built-in rules

All built-in rules are in the `aptitude:facts` preset, which is on by default.

| Rule | Default | Reports |
|---|---|---|
| `stale-ref` | warning | A path, script, make target or npm script the steering names that no longer exists (with the commit that deleted or renamed it). In a skill, a path resolves against the skill's folder, then the repo root; a repo-root path whose first folder exists is reported once git history shows it existed. |
| `orphan-file` | info | A file in a skill that `SKILL.md` never leads to, so the agent may never open it. |
| `skill-frontmatter` | error | A `SKILL.md` whose `name`, `description` or `compatibility` breaks the Agent Skills spec, or whose sibling `plugin.json` has a different `name`. |
| `skill-dependency` | info | A skill that uses another skill (runs its script, points into its folder, invokes it); at warning, a test that installs the one without the other. |
| `needs-approval` | warning | A command in a fenced shell block (`bash`, `sh`, `zsh`, `shell`, `console` or unlabeled) of CLAUDE.md, `.claude/rules`, a `SKILL.md` or a skill's other `.md` files that Claude Code asks approval for whatever your allow rules say, quoting Claude Code's reason (see [below](#needs-approval)). |
| `env-undocumented` | info | An environment variable a skill's scripts read that none of the skill's `.md` files mention. |
| `duplicate` | info | The same rule written twice in steering that loads together. |
| `budget` | info | A source or total over a token budget you set. Reports nothing until you set one. |
| `coverage` | info | A CLAUDE.md, rules file or `SKILL.md` that no aptitude test lists in its `context:`. Quiet in a repo with no tests. Test fixtures are not steering and are never reported. |

### `needs-approval`

An agent following the block stops for approval, and in a headless run (`claude --print`,
CI, `aptitude run`) the command is denied. Reported, with Claude Code's `bashMissKind`:

| Kind | The command | Claude Code's reason |
|---|---|---|
| `assigned-variable` | sets a variable and uses it: `SKILL_DIR=/abs/path; python3 "$SKILL_DIR"/x.py`, or the assignment in one block and the use in a later one (Bash calls do not share variables, so the agent joins them) | A variable set in this command can't be checked before it runs |
| `multi-cd` | runs `cd` twice | Multiple directory changes in one command require approval for clarity |
| `cd-compound-write` | runs `cd` and `mkdir`, `touch`, `rm`, `rmdir`, `mv` or `cp` | Compound command contains cd with write operation - manual approval required to prevent path resolution bypass |
| `cd-compound-redirect` | runs `cd` and redirects output to a file other than `/dev/null` | Compound command contains cd with output redirection - manual approval required to prevent path resolution bypass |
| `process-substitution` | uses `<(...)` | Process substitution requires manual approval |

```
skills/report/SKILL.md
  36  warning  needs-approval  sets `SKILL_DIR` (used on line 74); Claude Code asks: "A variable set in this command can't be checked before it runs" (assigned-variable, claude 2.1.334)
```

A `"$SKILL_DIR"` placeholder that nothing in the file assigns is not reported: the agent
writes the real path in. Comment lines, heredoc bodies and `console` output lines are
skipped. Variables set in one block are one finding. Commands that ask only when no allow
rule covers them (pipes and `&&` chains, reads outside the project) are not reported: that
depends on settings lint cannot see for a skill. The kinds and reasons are read from Claude
Code 2.1.334 (`tests/fixtures/claude-2.1.332/FACTS.md` §8). When `aptitude run` reports a
denial of a command a skill prescribes, the note ends `(lint: needs-approval)` if this rule
reports the prescribing line.

### `--base`: new findings only

`aptitude lint --base <ref>` lints the steering at `<ref>` too (script rules included) and
shows only the findings the base does not have; the footer counts the rest ("1 new finding
(11 pre-existing hidden; --all shows them)"). The exit code and `--max-warnings` count only
the findings shown. A finding is pre-existing when the base has one of the same rule about
the same item (items are matched across edits, so rewording a line keeps its finding), or in
the same file with the same message, digits ignored. Renamed files (`git diff -M`) are
followed. A second copy of an existing finding is new, and the diff rules below are always
new. `--all` shows everything. The `--hook` uses the same matching against the pre-edit
content.

With `--base <ref>` only:

| Rule | Default | Reports |
|---|---|---|
| `section-removed` | info | A `SKILL.md` section removed while the unchanged description still names words only that section had. |
| `moved-to-reference` | info | Lines moved from a `SKILL.md` (loads on invoke) to a reference file (loads only if the agent opens it), with how often the agent opened that file, when session logs show it. |
| `steps-reordered` | info | Numbered steps or sibling sections whose order changed. |

### Rule parameters

| Rule | Parameter | Default |
|---|---|---|
| `stale-ref` | `unresolved: true` also reports missing paths that never existed in git history (at info) | `false` |
| `env-undocumented` | `ignore:` names, or prefixes ending in `*`, never reported. Replaces the default list. | `BASH_SOURCE`, `HOME`, `PATH`, `PWD`, `USER`, `SHELL`, `TMPDIR`, `TZ`, `LANG`, `LC_*`, `TERM`, `CI`, `NO_COLOR`, `LOCAL_RANK`, `RANK`, `WORLD_SIZE`, `SKILL_DIR`, `CLAUDE_*` |
| `duplicate` | `similarity` (0 to 1), `min_words` | `0.85`, `6` |
| `budget` | `always_loaded`, `per_file`, `skill_body`, `skill_listing` (tokens) | none |

## Configuration

Lint settings live in `.aptitude.yaml` at the repo root, next to the test-runner settings.

```yaml
extends: [aptitude:facts, ./team-rules.yaml]   # presets and rule files, in order
rules:
  duplicate: warning                  # a severity: error | warning | info
  orphan-file: off                    # turn a rule off
  stale-ref: { unresolved: true }     # parameters
  budget: { severity: warning, always_loaded: 2000, skill_listing: 60 }
  env-undocumented: { ignore: [HOME, PATH, MY_TOOL_*] }
```

- `extends:` defaults to `[aptitude:facts]`. Setting it replaces the default, so list
  `aptitude:facts` yourself to keep the built-in rules. A list without it gets an info
  notice; `extends: []` is taken as deliberate.
- Later entries override earlier ones, and `rules:` overrides everything it extends.
- Rule files in `.aptitude/rules/*.yaml` are loaded first, enabled as they define.

### Ignoring a finding

```markdown
<!-- aptitude-ignore duplicate: repeated on purpose for the subagent -->
- Never push to main.

<!-- aptitude-ignore-file orphan-file: these are loaded by the build script -->
```

The first form covers the item on the next line; the second covers the whole file. Give a
reason after the colon; an ignore without one still applies and is reported at info.

## Your own rules

A rule is a YAML file in `.aptitude/rules/`, a file listed in `extends:`, or an entry under
`rules:` in `.aptitude.yaml`. It reports items (headings, bullets, paragraphs, code blocks,
tables, frontmatter fields) that match a regex.

| Key | Meaning |
|---|---|
| `rule` | The rule's name (the `rules:` key, when written inline). |
| `match` | Regex over the item text. Captures fill `{1}`, `{2}`... in `message`; `{0}` is the whole match. |
| `require` | Regex the item text must match. Alone: report items that do not match. With `match`: report items that match `match` but not `require`. |
| `match_ref` | Regex over the values the item references (paths, scripts, targets). |
| `in` | Source kinds (`claude_md`, `claude_rules`, `skill`, `skill_file`, `agents_md`, `settings`) or path globs. |
| `kind` | Item kinds: `heading`, `bullet`, `paragraph`, `code`, `table`, `frontmatter`. |
| `message` | What to print. |
| `severity` | `error`, `warning` (default) or `info`. |
| `layer` | `opinion` (default), `fact` or `threshold`. |

A rule with `command:` instead runs a script: it gets the steering model as JSON on stdin and
prints one finding per line as JSON (`{"path", "line", "message", "severity"?, "item_id"?,
"evidence"?}`). Script rules run in `aptitude lint`, never in the hook.

### Example: filler phrases (`match`)

`.aptitude/rules/filler.yaml`:

```yaml
rule: filler
match: "(?i)\\b(it is important to note that|make sure to|please note|best practices)\\b"
in: [claude_md, claude_rules, skill]
kind: [bullet, paragraph]
message: "filler phrase `{1}`: say the instruction directly"
severity: info
```

```
CLAUDE.md
  1  info  filler  filler phrase `It is important to note that`: say the instruction directly  (.aptitude/rules/filler.yaml)
```

### Example: a skill description leads with when to use it (`require`)

Each frontmatter field is its own item (`description: ...`), so `match` picks the
description and `require` checks how it starts.

`.aptitude/rules/description-leads-with-when.yaml`:

```yaml
rule: description-leads-with-when
match: "^description:"
require: "^description:\\s*[\"'>|-]*\\s*(Use (this skill )?when|When)\\b"
in: skill
kind: frontmatter
message: "the description does not lead with when to use the skill"
severity: info
```

```
.claude/skills/report/SKILL.md
  3  info  description-leads-with-when  the description does not lead with when to use the skill  (.aptitude/rules/description-leads-with-when.yaml)
```

## The edit hook

```bash
aptitude lint --install-hook          # .claude/settings.json of this repo
aptitude lint --install-hook --user   # ~/.claude/settings.json
aptitude lint --uninstall-hook [--user]
```

This adds a Claude Code `PostToolUse` hook that runs `aptitude lint --hook` after each
`Edit`, `Write` or `MultiEdit`. When the agent edits a steering file, the hook reports the
warnings and errors the edit introduced, and Claude Code feeds them back to the agent. Every
other case exits 0 quietly. If `.aptitude.yaml` fails to parse, the hook prints one line
saying so and exits 0.

The hook command is the absolute path of the `aptitude` binary that ran the install, so the
hook runs that binary and not whatever `PATH` finds later; if a different `aptitude` is on
`PATH`, the install says so. The path only works on your machine: others sharing a project
settings file re-run `aptitude lint --install-hook`, which updates the entry in place.
