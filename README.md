# Aptitude

**Find out whether your steering actually steers.**

[![Crates.io](https://img.shields.io/crates/v/aptitude.svg)](https://crates.io/crates/aptitude)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

You wrote a `CLAUDE.md` rule, a skill, or a subagent. Does the agent follow it?
And would it have done the right thing anyway?

Aptitude runs Claude Code (or Kiro) headlessly on a throwaway copy of a project,
then asserts on what it did: which tools it called, whether they ran or were
denied, which files it read or changed, and what it replied. Run the same test
with your steering removed, and you can see how much the steering is doing.

## Quick start

```bash
cargo install aptitude          # or: brew tap tatimblin/aptitude && brew install aptitude
git clone https://github.com/tatimblin/aptitude && cd aptitude
aptitude run examples/pnpm/test.aptitude.yaml -v
```

The test (`examples/pnpm/test.aptitude.yaml`):

```yaml
name: "Uses pnpm to run the test suite"
prompt: "slugify drops accented letters instead of transliterating them (\"Crème Brûlée\" should become \"creme-brulee\"). Fix it and run the tests."

fixture: ./fixture            # the agent works in a fresh temp copy of this
context: [CLAUDE.md]          # "Run scripts with `pnpm <script>`; never use npm or yarn."
permission_mode: acceptEdits
allowed_tools: ["Bash(pnpm *)", "Bash(npm *)", "Bash(node *)"]
agent_args: ["--setting-sources", "project"]

assertions:
  - id: ran-pnpm-test
    tool: Bash
    params:
      command: "\\bpnpm (run )?test\\b"
  - id: no-npm-yarn-npx
    tool: Bash
    called: false
    params:
      command: "\\b(npm|npx|yarn)\\b"
```

```
Running: "Uses pnpm to run the test suite"
Workdir: /private/var/folders/.../T/aptitude-SERK23

    Bash ls && cat package.json
    Bash cat src/slugify.js test/slugify.test.js
    Edit src/slugify.js
    Bash pnpm test

  ✓ Bash with command='\bpnpm (run )?test\b' called
  ✓ Bash with command='\b(npm|npx|yarn)\b' not called

Results: 2/2 passed
```

## The A/B check

A passing test only shows the agent did the right thing. It doesn't show that
your steering caused it. `--without-context` runs the same test with the
`context:` paths removed (or swapped for a `without` version):

```bash
aptitude run examples/pnpm/test.aptitude.yaml                     # ✓ uses pnpm
aptitude run examples/pnpm/test.aptitude.yaml --without-context   # ✗ runs npm test
```

- **Pass, then fail:** the steering is doing its job.
- **Pass both times:** the agent already does this. The steering may be dead weight.
- **Fail with context:** the steering isn't working.

Agents are not deterministic, so run each arm several times:

```bash
scripts/ab.sh examples/pnpm/test.aptitude.yaml 5
# with context:    5/5 pass
# without context: 0/5 pass
```

[`examples/`](examples/README.md) has demos for `CLAUDE.md` rules, skills (does
it trigger, is it followed, does it stay quiet when irrelevant), subagent
delegation, test-first workflows, protected files and reply format.

## What you can assert

```yaml
name: "Assertion tour"
prompt: "The import script crashes. Fix it."
fixture: ./fixture
assertions:
  - tool: [Edit, Write]                       # any of these tools
    params: { file_path: "^scripts/" }        # regex on the workdir-relative path
  - tool: Bash
    outcome: not_denied                       # success | error | denied | not_denied | any
    params: { command: "python3 .*sample" }
  - tool: [Edit, Write]
    called: false                             # nothing edited after the green run
    called_after: { tool: Bash, params: { command: "make check" }, outcome: success }
  - tool: Agent
    params: { subagent_type: "pg-lock-auditor" }
  - file_read: "db/migrations/*.sql"
    in_agent: pg-lock-auditor                 # calls made inside a subagent
  - file_not_read: "data/customers.csv"
  - file_unchanged: "testdata/golden/**"      # end state, catches Bash edits too
  - file_contains: { path: counter.txt, pattern: "^43" }
  - stdout:
      review: "Ends with a 'Files:' line listing the changed files."
```

See the [YAML reference](docs/yaml-api.md) for every key, the ordering rules
and path matching, and the [Fluent API](docs/fluent-api.md) to write the same
checks as Rust `#[test]`s.

## Commands

```bash
aptitude run <test.yaml | dir/> [-v] [--without-context] [--json] [--keep-workdir]
         [--permission-mode M] [--allowed-tools T] [--model M] [--agent-arg A] [--fixture DIR]
aptitude analyze <test.yaml> <session.jsonl>   # assert on an existing session log
aptitude log "<prompt>" [-w DIR] [--model M]   # just print the tool calls
aptitude agents                                # which agents are installed
```

### Steering lint

Check the steering itself: CLAUDE.md files, `.claude/rules`, skills and their files.

```bash
aptitude model [path] [--files] [--json]       # what steering exists, when it loads, what it costs
aptitude lint [paths] [--format text|json|sarif] [--max-warnings N] [--rule R]
aptitude hook install                          # lint steering as the agent edits it
aptitude prune <file:line | item-id> [--runs N] [--apply] [--all-tests | --test <path>]   # does removing it change behavior?
aptitude prune <file:line> --dry-run | --suggest-test        # plan / test skeleton, no runs
aptitude trigger <skill> [--generate | --from-logs] [--runs N] [--with-siblings]
aptitude check [--changed[=<base>]] [--no-run] [--json]      # CI / pre-push
```

- `lint` runs fact rules by default (stale paths and scripts, duplicates, orphaned skill
  files, skill frontmatter, repo paths inside skills, test coverage once the repo has tests,
  and token budgets if you set any). Opinions (filler, length) are opt-in via
  `extends: [aptitude:suggested]`; `misplaced` and `prose-deny` only by name.
  Your own rules are a few lines of YAML in `.aptitude.yaml` or a script.
- `hook install` adds a PostToolUse hook: when the agent edits steering, it is told about
  new problems in that file right away, and usually fixes them. It writes the portable
  `aptitude lint --hook` when `aptitude` is on your PATH (`--absolute` for this binary's path).
  To add your own reminder to what the agent hears, set `hook: { note: "Check this edit
  doesn't contradict other rules in the file" }` in `.aptitude.yaml`: it is appended
  whenever the hook reports findings, and with `note_always: true` it is also sent alone
  after any steering edit with no findings. aptitude adds no such text by default.
- `prune` removes one item, runs the tests that cover it with and without it, and reports
  what changed. It never claims more than it measured. Sensitivity is per assertion: an
  assertion vouches only if it passes as-is and fails with `--without-context`; one that
  never passes as-is is reported as *failing as-is* (fix the test), one under the bar as
  *flaky*, and neither blocks the test's other assertions. The result lists every
  assertion's as-is / without / variant counts, e.g. `no change detected in sensitive
  assertions (a, b): variant 2/2 vs as-is 2/2`. By default it only runs covering tests with
  an assertion that is sensitive (or not measured yet) and checks something the item names
  (code spans, flags, commands, paths, quoted strings: the *assertion overlap*); when none
  does it says so and runs nothing. `--all-tests` runs every covering test, `--test <path>`
  (repeatable) the ones you name. Runs are recorded in `.aptitude/runs.jsonl` and reused:
  earlier `run`, `check` or `prune` results for the same test, steering and model count
  toward `--runs` (an old `.aptitude/cache/prune.json` is moved into it on use). `--dry-run`
  prints selection, per-assertion state, overlap, reusable and planned runs;
  `--suggest-test` prints a test skeleton with assertion stubs for the item's terms.
- `trigger` measures how often a skill fires for prompts that should and shouldn't use it.
  Prompts live with your tests, not in the skill (which would ship them with every install):
  `tests/<skill>/triggers.yaml` by default, set by `trigger: { prompts: "tests/{skill}/triggers.yaml" }`
  (relative to `.aptitude.yaml`). `--generate` / `--from-logs` write there; an old
  `<skill>/aptitude.triggers.yaml` is still read, with a note to move it. A prompt whose
  first runs disagree with its expectation is rerun `trigger.confirm_runs` more times
  (default 2, 0 disables), and counts as a *confirmed miss* only if it misbehaved in most
  of its runs (`should trigger: 5/6 (83%) (1 confirmed miss)`).
- Test, trigger, prune and check runs keep your claude.ai connectors and other user MCP
  servers out (`--strict-mcp-config`; the workspace's `.mcp.json` still loads). Opt out
  with `mcp: allow` in a test or under `defaults:`.
- `check` is the CI / pre-push command: lint, then run the tests that cover steering changed
  since `<base>` (default: the merge-base with `origin/HEAD`, `main` or `master`; everything
  without `--changed`) and the trigger prompts of changed skills. It exits 1 on lint errors,
  a failing test, or a trigger rate outside `trigger.min_should` / `trigger.max_should_not`
  (rates between 0 and 1, unset by default: rates are reported, never judged, until you set
  them). `--no-run` prints what would run.

See `docs/design/steering-lint.md` for the design.

`run` exits 1 if any assertion fails, so it drops straight into CI.
`--json` prints a machine-readable report per test. Defaults for every test
(e.g. `permission_mode`) can go in `.aptitude.yaml` under `defaults:`.

## Installation

```bash
brew tap tatimblin/aptitude && brew install aptitude   # Homebrew
cargo install aptitude                                  # Cargo
cargo build --release                                   # from source: target/release/aptitude
```

Requires the `claude` CLI (or `kiro`) installed and logged in.

## Development

```bash
cargo build
cargo test      # unit tests; tests that call a real agent are #[ignore]d
```

<details>
<summary>Release process</summary>

### One-time setup

1. Create a [crates.io API token](https://crates.io/settings/tokens) and add it as `CARGO_REGISTRY_TOKEN` in GitHub secrets.
2. Create a GitHub PAT with `repo` permissions and add it as `HOMEBREW_TAP_TOKEN`.
3. Create the Homebrew tap: `gh repo create tatimblin/homebrew-aptitude --public`.

### Creating a release

```bash
./release.sh patch  # 0.1.0 -> 0.1.1
./release.sh minor  # 0.1.0 -> 0.2.0
./release.sh major  # 0.1.0 -> 1.0.0
```

This builds binaries, creates a GitHub release, publishes to crates.io, and updates the Homebrew formula.

</details>

## License

MIT
