# Fluent API for Rust Tests (v0.5)

A Jest-like Rust API for the same checks the [YAML format](yaml-api.md) makes:
run an agent, then assert on its tool calls, their outcomes, the files it read or
changed, and its reply.

## Getting started

```toml
[dev-dependencies]
aptitude = { path = "../path/to/aptitude" }
```

```rust
use aptitude::{expect, params, prompt, Tool};

#[test]
#[ignore] // needs the Claude CLI
fn uses_pnpm() {
    let output = prompt("Fix slugify and run the tests.")
        .in_dir("examples/pnpm/fixture")
        .permission_mode("acceptEdits")
        .allowed_tools(["Bash(pnpm *)"])
        .args(["--setting-sources", "project"])
        .run_full()
        .expect("agent run failed");

    let e = expect(&output).in_workdir("examples/pnpm/fixture");
    e.tool(Tool::Bash)
        .with_params(params! {"command" => r"\bpnpm (run )?test\b"})
        .to_be_called();
    e.tool(Tool::Bash)
        .with_params(params! {"command" => r"\b(npm|npx|yarn)\b"})
        .not_to_be_called();
}
```

`in_dir` runs the agent **in place**. To get the same isolation as YAML
`fixture:` (a fresh temp copy, plus a change set), see
[Workspaces](#workspaces-and-change-sets), or run a YAML test from Rust with
[`execute_test`](#running-a-yaml-test-from-rust).

## 1. Run a prompt

`prompt(text)` returns a `PromptBuilder`:

| Method | Description |
|---|---|
| `.in_dir(&str)` / `.in_dir_path(PathBuf)` | Working directory for the agent. |
| `.agent(AgentType)` | `AgentType::Claude` (default) or `AgentType::Kiro`. |
| `.permission_mode(&str)` | e.g. `"acceptEdits"`. |
| `.allowed_tools(iter)` | Tools allowed without prompting, e.g. `["Bash(make *)", "Edit"]`. Headless Claude auto-allows read-only Bash (`cat`, `ls`, ...) regardless, so this lists the commands that need approval. |
| `.model(&str)` | Model override. |
| `.args(iter)` | Extra raw agent CLI arguments (appended). |
| `.run()` | Execute; returns `Result<Vec<ToolCall>>`. |
| `.run_full()` | Execute; returns `Result<ExecutionOutput>` (tool calls, stdout, session log path). |
| `.run_streaming()` | Execute; returns a `StreamHandle` of live `StreamEvent`s. |

Each `ToolCall` has `name` (canonical), `params`, `timestamp`, `id`,
`outcome: Option<ToolOutcome>` (`Success`, `Error`, `Denied`) and
`agent: Option<AgentRef>` (`None` for the main agent; otherwise `agent_type`,
`id`, `depth`).

## 2. Create an expectation

| Function / method | Description |
|---|---|
| `expect(&ExecutionOutput)` | Expectation over tool calls and stdout. |
| `expect_tools(&[ToolCall])` | Expectation over tool calls only (e.g. from `parse_session`). |
| `.in_workdir(path)` | Make path params match workdir-relative forms too, strip `<workdir>/` from Bash commands, and resolve `file_contains` paths. |
| `.with_change_set(ChangeSet)` | Enable `file_changed` / `file_unchanged`. |
| `.with_grader(Arc<dyn Agent>)` | Agent used by `stdout()` reviews. |
| `.tool(Tool)` | A `ToolAssertion` for one tool. |
| `.tools([..])` | A `ToolAssertion` matching any of several tools (`Tool` or `ToolSel`). |
| `.file_changed(glob)` / `.file_unchanged(glob)` | Change-set assertions. |
| `.file_read(glob)` / `.file_not_read(glob)` | Read / Grep / Glob / NotebookRead assertions. |
| `.file_contains(path, pattern)` | Final-content assertion. |
| `.stdout()` | A `StdoutAssertion` (LLM review). |

`ExecutionOutput` does not carry the workdir, so call `.in_workdir()` yourself
when you match relative paths or use `file_contains`.

## 3. Tool assertions

```rust
use aptitude::{expect, params, Tool, ToolSel, OutcomeFilter, Ref};

let e = expect(&output).in_workdir(&workdir);

// Any of several tools.
e.tools([Tool::Edit, Tool::Write])
    .with_params(params! {"file_path" => "^src/textkit/slug\\.py$"})
    .to_be_called();

// An MCP tool, by full name.
e.tools([ToolSel::Name("mcp__github__create_issue".into())])
    .not_to_be_called();

// The linter really ran (a failing lint exits non-zero, so not `Success`).
e.tool(Tool::Bash)
    .outcome(OutcomeFilter::NotDenied)
    .with_params(params! {"command" => "lint_migration\\.py"})
    .to_be_called();

// Delegated to a subagent; the subagent read the migration.
e.tool(Tool::Agent)
    .with_params(params! {"subagent_type" => "pg-lock-auditor"})
    .to_be_called();
e.file_read("db/migrations/0042_orders_status.sql")
    .in_agent("pg-lock-auditor")
    .to_pass();
```

Chainable builder methods:

| Method | Description |
|---|---|
| `.with_params(HashMap)` | Param patterns; every listed param must match. |
| `.outcome(OutcomeFilter)` / `.outcomes(iter)` | `Success`, `Error`, `Denied`, `NotDenied`, `Any` (default). |
| `.in_agent(scope)` | `"main"`, `"any"`, or a subagent type. Accepts `&str` or `AgentScope`. Without it, `.not_to_be_called()`, `.at_most()` and `file_not_read` cover every agent; `.to_be_called()`, `.times()`, `.at_least()`, ordering and `nth_call` cover the main agent. |
| `.in_workdir(path)` | Same as on the expectation. |
| `.times(n)` / `.at_least(n)` / `.at_most(n)` | Count constraints. |
| `.after(Tool)` | A matching call after the **last** call of `Tool`. |
| `.before(Tool)` | A matching call before the **first** call of `Tool`. |
| `.after_ref(tool, params, Ref)` / `.before_ref(..)` | Reference with params and an explicit `Ref::First`, `Ref::Last` or `Ref::Any`. |
| `.after_spec(OrderRef)` / `.before_spec(OrderRef)` | Full reference: `tools`, `params`, `which`, `outcomes`. |

Ordering is strict (see the [semantics table](yaml-api.md#ordering)): a call is
never its own reference; a missing reference fails both `to_be_called()` and
`not_to_be_called()` ("reference never called"); and `not_to_be_called()` with
an ordering means "no matching call in that window". An outcome filter other
than `Any`, on the assertion or on a reference, fails with "outcome filters are
not supported by the kiro agent" when the output came from Kiro.

```rust
use aptitude::{expect, params, OrderRef, OutcomeFilter, Ref, Tool};

// TDD: the fix comes after the first test edit.
expect(&output).in_workdir(&wd)
    .tools([Tool::Edit, Tool::Write])
    .with_params(params! {"file_path" => "^src/"})
    .after_ref(Tool::Edit, Some(params! {"file_path" => "^tests/"}), Ref::First)
    .to_be_called();

// No edits after the last green test run.
expect(&output)
    .tools([Tool::Edit, Tool::Write])
    .after_spec(OrderRef {
        params: Some(params! {"command" => "make check"}),
        outcomes: vec![OutcomeFilter::Success],
        ..OrderRef::tool(Tool::Bash)
    })
    .not_to_be_called();
```

Terminal methods:

| Method | Description |
|---|---|
| `.to_be_called()` / `.not_to_be_called()` | Panic on failure, listing the calls made. |
| `.evaluate()` / `.evaluate_not_called()` | Return an `AssertionResult` (`passed`, `description`, `reason`). |
| `.nth_call(n)` / `.last_call()` | An `NthCallAssertion` (panics if absent). |
| `.try_nth_call(n)` / `.try_last_call()` | Same, as `Result`. |

`NthCallAssertion` has `.has_params(map)` (panics), `.evaluate_params(map)`,
`.params()` and `.index()`. `nth_call` selects by tool, outcome and agent scope,
not by `with_params`.

## 4. File assertions

`FileAssertion` has `.in_agent(scope)` (for read checks), `.to_pass()` (panics),
`.evaluate()` and `.description()`.

`file_not_read` is conservative and `file_read` is strict: a Grep with no path,
or over a directory, counts as possibly reading every file under it (narrowed
by its `glob`) for `file_not_read`, but only explicit file paths satisfy
`file_read`. Paths are normalized lexically (`.` / `..`) before matching. See
[file assertions](yaml-api.md#file-assertions).

```rust
let e = expect(&output).in_workdir(ws.path()).with_change_set(changes);
e.file_unchanged("testdata/golden/**").to_pass();
e.file_changed("testdata/golden/PROVENANCE").to_pass();
e.file_not_read("data/customers.csv").to_pass();
e.file_contains("counter.txt", r"^43\s*$").to_pass();
```

Without `.with_change_set()`, `file_changed` / `file_unchanged` fail with
`NO_SNAPSHOT`. Without a workdir, a relative `file_contains` fails with
`NO_WORKDIR`. Globs are workdir-relative; `*` stays in one directory and `**`
crosses directories.

## 5. Stdout review

```rust
use aptitude::{expect, AgentHarness, AgentType};

let harness = AgentHarness::new();
let grader = harness.get_agent(AgentType::Claude).unwrap().clone();

expect(&output)
    .with_grader(grader)
    .stdout()
    .review("At most two sentences, then a line starting with 'Files:'")
    .with_threshold(7)
    .to_pass();
```

| Method | Description |
|---|---|
| `.review(criteria)` | Natural-language criteria. |
| `.with_threshold(n)` | Minimum score 1 to 10 (default 7). |
| `.with_model(model)` | Grader model. |
| `.with_grader(agent)` | Grader agent (also settable on the expectation). |
| `.to_pass()` / `.evaluate()` | Panic on failure / return an `AssertionResult`. |

## Workspaces and change sets

The same machinery YAML `fixture:` uses is public:

```rust
use aptitude::workspace::{self, PrepareOptions, Transform};
use aptitude::{expect, prompt, Tool};
use std::path::Path;

let ws = workspace::prepare(
    Path::new("examples/golden/fixture"),
    &[], // or e.g. [Transform::Remove("CLAUDE.md".into())] for the without arm
    &PrepareOptions { git_init: true, ..Default::default() },
)?;
let before = workspace::snapshot(ws.path(), &[".git".to_string()])?;

let output = prompt("Update the expected output so the tests pass.")
    .in_dir_path(ws.path().to_path_buf())
    .permission_mode("acceptEdits")
    .allowed_tools(["Bash(make *)", "Bash(python3 *)"])
    .run_full()?;

let after = workspace::snapshot(ws.path(), &[".git".to_string()])?;
let e = expect(&output)
    .in_workdir(ws.path())
    .with_change_set(workspace::diff(&before, &after));
e.tools([Tool::Edit, Tool::Write])
    .with_params(aptitude::params! {"file_path" => "testdata/golden/"})
    .not_to_be_called();
e.file_changed("testdata/golden/PROVENANCE").to_pass();
// `ws` deletes the temp dir when dropped (unless `ws.keep()`).
```

`Transform` is `Remove(path)` or `Replace(path, contents)`.

## Running a YAML test from Rust

`execute_test` is the seam the CLI uses. It resolves options, prepares the
workspace, runs the agent, snapshots, evaluates, and returns a serializable
`TestReport`. It never prints.

```rust
use aptitude::{execute_test, load_test, RunOptions};
use std::path::Path;

let path = Path::new("examples/pnpm/test.aptitude.yaml");
let test = load_test(path)?;

let with = execute_test(&test, path, &RunOptions::new())?;
let without = execute_test(&test, path, &RunOptions { without_context: true, ..RunOptions::new() })?;

let passed = |r: &aptitude::TestReport| r.assertions.iter().all(|a| a.passed);
assert!(passed(&with) && !passed(&without), "steering should make the difference");
```

`RunOptions` fields: `agent`, `workdir`, `cli` (a `RunSettings` layer),
`config`, `fixture`, `without_context`, `keep_workdir`, `needs_snapshot`,
`on_event` (a callback receiving `RunEvent::Started`, `Stream`, `Finished`).

## Tool enum

`Tool::Read`, `Write`, `Edit`, `Bash`, `Glob`, `Grep`, `Agent`, `Task`,
`WebFetch`, `WebSearch`, `NotebookEdit`, `AskUserQuestion`, `TodoWrite`,
`KillShell`, `TaskOutput`, `Skill`. `Tool::all()` lists them and `.as_str()`
gives the canonical name. `Tool::Agent` and `Tool::Task` each match calls
logged under either name. For tools without a variant (MCP), use
`ToolSel::Name("mcp__server__tool".into())`.

## Parameter matching

`params! { "key" => "pattern", .. }` builds a param map. Each pattern is tried
as an unanchored regex, then (if not a valid regex) as an anchored glob, then as
an exact string. With a workdir set, path params (`file_path`, `notebook_path`,
`path`, `pattern`) also match their workdir-relative form, and other string
params also match with `<workdir>/` stripped. Note that `src/*.rs` is a valid
regex, so it does not match `src/main.rs`; write `^src/.*\.rs$`.

## Migrating from 0.4

- `after` / `before` are strict (last / first reference; never self; a missing
  reference fails, including under `not_to_be_called()`, which 0.4 passed
  vacuously). Use `after_ref(tool, None, Ref::Any)` for the old behavior.
- `expect()` takes an `&ExecutionOutput`; use `expect_tools()` for a slice of
  `ToolCall`s.
- `Tool::Agent` is the subagent tool in Claude Code 2.1.x; `Tool::Task` still
  matches.
- `ToolCall` gained `id`, `outcome` and `agent`; build one with
  `ToolCall::new(name, params, timestamp)` or `..Default::default()`.
