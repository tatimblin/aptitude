# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build and Run Commands

```bash
# Build the project (default features: yaml, kiro)
cargo build

# Run tests
cargo test

# Run a single test
cargo test test_name

# Run the aptitude binary
cargo run -- <subcommand>

# Run with release optimizations
cargo build --release

# Build without optional features
cargo build --no-default-features --features yaml   # yaml only, no Kiro
```

### Feature flags (Cargo.toml)

- `yaml` (default) — enables the YAML test format (`serde_yaml`). Gates the `yaml` module.
- `kiro` (default) — enables the Kiro agent adapter (`rusqlite`). Gates `agents::kiro`.

## CLI Usage

The `aptitude` binary has these subcommands:

```bash
# Run a test (executes an agent with the prompt and asserts on results)
cargo run -- run <test.yaml> [-v] [-w <workdir>] [--agent <name>]
cargo run -- run <tests_directory/> [--pattern <glob>] [--no-recursive] [--list-tests]
#   run options: --permission-mode <m> --allowed-tools <t> --disallowed-tools <t>
#                --model <m> --agent-arg <a> (repeatable) --fixture <dir>
#                --without-context --keep-workdir --json
#   run --stats <path>: assertion discrimination from .aptitude/runs.jsonl (no agent runs)

# Analyze an existing session log against a test (no execution; workdir from the log's cwd)
cargo run -- analyze <test.yaml> <session.jsonl> [--agent <name>]

# List registered agents and their availability
cargo run -- agents

# Execute a prompt and print tool calls without assertions
cargo run -- log "<prompt>" [-w <workdir>] [--agent <name>] [--model <model>]

# Measured steering usage from session logs (loads, skills, skill files; see docs/profile.md)
cargo run -- profile [path] [--runs|--sessions <glob>] [--since 14d] [--sections] [--json] [--pprof out.pb.gz]

# Lint steering; --base <ref> adds the diff rules (section-removed, steps-reordered, ...)
cargo run -- lint [--base <ref>]

# CI: lint + tests covering changed steering; --behavior-diff diffs tool calls base vs changed
cargo run -- check --changed[=<ref>] [--behavior-diff --runs 2 --test <t> --model <m>]

# A/B a test: N runs as-is, N runs with --without-context, print pass counts
scripts/ab.sh <test.yaml> [N]

# Steering lint (docs/design/steering-lint.md)
cargo run -- model [path] [--files] [--json]
cargo run -- lint [paths] [--format text|json|sarif] [--max-warnings N] [--rule R] [--hook]
cargo run -- hook install|uninstall [--user] [--absolute]   # bare `aptitude` if on PATH
cargo run -- prune <file:line | item-id> [--runs N] [--model M] [--apply] [--json]
#   [--dry-run]  coverage, cached sensitivity, assertion overlap, planned runs; no runs
#   [--suggest-test]  test YAML skeleton for the item on stdout (no LLM)
cargo run -- trigger <skill> [--all] [--generate | --from-logs] [--runs N] [--with-siblings]
cargo run -- check [--changed[=<base>]] [--no-run] [--json]   # lint + tests/triggers for changed steering
```

Agent resolution order for `run`: `--agent` flag > test file `agent:` field > default (`claude`).
Agent options precedence: CLI flags > test file > `.aptitude.yaml` `defaults:` (scalars and
lists replace; `agent_args` append).

## Architecture

This is a test harness for validating AI agent behavior against steering guides. It executes
an agent (Claude Code or Kiro) with a prompt and asserts on the tool calls the agent makes,
and optionally grades the agent's text output with an LLM.

The design centers on an **agent abstraction layer**: canonical tool names are defined once,
and each agent adapter maps its native tool names and session-log format onto them, so
assertions are written against canonical names regardless of which agent produced them.

### Top-level modules (`src/`)

- **main.rs** — CLI entry point (`clap`). Dispatches the subcommands (steering ones to `cli/`), builds `RunOptions`
  from flags, renders `TestReport`s (text or `--json`), and sets exit codes. No test logic.
- **lib.rs** — Library crate root; re-exports the public API (fluent API, agents, prompt
  builder, review, streaming, YAML, `execute_test`, workspace, reports).
- **execute.rs** *(feature `yaml`)* — `execute_test(&Test, path, &RunOptions) -> TestReport`:
  resolves options (CLI > test > config), prepares the fixture workspace (applying
  `--without-context` transforms), snapshots before/after, runs the agent, re-parses the
  session log (`parse_session`, so outcomes + subagents are present), evaluates assertions.
  Never prints; progress goes to the `on_event` callback.
- **workspace.rs** — `prepare(fixture, &[Transform], &PrepareOptions) -> Workspace`: copies a
  fixture to a unique temp dir (dotfiles yes, `.git` and test files no, escaping/absolute
  symlinks resolved), applies `Transform::Remove/Replace`, optional `git init` + commit,
  deletes on drop unless kept. `snapshot` / `diff` produce a `ChangeSet`.
- **report.rs** — Serializable `TestReport` / `AssertionReport` (stable ids) / `ChangeSet`.
- **evidence.rs** — Run evidence from the session log (`skill_not_invoked`, `script_errors`,
  `denials` with the prescribing SKILL.md line, `outside_reads`, `unused_allow_rules`),
  attached to `TestReport.evidence`; plus ledger-append helpers (`LedgerTarget`).
- **ledger.rs** — The run ledger `<root>/.aptitude/runs.jsonl` (`RunRecord` per agent run).
- **stats.rs** *(feature `yaml`)* — Assertion discrimination from the ledger (as-is vs
  without-context rates, labels, flaky tests) for `run --stats` and `check`.
- **paths.rs** — Workdir-relative path helpers with a path-boundary check and the macOS
  `/var` ↔ `/private/var` aliases; used by matchers, file assertions and output.
- **parser.rs** — Parses Claude Code JSONL session logs into
  `ToolCall { name, params, timestamp, id, outcome, agent }`. Joins `tool_result`s by
  `tool_use_id` into `ToolOutcome` (`Success`/`Error`/`Denied`), and loads
  `<session>/subagents/agent-*.jsonl` (+ `.meta.json`) tagging calls with `AgentRef`.
  `parse_line_internal` is reused by the streaming module.
- **config.rs** — Loads/discovers `.aptitude.yaml` (test glob pattern, recursion, excludes, and a
  `defaults:` block of `RunSettings`). Defaults are embedded at compile time from
  `default.aptitude.yaml`. `RunSettings::resolve` implements the option precedence.
- **discovery.rs** — Walks a directory (via `walkdir`) applying the config's pattern/excludes to
  find test files.
- **streaming.rs** — Polling-based session-log tail. Spawns the agent, watches `~/.claude/projects/`
  for the new session file, and emits `StreamEvent`s (`ToolCall`, `SessionDetected`, `Error`) over
  an `mpsc` channel. Display only: assertions run on the re-parsed log.
- **output.rs** — `OutputFormatter` / `OutputConfig` for terminal presentation, including OSC 8
  hyperlinks for session paths and workdir-relative path shortening.
- **prompt.rs** — `prompt(...)` builder (`PromptBuilder`) for the fluent Rust API: workdir, agent,
  `.permission_mode()`, `.allowed_tools()`, `.model()`, `.args()`, then `.run()` (→ `Vec<ToolCall>`)
  or `.run_full()` (→ `ExecutionOutput`).
- **review.rs** — LLM-powered stdout grading protocol: builds the grading prompt, parses the
  JSON `{score, reasoning}` response, and evaluates against a threshold. CLI invocation is
  delegated to a grader agent passed in by the caller.

### Steering lint (`src/steering/`, `src/lint/`, `src/experiment/`, `src/trigger/`, `src/cli/`)

- **steering/** — the steering model: discovers sources (CLAUDE.md, rules, skills, settings),
  parses markdown into items with stable IDs (`<path>#<heading-slugs>/<fnv8>[.n]`), extracts
  and resolves refs conservatively (Missing only when clearly missing), assigns load modes.
- **lint/** — `diagnostic.rs` (Diagnostic, Edit, Rule trait), `engine.rs` (preset/extends/rules
  resolution with origins), YAML and script rules, inline ignores, text/JSON/SARIF output;
  `rules/` holds the built-ins (facts on by default; opinions in `aptitude:suggested` or
  by name only: `misplaced`, `prose-deny`, `conflict`).
- **experiment/** — `coverage` (tests' `context:` → sources), `edit` (typed edits → transforms),
  `prune` (sensitivity check, variant runs, cached per-test verdicts; assertion overlap of
  the item's terms with the covering tests' assertions; `--dry-run` plan; `--suggest-test`).
- **trigger/** — skill trigger rates: prompts file (`tests/{skill}/triggers.yaml`, config
  `trigger.prompts`; old in-skill `aptitude.triggers.yaml` read with a deprecation note),
  `--generate`, `--from-logs` mining, runs plus `trigger.confirm_runs` reruns of misses.
- **cli/** — one module per steering subcommand; `lint_hook.rs` is the PostToolUse hook
  (pre-edit baseline from `originalFile`, never runs script rules, exits 0 on any error);
  `check.rs` is `aptitude check` (base detection via git, changed files → tests via
  coverage, a `CheckRunner` trait so selection and exit codes are tested with stubs).

Live Claude Code log/hook facts these rely on: `tests/fixtures/claude-2.1.332/FACTS.md`.

### Agent abstraction (`src/agents/`)

- **mod.rs** — Defines the `Agent` trait (`execute`, `parse_session`, `tool_mapping`,
  `supports_streaming`, `is_available`, `grade`/`grade_async`), `ExecutionConfig`,
  `AgentOptions` (permission mode, allowed/disallowed tools, model, extra args),
  `RawExecutionResult`, and `ToolNameMapping` (agent-native → canonical name map).
- **harness.rs** — `AgentHarness` facade + `AgentType` enum. Registers built-in agents,
  resolves them, executes (sync or streaming), normalizes tool names to canonical form, and
  exposes grading. `ExecutionOutput` / `NormalizedResult` are the normalized results.
- **claude.rs** — `ClaudeAdapter`. Runs `claude --print` (mapping `AgentOptions` to
  `--permission-mode`, `--allowedTools`, ...), locates the resulting session log under
  `~/.claude/projects/`, parses it (with subagents) via `parser.rs`. Supports streaming.
- **kiro.rs** *(feature `kiro`)* — `KiroAdapter`. Runs `kiro chat --no-interactive`; Kiro stores
  session data in a SQLite database (`rusqlite`) rather than JSONL, so it has its own parsing path.
  Supports only the `model` and extra-args options; others are an error. No outcomes.

### Fluent API (`src/fluent/`)

Jest-like assertion API for writing tests in Rust with `#[test]`.

- **mod.rs** — Re-exports `expect`, `expect_tools`, `Tool`, `ToolSel`, assertion types.
- **tool.rs** — `Tool` enum (canonical tool names; `Agent` and `Task` match each other) and
  `ToolSel { Known(Tool), Name(String) }` for `mcp__*` tools.
- **builder.rs** — `ExecutionExpectation` (`.in_workdir()`, `.with_change_set()`, `.tool()`,
  `.tools([..])`, `.file_*()`, `.stdout()`) and `ToolAssertion` (`.with_params()`, `.outcome()`,
  `.in_agent()`, `.times()`/`.at_least()`/`.at_most()`, strict `.after()`/`.before()`,
  `.after_ref()`/`.before_ref()`/`.after_spec()`, `.nth_call()`/`.last_call()`,
  `.to_be_called()`/`.not_to_be_called()`, `.evaluate()`). Also `OutcomeFilter`, `AgentScope`,
  `Ref`, `OrderRef`.
- **files.rs** — `FileAssertion`: `file_changed`/`file_unchanged` (change set),
  `file_read`/`file_not_read` (Read/Grep/Glob/NotebookRead only), `file_contains`.
- **matchers.rs** — Parameter matching: regex-first, then glob, then exact; path params also
  match their workdir-relative form. `params!` macro.
- **stdout.rs** — `StdoutAssertion` for LLM-graded stdout review (`.review()`, `.with_threshold()`,
  `.with_model()`, `.with_grader()`, `.to_pass()`).
- **tests.rs** — Unit tests for the fluent API.

### YAML test format (`src/yaml/`, feature `yaml`)

- **mod.rs** — Re-exports `load_test`, `load_test_with_options`, `run_yaml_test`, `Test`,
  `Assertion`, `TestOptions`, `TestResult`.
- **parser.rs** — Deserializes YAML test files into `Test` / `Assertion` structs
  (`deny_unknown_fields`, exactly one kind per assertion) and validates key combinations,
  tool names, and ordering self-references.
- **test_options.rs** — `TestOptions`: the test-level run options (`fixture`, `context`, `git`,
  `permission_mode`, `allowed_tools`, `disallowed_tools`, `model`, `agent_args`), deserialized
  from the same file; builds `--without-context` transforms.
- **runner.rs** — Evaluates a parsed `Test` against tool calls, stdout, workdir and change set,
  producing `EvaluatedAssertion`s with stable ids. Bridges YAML assertions to the fluent API and
  the review module.

## Test File Format (YAML)

Keep the test YAML outside the agent's workdir: put the project in `fixture/` next to it.

```yaml
name: "Test name"
prompt: "The prompt to send to the agent"
agent: claude                 # optional; default "claude"
fixture: ./fixture            # copied to a fresh temp dir per run (relative to this file)
context:                      # steering under test; --without-context removes/replaces it
  - CLAUDE.md
  - { path: .claude/CLAUDE.md, without: CLAUDE.without.md }  # `without` is relative to this file
git: init                     # optional
permission_mode: acceptEdits
allowed_tools: ["Bash(make *)"]
agent_args: ["--setting-sources", "project"]
mcp: allow                    # optional; default isolated (--strict-mcp-config, keeps project .mcp.json)
template: true                # optional; render {{today-3d}} / {{now}} in prompt + fixture files (or a glob list)
assertions:
  - id: some-edit             # optional stable id
    tool: [Edit, Write]       # one name or a list; mcp__server__tool allowed
    params:
      file_path: "^src/"      # regex, else glob, else exact; abs or workdir-relative
  - tool: Bash
    outcome: not_denied       # success | error | denied | not_denied | any
    params: { command: "make check" }
  - tool: [Edit, Write]
    called: false             # "no edit after the last green make check"
    called_after: { tool: Bash, params: { command: "make check" }, outcome: success }
  - tool: Agent
    params: { subagent_type: "reviewer" }
  - file_read: "src/**"
    in_agent: reviewer        # main | any | <agentType>; default: any for negative forms
                              # (called: false, max_calls, file_not_read), main otherwise
  - file_unchanged: "testdata/**"
  - file_contains: { path: README.md, pattern: "v0\\.5" }
  - stdout:
      review: "should confirm the task completed successfully"
      threshold: 7            # 1-10, default 7
```

Ordering is strict: `called_after` = after the LAST reference, `called_before` = before the
FIRST; a call is never its own reference; a missing reference fails (`called: true`). See
`docs/yaml-api.md` for the full reference and `docs/fluent-api.md` for the Rust API.

## Testing Notes

- Tests that actually invoke an agent CLI are marked `#[ignore]` (they require `claude`/`kiro`
  installed and configured); `cargo test` skips them by default.
- Property tests use `proptest` (regressions live in `proptest-regressions/`).
- Example tests live under `examples/<demo>/{test.aptitude.yaml, fixture/}` (see
  `examples/README.md`): `pnpm`, `tdd`, `reply`, `pii`, `golden`, `skill-trigger`,
  `skill-followed`, `skill-negative`, `subagent`, `claude-skill`, `kiro-increment`. `cargo test`
  checks every example loads and that its fixture and context paths exist; it never runs them.
