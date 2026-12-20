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

The `aptitude` binary has three verbs (lint / run / profile) plus four helpers:

```bash
# lint: is my steering broken? (static; --base <ref> adds the diff rules)
cargo run -- lint [paths] [--base <ref> [--all]] [--json] [--max-warnings N] [--rule R] [--hook]   # --base: new findings only
cargo run -- lint --install-hook [--user]    # PostToolUse hook: new findings in an edited file reach Claude
cargo run -- lint --uninstall-hook [--user]

# run: does my steering work? Tests (*.aptitude.yaml) and trigger files (tests/<skill>/triggers.yaml)
cargo run -- run [PATH]...   # tests and trigger files; default path: .
#   Test selection:    --pattern <glob> --root <dir> --no-recursive --config <file>
#                      --changed[=<ref>]  tests + trigger files covering steering changed since ref
#                      --list-tests       the plan: new + reused runs, est. weighted tokens (nothing runs)
#                      --max-runs N       cap for this run (config run.max_runs, 60; over it: exit 2)
#   Steering variants: --without-context
#                      --without <file:line | item-id>  as-is vs without context vs without the item
#                      --runs N  (default 1; prune.runs with --without; trigger.runs for trigger files)
#                      --stats   assertion discrimination from .aptitude/runs.jsonl (no agent runs)
#   Agent options:     --agent --model --permission-mode --allowed-tools --disallowed-tools
#                      --agent-arg (repeatable) --workdir --fixture --keep-workdir
#   Output:            -v --json
# CI: aptitude lint --base main && aptitude run --changed

# profile: what does steering cost, and what does the agent use? (static view; + session logs)
cargo run -- profile [path] [--runs | --sessions <glob>] [--since <d>] [--files] [--json]
#   [--installed [--show-projects]]  + this repo's skills used in other projects (symlinks, plugin cache)
#   [--pprof <out.pb.gz>]            pprof profile: skill › file › headings › item (go tool pprof -http=:)
#     [--pprof-base <ref>]           + <stem>.base.pb.gz / <stem>.static.pb.gz for -diff_base
#     [--pprof-split <label>]        + one file per value of origin|test|arm|model|steering_hash
#   [--base <ref> --annotate[=text|md|svg] [--base-sessions <glob>] [--json]]   steering diff since ref,
#                                    each line with the dispatches + tool calls before (base sessions) vs after
#   [--flamegraph <out.svg>]         SVG flame graph of the same stacks (footer: version, measure, sessions)
#     [--flamegraph-base <p.pb.gz>]  diff against an earlier --pprof file (tokens; other types: aptitude flamegraph)
#                                    (--label, --pprof-base, --pprof-split also apply: <stem>.static.svg, <stem>.<label>-<v>.svg)

# Draw an existing pprof profile, or the diff of two, as SVG (no repo or logs read)
cargo run -- flamegraph <new.pb.gz> [--base <base.pb.gz>] [-o out.svg] [--sample T] [--width PX] [--title T] [--names A,B] [--full]

# Version
cargo run -- --version

# Analyze an existing session log against a test (no execution; workdir from the log's cwd)
cargo run -- analyze <test.yaml> <session.jsonl> [--agent <name>]

# List registered agents and their availability
cargo run -- agents

# Execute a prompt and print tool calls without assertions
cargo run -- log "<prompt>" [-w <workdir>] [--agent <name>] [--model <model>]

# A/B a test: N runs as-is, N runs with --without-context, print pass counts
scripts/ab.sh <test.yaml> [N]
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

- **main.rs** — CLI entry point (`clap`). Dispatches `lint`/`run`/`analyze`/`profile`/`flamegraph` to `cli/`, sets
  exit codes, and holds the small `log` and `agents` commands. No test logic.
- **lib.rs** — Library crate root; re-exports the public API (fluent API, agents, prompt
  builder, review, streaming, YAML, `execute_test`, workspace, reports).
- **execute.rs** *(feature `yaml`)* — `execute_test(&Test, path, &RunOptions) -> TestReport`:
  resolves options (CLI > test > config), prepares the fixture workspace (applying
  `--without-context` transforms), snapshots before/after, runs the agent, decodes the
  session log once (a `Trace`, so outcomes + subagents are present) and hands it to the
  assertions, evidence, usage and ledger facts. Never prints; progress goes to the `on_event`
  callback.
- **workspace.rs** — `prepare(fixture, &[Transform], &PrepareOptions) -> Workspace`: copies a
  fixture to a unique temp dir (dotfiles yes, `.git` and test files no, escaping/absolute
  symlinks resolved), applies `Transform::Remove/Replace`, optional `git init` + commit,
  deletes on drop unless kept. `snapshot` / `diff` produce a `ChangeSet`.
- **report.rs** — Serializable `TestReport` / `AssertionReport` (stable ids) / `ChangeSet`.
- **evidence.rs** — Run evidence from the session log (`skill_not_invoked`, `script_errors`,
  `denials` with the prescribing SKILL.md line, `outside_reads`, `unused_allow_rules`),
  attached to `TestReport.evidence`; plus ledger-append helpers (`LedgerTarget`).
- **ledger.rs** — The run ledger `<root>/.aptitude/runs.jsonl` (`RunRecord` per agent run) and the
  content hashes its records carry (`content_hash`, `steering_hash`, `inputs` parts).
- **reasons.rs** — Claude Code denial reason codes (`bashMiss:*`, ...) → short plain text; the code itself stays in `--json`.
- **stats.rs** *(feature `yaml`)* — Assertion discrimination from the ledger (as-is vs
  without-context rates, labels, flaky tests) for `run --stats`; `measured_label` is also the `run --without` vocabulary.
- **fmt.rs** — Shared text formatting helpers (`thousands` digit grouping, `truncate_chars`).
- **paths.rs** — Workdir-relative path helpers with a path-boundary check and the macOS
  `/var` ↔ `/private/var` aliases; used by matchers, file assertions and output.
- **trace/** — The one session-log decoder. `decode_claude(main, subagent logs)` /
  `read_claude(path, settle)` read a Claude Code session (main JSONL plus
  `<session>/subagents/agent-*.jsonl` + `.meta.json`) once into
  `Trace { meta, events, texts }`: `Event::{Call, Load, Listing, Api, Prompt, Compaction,
  Injected, MaxTurns}`, calls with `Outcome { status, decided_by, reason_code (refined by
  reasons::code), text }`. `derive.rs` holds what readers take from it (`usage`,
  `api_calls`, `model_id`, `cwd`, `listed`, `seen_context`, `dispatch_spend`: each main-log Agent call's subagent spend, ...);
  `Trace::tool_calls` is the assertions' view. Kiro gets `Trace::from_calls` (no outcomes).
- **command/** — The one shell lexer: `Script::parse(cmd)` (quotes, escapes, heredoc bodies
  as data, `\` continuations, `;` `&&` `||` `|` `&`, subshells, `{ ...; }` groups, `$(...)` and
  backticks, redirects) gives `Simple` commands with spans; `shape()` is the ledger's denial
  shape. Prescription, `needs-approval`, refs, `shell_reads`, profile's reads/execs use it.
- **parser.rs** — `ToolCall { name, params, timestamp, id, outcome, agent }` (`ToolOutcome`
  `Success`/`Error`/`Denied`, `AgentRef`), a projection of the `Trace`; `parse_jsonl_*` and
  `parse_line_internal` (streaming) decode through `trace/`.
- **config.rs** — The one reader of `.aptitude.yaml`: `Config` (`Config::find`, loaded once and
  passed down) holds every key: discovery (pattern, recursion, excludes), the run side
  (`defaults:` of `RunSettings`, `ledger`, `run:` incl. `cache_ttl`, `prune:`, `trigger:`) and
  the lint side (`extends`, `rules`, `steering`; `lint::LintConfig` is built from it), plus
  `steering_config` (steering minus test fixtures). Defaults are embedded at compile time from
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

### Steering (`src/steering/`, `src/attribute/`, `src/lint/`, `src/experiment/`, `src/run/`, `src/trigger/`, `src/profile/`, `src/cli/`)

- **steering/** — the steering model: discovers sources (CLAUDE.md, rules, skills, settings),
  parses markdown into items with stable IDs (`<path>#<heading-slugs>/<fnv8>[.n]`), extracts
  and resolves refs conservatively (Missing only when clearly missing), assigns load modes.
- **lint/** — `diagnostic.rs` (Diagnostic, Rule trait), `engine.rs` (preset/extends/rules
  resolution with origins), YAML and script rules (user rules; opinions belong there, see
  `docs/rules.md`), inline ignores, text/JSON output, `diff.rs` (`--base` tree + git helpers);
  `rules/` holds the 12 built-ins, all facts or thresholds (`aptitude:facts`); `needs-approval` uses `steering/shell.rs`, shared with run evidence.
- **attribute/** — the one answer to "which steering line does this call / read / edge belong
  to", used by run evidence and profile alike: `Match<T>` (`None`/`Tie`/`One`), `command.rs`
  (a Bash command per part: basis, runners-up, ties), `ask.rs` (the `needs-approval` finding
  that predicted a denial), `paths.rs` (refs, path/template matching, Bash reads, static edges),
  `shown.rs` (a Bash result that shows a skill file's text counts as reading it),
  `store.rs` (`TextStore`: every doc version a session saw, placed on the working tree),
  `versions.rs` (logged text, else git; line diff), and `Attributor` + `InContext` (call,
  path, edge, prediction; which docs are in context at a call).
- **experiment/** — `coverage` (tests' `context:` → sources, fixture excludes), `edit`
  (removing one item → the workspace transform for the variant).
- **run/** — `run`'s steering modes, each tested with stub runners: `store.rs` (ledger
  reuse: `Store`, `Steering`, `inputs`), `variant.rs`
  (`--without`: three arms, labels from `stats::measured_label`, ledger reuse with model
  resolution and partial top-up, `--list-tests` plan, assertion overlap as information),
  `triggers.rs` (trigger files as a test kind, `TriggerConfig` thresholds/siblings,
  `TriggerRunner`), `changed.rs` (`--changed`: changed files → covering tests + trigger
  files; git helpers live in `lint/diff.rs`).
- **trigger/** — skill trigger rates: prompts file (`tests/{skill}/triggers.yaml`, config
  `trigger.prompts`), runs plus `trigger.confirm_runs` reruns of misses, report with
  `trigger.min_should` / `trigger.max_should_not` breaches.
- **profile/** — static view (sources, load mode, tokens) plus measured columns from session
  logs (skills listed/invoked, skill files opened); `annotate.rs` is `--annotate` (the steering diff since a ref with
  each line's dispatches and tool calls before / after, as text, md, svg or JSON); `session.rs` is the profile's view of a `Trace`; `attrib.rs`
  tallies `attribute/`'s answers into rows (hot lines, reads, residency, edges, findings, subagent dispatches); `pprof.rs` writes
  the pprof export (session groups by `attrib::Labels`, line-spread tokens, reference edges,
  hot lines/reads/residency from `attrib.rs`, `effect` from the ledger's item variants; frame
  names shielded from pprof's symbol shortening). With logs, text/JSON/pprof comment report
  the hot-line share (traced / ties / no match). `flame/` draws pprof as an SVG flame graph
  (`--flamegraph`, `aptitude flamegraph`): `decode.rs` reads any pprof file, `mod.rs` merges
  one or two profiles into a per-session tree (diff width = larger side, colour = change;
  counts stay whole totals; marker subtrees merge; diff focus on the change; captions from the
  profile's `measure:<type>=` comments; refuses `effect`), `svg.rs` lays it out with header,
  in-box values, pinned `∅` markers and a footer band. The pprof writer emits those
  `measure:` comments and a `repo` label on every sample.
- **cli/** — `lint`, `profile`, `flamegraph` (draws existing pprof files), `run.rs` (`run` and `analyze`: `RunArgs` → `RunOptions`, test/trigger
  selection, `TestReport` rendering as text or `--json`; the steering modes it calls live in `run/`), `hook.rs` (settings merge for `--install-hook`), the PostToolUse hook (`lint_hook.rs`: pre-edit baseline from
  `originalFile`, never runs script rules, exits 0 on any error).

Live Claude Code log/hook facts these rely on: `tests/fixtures/claude-2.1.332/FACTS.md`.

### Agent abstraction (`src/agents/`)

- **mod.rs** — Defines the `Agent` trait (`execute`, `parse_session`, `tool_mapping`,
  `supports_streaming`, `is_available`, `grade`), `ExecutionConfig`,
  `AgentOptions` (permission mode, allowed/disallowed tools, model, extra args),
  `RawExecutionResult`, and `ToolNameMapping` (agent-native → canonical name map).
- **harness.rs** — `AgentHarness` facade + `AgentType` enum. Registers built-in agents,
  resolves them, executes (sync or streaming), normalizes tool names to canonical form, and
  exposes grading. `ExecutionOutput` / `NormalizedResult` are the normalized results.
- **claude.rs** — `ClaudeAdapter`. Runs `claude --print` (mapping `AgentOptions` to
  `--permission-mode`, `--allowedTools`, ...), locates the resulting session log under
  `~/.claude/projects/`, decodes it (with subagents) via `trace/` (`Agent::parse_trace`;
  `AgentHarness::execute_trace` / `collect_trace` / `parse_session_trace`). Supports streaming.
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
