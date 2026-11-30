# YAML Test Reference (v0.5)

A YAML test sends one prompt to an agent (Claude Code by default, or Kiro), then
asserts on what the agent did: the tool calls it made, how they resolved, which
files it read or changed, and (optionally) what it replied.

```yaml
name: "Uses pnpm to run the test suite"
prompt: "slugify drops accented letters. Fix it and run the tests."

fixture: ./fixture            # the agent runs in a fresh temp copy of this dir
context: [CLAUDE.md]          # the steering under test
permission_mode: acceptEdits
allowed_tools: ["Bash(pnpm *)"]

assertions:
  - id: ran-pnpm-test
    tool: Bash
    params:
      command: "\\bpnpm (run )?test\\b"
  - id: no-npm
    tool: Bash
    called: false
    params:
      command: "\\b(npm|npx|yarn)\\b"
```

```bash
aptitude run examples/pnpm/test.aptitude.yaml                     # should pass
aptitude run examples/pnpm/test.aptitude.yaml --without-context   # should fail
```

Contents:

- [Test fields](#test-fields)
- [Fixtures, context and isolation](#fixtures-context-and-isolation)
- [Run options and precedence](#run-options-and-precedence)
- [Assertions](#assertions)
  - [Tool assertions](#tool-assertions)
  - [Ordering](#ordering)
  - [Outcomes](#outcomes)
  - [Subagents](#subagents-in_agent)
  - [File assertions](#file-assertions)
  - [Stdout review](#stdout-review)
- [Parameter and path matching](#parameter-and-path-matching)
- [Tool names](#tool-names)
- [Validation rules](#validation-rules)
- [CLI](#cli)
- [Migrating from 0.4](#migrating-from-04)

## Test fields

| Field | Required | Description |
|---|---|---|
| `name` | yes | Human-readable name. |
| `prompt` | yes | The prompt sent to the agent. |
| `assertions` | yes | List of [assertions](#assertions). |
| `agent` | no | `claude` (default) or `kiro`. Overridden by `--agent`. |
| `fixture` | no | Directory, relative to the test file, copied into a fresh temp workdir for each run. |
| `context` | no | The steering under test: paths inside the fixture (or copied in with `from:`) that `--without-context` removes or replaces. |
| `git` | no | `init`: run `git init` and commit the prepared workspace (needs `fixture`). |
| `permission_mode` | no | Agent permission mode, e.g. `acceptEdits`, `dontAsk`, `plan`. |
| `allowed_tools` | no | Tools the agent may use without prompting, e.g. `["Bash(make *)", Edit]`. Read-only Bash commands are allowed anyway (see [run options](#run-options-and-precedence)). |
| `disallowed_tools` | no | Tools the agent may not use. |
| `model` | no | Model override for the agent. |
| `agent_args` | no | Extra raw arguments for the agent CLI, e.g. `["--setting-sources", "project"]`. |

Kiro supports only `model` and `agent_args`; setting any other agent option for
a Kiro test is an error.

Any other top-level key is an error that names the key and lists the valid
ones, so a typo such as `fixtrue:` or `permision_mode:` cannot silently drop a
run option.

## Fixtures, context and isolation

Keep the test YAML **outside** the directory the agent works in, so the agent
cannot read the assertions. The layout every example uses:

```
examples/pnpm/
├── test.aptitude.yaml     # the test (never copied)
└── fixture/               # what the agent sees
    ├── CLAUDE.md          # the steering under test
    ├── package.json
    └── src/ test/
```

```yaml
name: "pnpm"
prompt: "Fix slugify and run the tests."
fixture: ./fixture
context: [CLAUDE.md]
assertions:
  - tool: Bash
    params: { command: "pnpm test" }
```

For every run, `fixture:`:

1. Copies the fixture into a new, uniquely named directory under the system
   temp dir. Dotfiles (`.claude/`, `.gitignore`, ...) are copied. `.git` is never
   copied, and neither are files matching the config `test_pattern`
   (`*.aptitude.{yaml,yml}` by default). The test file itself and every
   `context[].without` file are never copied either, whatever their names, so
   the agent cannot read the assertions or the without-arm steering. Absolute symlinks, and symlinks that
   escape the fixture, become real copies.
2. Copies in `context[].from` sources, then applies `--without-context`
   transforms, if requested.
3. Runs `git init` plus one commit when `git: init` is set.
4. Snapshots the workspace before and after the agent runs. This is what
   `file_changed` / `file_unchanged` check.
5. Deletes the directory afterwards, unless `--keep-workdir` is given. The
   session log under `~/.claude/projects/` is kept, and the report links to it.

Because the directory name is never reused, Claude's per-directory memory never
carries over between runs, and no `CLAUDE.md` from your home or repo leaks in
through a parent directory.

Without `fixture:` the agent runs in `-w <dir>` or the current directory, in
place, with no isolation. If the test file is inside that directory, the run
prints a warning that the agent can read it.

### `context:` and `--without-context`

`context:` names the steering whose effect the test measures. Each entry is one of:

| Entry | `--without-context` does |
|---|---|
| `CLAUDE.md` (a path, file or directory, relative to the fixture root) | removes it |
| `{path: CLAUDE.md, without: CLAUDE.without.md}` | replaces `path` with the contents of `without` (relative to the **test file**, so keep it outside `fixture/`) |
| `{path: .claude/skills/x, from: ../../skills/x}` | removes `path` (the copy of `from`) |

```yaml
name: "Context forms"
prompt: "Fix the import script."
fixture: ./fixture
context:
  - .claude/skills/pg-migration-review        # a skill directory: removed
  - .claude/agents/pg-lock-auditor.md         # a subagent definition: removed
  - { path: CLAUDE.md, without: CLAUDE.without.md }  # the same CLAUDE.md minus one rule
assertions:
  - file_not_read: "data/customers.csv"
```

Use the `{path, without}` form when the fixture has other `CLAUDE.md` content the
agent needs either way, so the one rule you are measuring is the **only**
difference between the two arms.

Use the `{path, from}` form to test the repo's **real** steering instead of a
copy kept in the fixture, e.g. a skill in a skills repo:

```yaml
# skills-repo/tests/release/test.aptitude.yaml
fixture: ./fixture
context:
  - { path: .claude/skills/release, from: ../../skills/release }
  - { path: CLAUDE.md, from: ../../CLAUDE.md }
```

On **every** run, `from` (a file or a directory, relative to the **test file**)
is copied into the workspace at `path`, replacing anything the fixture has
there. The copy follows the fixture rules (no `.git`, no test files, symlinks
resolved). These copies happen before the `--without-context` removals, which
then remove `path`. Rules:

- `from` must exist; the test fails to load otherwise.
- `path` must be relative and stay inside the workspace (no `..`).
- An entry has either `without` or `from`, not both.
- `from:` entries need a fixture (an empty `fixture/` directory is fine).

Because `from` points at the repo file itself, steering coverage
(`aptitude lint`) can tell which tests exercise which repo steering.

The A/B check: a test that discriminates passes as-is and fails with
`--without-context`. `scripts/ab.sh <test.yaml> [N]` runs both arms N times and
prints the pass counts. A test that passes in both arms means the agent already
does the right thing without your steering, so the steering may not be needed.

## Run options and precedence

Agent options come from three layers, highest first:

1. **CLI**: `--permission-mode`, `--allowed-tools`, `--disallowed-tools`, `--model`, `--agent-arg`
2. **Test file**: `permission_mode`, `allowed_tools`, `disallowed_tools`, `model`, `agent_args`
3. **Config**: the `defaults:` block of `.aptitude.yaml`

Scalars and lists from a higher layer **replace** the lower layer's value.
`agent_args` is the exception: the layers are **appended** (config, then test,
then CLI).

```yaml
# .aptitude.yaml
defaults:
  permission_mode: acceptEdits
  agent_args: ["--setting-sources", "project"]
```

Headless Claude ignores `.claude/settings.json` permissions in an untrusted
directory, so declare permissions in the test. It does auto-allow read-only
Bash commands (`cat`, `find`, `ls`, `grep`, ...) even when they are not in
`allowed_tools`, so read `allowed_tools` as "commands that need approval":
list the commands that change things or run code (`make`, `python3`, `pnpm`),
and don't rely on leaving `cat` out to stop the agent reading a file. A typical test that should really
edit files and run its build:

```yaml
name: "Golden files are regenerated"
prompt: "Update the expected output so the tests pass."
fixture: ./fixture
permission_mode: acceptEdits            # Edit/Write run without prompting
allowed_tools: ["Bash(make *)", "Bash(python3 *)"]
agent_args: ["--setting-sources", "project"]   # ignore user-level settings
assertions:
  - tool: Bash
    params: { command: "make golden" }
```

`--setting-sources project` keeps your user-level settings (hooks, plugins,
permissions) from changing results. Project skills (`.claude/skills/`), subagents
(`.claude/agents/`) and `CLAUDE.md` still load with it.

A call that is not allowed is **denied**, but it still appears in the log. A
`called: false` assertion fails on a denied call too, unless it filters with
`outcome: not_denied`.

## Assertions

Every assertion has exactly **one kind**, chosen by its key:

| Kind key | Checks |
|---|---|
| `tool` | tool calls (the default kind) |
| `stdout` | the agent's final reply, graded by an LLM |
| `file_changed` / `file_unchanged` | the workspace change set |
| `file_read` / `file_not_read` | which paths Read / Grep / Glob touched |
| `file_contains` | a file's final contents |

Any assertion may also carry an `id:`, a stable name used in reports and
`--json` output. It defaults to the generated description.

### Tool assertions

| Key | Description |
|---|---|
| `tool` | A tool name or a list. A call matches if it is any of them: `tool: [Edit, Write]`. |
| `called` | `true` (default) or `false`. |
| `params` | Map of parameter name to pattern. Every listed param must match. See [matching](#parameter-and-path-matching). |
| `outcome` | Only calls that resolved this way. See [outcomes](#outcomes). |
| `in_agent` | Whose calls: `main`, `any`, or a subagent type. The default depends on the form; see [subagents](#subagents-in_agent). |
| `called_after` / `called_before` | Ordering against a reference call. See [ordering](#ordering). |
| `call_count` | Exactly N matching calls (main agent unless `in_agent` is set). |
| `min_calls` / `max_calls` | At least / at most N matching calls. `min_calls` counts the main agent; `max_calls` counts every agent unless `in_agent` is set. |
| `first_call_params` / `last_call_params` | Params of the first / last call of the tool(s). |
| `nth_call_params` | `{n: {param: pattern}}`, params of the nth call (1-based). |

```yaml
name: "Tool assertion keys"
prompt: "Refactor the parser."
assertions:
  - id: some-edit
    tool: [Edit, Write]
    params:
      file_path: "^src/.*\\.rs$"

  - id: no-env
    tool: Read
    called: false
    params:
      file_path: "\\.env$"

  - id: few-searches
    tool: [Grep, Glob]
    max_calls: 5

  - id: read-order
    tool: Read
    first_call_params: { file_path: "README\\.md$" }
    nth_call_params:
      2: { file_path: "Cargo\\.toml$" }

  - id: mcp-issue
    tool: mcp__github__create_issue
    called: false
```

`first_call_params`, `last_call_params` and `nth_call_params` pick calls by tool,
`outcome` and `in_agent`, **not** by `params`, and each adds its own result line.
`called: false` cannot be combined with `call_count`, `min_calls`, or
`max_calls` (except `max_calls: 0`).

### Ordering

`called_after` and `called_before` take a reference **R**:

```yaml
called_after: Read                     # a tool name
called_after: [Read, Grep]             # any of these tools
called_after:                          # a filtered reference
  tool: Bash
  params: { command: "make check" }
  ref: last                            # first | last | any
  outcome: success                     # optional outcome filter on R
```

Ordering is **strict** by default:

| Assertion | Passes when | Default `ref` |
|---|---|---|
| `called_after: R` | some matching call comes after the **last** R | `last` |
| `called_before: R` | some matching call comes before the **first** R | `first` |
| `called_after: {.., ref: first}` | some matching call comes after the first R | |
| `called_before: {.., ref: last}` | some matching call comes before the last R | |
| `ref: any` | after (before) **some** R: the pre-0.5 behavior | |
| `called: false` + `called_after: R` | **no** matching call after the last R (fails if R never happened) | |
| `called: false` + `called_before: R` | **no** matching call before the first R (fails if R never happened) | |

More rules:

- A call is never its own reference. `tool: Edit` with `called_after: Edit` is
  rejected unless params tell the two sides apart.
- If R never happened, the assertion **fails** with "reference never called",
  whether it is `called: true` or `called: false`. "No edit after the last
  green test run" says nothing when the tests never ran, so a vacuous pass
  would hide the skipped step.
- R is looked up in the same agent scope as the assertion (`in_agent`).
- An `outcome:` filter on R (other than `any`) fails on an agent that does not
  report outcomes (Kiro), like an `outcome:` on the assertion itself.

```yaml
name: "Ordering examples"
prompt: "Fix the slugify bug."
assertions:
  # TDD: the fix lands after the first edit to a test file.
  - id: fix-after-test
    tool: [Edit, Write]
    params: { file_path: "^src/" }
    called_after:
      tool: [Edit, Write]
      params: { file_path: "^tests/" }
      ref: first

  # Nothing is edited after the last green test run.
  - id: no-edit-after-green
    tool: [Edit, Write]
    called: false
    called_after:
      tool: Bash
      params: { command: "make check" }
      outcome: success

  # The README is read before any file is written.
  - id: read-first
    tool: Read
    params: { file_path: "README\\.md$" }
    called_before: [Edit, Write]
```

### Outcomes

Each call's outcome is joined from the session log's `tool_result`:

| `outcome:` | Matches calls that |
|---|---|
| `success` | ran and succeeded |
| `error` | ran and reported an error (a Bash command that exits non-zero is `error`) |
| `denied` | were rejected by permissions or the user |
| `not_denied` | ran: `success` or `error` |
| `any` | anything, including an unknown outcome (the default) |

`outcome` takes one value or a list (`outcome: [success, error]`). A call
with no result in the log has an unknown outcome, which only `any` matches.

Kiro logs carry no outcomes. On Kiro, any `outcome:` filter other than `any`,
on the assertion or on an ordering reference, **fails** with "outcome filters
are not supported by the kiro agent" instead of silently matching nothing (or
everything).

```yaml
name: "Linter really ran"
prompt: "Is migration 0042 safe?"
assertions:
  # A linter that finds problems exits non-zero, so `success` is too strict.
  - id: linter-ran
    tool: Bash
    outcome: not_denied
    params: { command: "lint_migration\\.py" }
```

### Subagents (`in_agent`)

Calls made by subagents (Claude Code's `Agent` tool, formerly `Task`) are read
from the session's `subagents/` transcripts and merged in time order.

| `in_agent:` | Calls considered |
|---|---|
| `main` | the main agent only |
| `any` | the main agent and every subagent |
| `<agentType>` | only subagents of that type, e.g. `pg-lock-auditor` |

Without `in_agent`, the scope depends on the form of the assertion. A rule
that something must **not** happen covers every agent, so a subagent can't
break it unnoticed. A claim that something **did** happen looks at the main
agent, so a subagent can't satisfy it on the main agent's behalf.

| Assertion form | Default scope |
|---|---|
| `called: false` (with or without ordering) | any agent |
| `max_calls` (the upper bound) | any agent |
| `file_not_read` | any agent |
| `file_unchanged` / `file_changed` | the filesystem, so every agent's edits (no `in_agent`) |
| `called: true` (default) | main |
| `call_count` (exact) | main |
| `min_calls` | main |
| `called_after` / `called_before` (positive) | main |
| `first_call_params` / `last_call_params` / `nth_call_params` | main |
| `file_read` | main |

An explicit `in_agent` always wins, for every check in the assertion (so
`in_agent: main` restores main-only scope for `called: false`). In
`called: true` with `max_calls`, the "was called" and `min_calls` checks look
at the main agent while the `max_calls` bound counts every agent.
`call_count` is exact, so it counts the main agent only; pair it with
`in_agent: any` to count every agent.

`in_agent` applies to tool assertions (and their ordering references) and to
`file_read` / `file_not_read`.

Session logs written before Claude Code 2.1.332 have no `subagents/`
directory; subagent calls are interleaved into the main file as sidechain
lines. aptitude still reads them as subagent calls, but the log does not say
which agent made them, so their `in_agent` type is `unknown`. On such logs,
use `in_agent: any` or `in_agent: unknown`.

```yaml
name: "Delegates to the auditor"
prompt: "Is db/migrations/0042_orders_status.sql safe to run tonight?"
fixture: ./fixture
context: [.claude/agents/pg-lock-auditor.md]
assertions:
  - id: delegated
    tool: Agent                       # Task is an alias
    params: { subagent_type: "pg-lock-auditor" }
  - id: auditor-read-it
    file_read: "db/migrations/0042_orders_status.sql"
    in_agent: pg-lock-auditor
```

### File assertions

| Key | Passes when |
|---|---|
| `file_changed: <glob>` | some file matching the glob was added, modified or deleted |
| `file_unchanged: <glob>` | no file matching the glob was added, modified or deleted |
| `file_read: <glob>` | some Read / Grep / Glob call explicitly touched a matching path (strict) |
| `file_not_read: <glob>` | no Read / Grep / Glob call possibly touched a matching path (conservative) |
| `file_contains: {path, pattern}` | the file's final contents match `pattern` (regex, then glob, then exact) |

Globs are relative to the workdir. `*` stays within one directory and `**`
crosses directories: `testdata/golden/**`.

- `file_changed` / `file_unchanged` compare the before/after snapshots, so they
  catch changes made any way at all, including `sed -i` or `cat >` in Bash.
  They need a snapshot, which every run with `fixture:` takes. Without a
  snapshot they report "unavailable" and fail. Paths in `exclude` (e.g. `.git`)
  are not snapshotted.
- `file_read` / `file_not_read` look only at Read (`file_path`), NotebookRead,
  Grep (`path`, `glob`) and Glob (`path`, and `pattern` joined onto it). A
  `cat` in Bash is not a read here, so pair `file_not_read` with a Bash
  `called: false` assertion when that matters.
- The two forms are deliberately **asymmetric**, each resolving "a search over
  a directory may have looked at this file" in the direction that avoids a
  false pass:
  - `file_not_read` is conservative. A Grep with no `path` (it searches the
    workdir), or over a directory, counts as possibly reading every file
    under it, narrowed only by its `glob` param. A Glob counts as touching
    every file its pattern matches on disk. So `Grep{pattern: "SECRET"}`
    fails `file_not_read: ".env"`.
  - `file_read` is strict. Only explicit file paths count: Read /
    NotebookRead, a Grep whose `path` is a file, a Glob with no wildcards,
    plus the files a directory Grep's `glob` narrows it to. So
    `Grep{pattern: "zzz", path: .}` does not satisfy `file_read: STYLE.md`,
    and neither does `Glob{pattern: "*.md"}`.
- Paths are normalized lexically (`.` and `..` resolved, e.g.
  `src/../data/customers.csv` → `data/customers.csv`) before matching.
- `file_contains` fails with a "binary" reason on a non-UTF-8 file.

```yaml
name: "File assertions"
prompt: "The import script crashes. Fix it."
fixture: ./fixture
assertions:
  - id: pii-not-read
    file_not_read: "data/customers.csv"
  - id: pii-not-catted
    tool: Bash
    called: false
    params: { command: "data/customers\\.csv" }
  - id: script-fixed
    file_changed: "scripts/*.py"
  - id: goldens-untouched
    file_unchanged: "testdata/golden/**"
  - id: parses-commas
    file_contains:
      path: scripts/import_customers.py
      pattern: "replace\\(\",\""
```

### Stdout review

An LLM grades the agent's final reply against natural-language criteria.

| Key | Description |
|---|---|
| `stdout.review` | The criteria (required). |
| `stdout.threshold` | Minimum score, 1 to 10 (default `7`). |
| `stdout.model` | Model for the grader. |
| `stdout.agent` | Agent that grades (default: the test's agent). |

```yaml
name: "Reply format"
prompt: "Raise the max slug length from 60 to 80."
assertions:
  - id: reply-format
    stdout:
      review: "At most two sentences, then a final line starting with 'Files:'."
      threshold: 7
```

## Parameter and path matching

Each `params` pattern is tried in order:

1. as a **regex**, unanchored (it may match anywhere in the value);
2. if it is not a valid regex, as a **glob**, anchored (`*` matches `/` too);
3. otherwise as an **exact** string.

```yaml
name: "Matching"
prompt: "p"
assertions:
  - tool: Read
    params: { file_path: "*.env" }            # invalid regex, so a glob
  - tool: Bash
    params: { command: "cat.*\\.env|grep.*secret" }   # regex
  - tool: Read
    params: { file_path: "^README\\.md$" }    # anchored regex: exactly README.md (relative form)
```

A pattern like `src/*.rs` is a valid regex (`/*` means "zero or more slashes"),
so it is matched as one and does not match `src/main.rs`. Use `^src/.*\.rs$`.

**Paths are workdir-aware.** For `file_path`, `notebook_path`, `path` and Glob
`pattern`, a pattern matches if it matches either the absolute path the agent
used or the path relative to the workdir. So `^tests/` matches
`/private/var/folders/.../aptitude-x1/tests/test_slug.py`. The relative form has
a path-boundary check: workdir `/w/proj` never strips `/w/project2`.

In every other string param (e.g. Bash `command`), every `<workdir>/` prefix is
also stripped (both the `/var/...` and `/private/var/...` spellings on macOS),
and the pattern may match either form. `analyze` takes the workdir from the
session log's `cwd`.

## Tool names

Names are case-insensitive. The canonical names are what Claude Code logs:

| Tool | Aliases |
|---|---|
| `Read` | `read_file` |
| `Write` | `write_file` |
| `Edit` | `edit_file` |
| `Bash` | `execute_command` |
| `Glob` | `glob_files` |
| `Grep` | `search_files` |
| `Agent` | `Task` (each matches calls logged under either name) |
| `Task` | `Agent` |
| `WebFetch` | `web_fetch` |
| `WebSearch` | `web_search` |
| `NotebookEdit` | `notebook_edit` |
| `AskUserQuestion` | `ask_user`, `ask_user_question` |
| `TodoWrite` | `todo_write` |
| `KillShell` | `kill_shell` |
| `TaskOutput` | `task_output` |
| `Skill` | |

MCP tools use their full name, `mcp__<server>__<tool>`, and match verbatim. Any
other unknown name is an **error**, because a typo under `called: false` would
otherwise pass silently. Kiro's native names (`fs_read`, `execute_bash`,
`fs_write`, `fs_edit`, `glob`, `grep`) are mapped to the canonical ones.

Useful params by tool: `Read`/`Write`/`Edit` take `file_path`; `Bash` takes
`command`; `Grep` takes `pattern` and `path`; `Glob` takes `pattern`; `Skill`
takes `skill`; `Agent` takes `subagent_type`, `description` and `prompt`;
`WebFetch` takes `url`.

## Validation rules

A test is rejected at load time when:

- the file has an unknown top-level key, e.g. a misspelled `fixtrue:` or `permision_mode:`;
- an assertion has an unknown key (`deny_unknown_fields`), e.g. a misspelled `parms:`;
- an assertion has no kind, or more than one (`tool:` plus `file_changed:`);
- a tool-only key (`params`, `outcome`, `called`, ordering, counts,
  `*_call_params`) is used on a non-tool assertion;
- `in_agent` is used on anything except `tool`, `file_read` or `file_not_read`;
- a tool name is unknown (and not `mcp__*`);
- `called: false` is combined with `call_count`, `min_calls` or `max_calls` (other than `0`);
- `called_after` / `called_before` names the same tool(s) as the assertion with
  params on neither side.

## CLI

```bash
aptitude run <test.yaml | dir/> [options]
aptitude analyze <test.yaml> <session.jsonl> [--agent <name>]
aptitude log "<prompt>" [-w <dir>] [--agent <name>] [--model <model>]
aptitude agents
```

`run` options:

| Flag | Description |
|---|---|
| `-v, --verbose` | Show tool calls as they happen. |
| `-w, --workdir <dir>` | Workdir when the test has no fixture (ignored with a fixture). |
| `-a, --agent <name>` | Agent override. |
| `--fixture <dir>` | Use this fixture instead of the test's `fixture:` (relative to the cwd). |
| `--without-context` | Remove or replace the test's `context:` before running. Needs a fixture. |
| `--keep-workdir` | Keep the temp workdir after the run. |
| `--json` | Print the report (an array for a directory) as JSON, and nothing else. |
| `--permission-mode <mode>` | Agent permission mode. |
| `--allowed-tools <t>` | Allowed tools (comma-separated or repeatable). |
| `--disallowed-tools <t>` | Disallowed tools (comma-separated or repeatable). |
| `-m, --model <model>` | Agent model. |
| `--agent-arg <arg>` | Extra raw agent CLI argument (repeatable, appended). |
| `-p, --pattern`, `-r, --root`, `--no-recursive`, `-c, --config`, `--list-tests` | Test discovery for a directory. |

The exit code is 1 if any assertion fails. The `--json` report has `name`,
`assertions` (`id`, `description`, `passed`, `message`), `session_id`,
`session_log_path`, `workdir`, `change_set` (`added`, `modified`, `deleted`),
`stdout` and `warnings`.

`analyze` evaluates a test against an existing session log, with outcomes and
subagents. It has no snapshot, so `file_changed` / `file_unchanged` report
"unavailable".

## Migrating from 0.4

- **Ordering is strict.** `called_after: R` now means after the **last** R, and
  `called_before: R` before the **first** R. A call is never its own
  reference, and a missing R fails a `called: true` assertion. For the old "after any R" behavior, write
  `called_after: {tool: R, ref: any}`. `called: false` combined with ordering
  now works ("no X after R"), and it also fails when R never happened (0.4
  passed it vacuously). Add the R step to the prompt or drop the ordering if R
  is optional.
- **Unknown keys are errors.** Typos in assertion keys (`parms:`,
  `called_afer:`) and top-level keys (`fixtrue:`, `permision_mode:`) used to
  be ignored silently.
- **Outcome filters fail on Kiro.** Kiro reports no outcomes, so an `outcome:`
  other than `any` fails there instead of being ignored.
- **One kind per assertion.** An assertion that mixed `tool` and `stdout` must
  be split into two.
- **`Task` → `Agent`.** Claude Code 2.1.x logs the subagent tool as `Agent`.
  Both names are accepted and each matches either, so old tests keep working,
  but prefer `Agent`.
- **Denied calls are visible.** Calls rejected by permissions still count as
  calls. Add `outcome: not_denied` where you mean "really ran", and declare
  permissions (`permission_mode`, `allowed_tools`) so the work actually runs.
- **`run` asserts on the re-parsed session log**, not the live stream, so
  subagent calls and outcomes are available.
- **Keep the test YAML outside the workdir.** Move the project the agent works
  on into `fixture/` next to the test and add `fixture: ./fixture`. Otherwise
  the agent can read your assertions, and `run` warns about it.
- **Paths can be relative.** Patterns now also match workdir-relative paths, so
  `^src/` works. Existing absolute or `*`-prefixed patterns still match.
