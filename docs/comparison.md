# How aptitude compares

aptitude is narrow on purpose. It tests the steering in a repo (CLAUDE.md, rules, skills,
subagents, hooks) by running Claude Code (or Kiro) on a copy of the project and asserting on
what the agent did. Several good tools overlap with parts of that. This page says where, as
fairly as I can. Descriptions of the other tools come from their READMEs and docs as of
December 2026; check them for anything current.

| | What it checks | How you write checks | Runs a real coding agent? | Model calls? |
|---|---|---|---|---|
| **aptitude** | Your steering, through what Claude Code / Kiro did: tool calls, outcomes (ran, denied, errored), files read and changed, the reply | YAML or Rust | Yes: `claude -p` (or `kiro`) on a temp copy of a fixture | `run` yes; `lint` and `profile` no |
| [promptfoo](https://github.com/promptfoo/promptfoo) | Prompts, models, RAG, agents; red-teaming | YAML (JS/Python for custom parts) | Yes, through its Claude Agent SDK provider and other agent providers | Yes |
| [DeepEval](https://github.com/confident-ai/deepeval) | Outputs and traces of your own LLM app | Python, pytest-style | No Claude Code harness; traces your app | Yes (mostly LLM-as-judge metrics) |
| [Inspect AI](https://github.com/UKGovernmentBEIS/inspect_ai) | Model and agent capabilities | Python (`@task`, solver, scorer) | Yes, through its sandbox agent bridge and the separate inspect_swe package | Yes |
| [agnix](https://github.com/agent-sh/agnix) | Agent config files for many tools | Built-in rules | No | No (static) |

## promptfoo

promptfoo is "a CLI and library for evaluating and red-teaming LLM-based apps". Tests are
declarative YAML. It has an `anthropic:claude-agent-sdk` provider (alias
`anthropic:claude-code`) that runs Claude Code through the Agent SDK in a working directory,
with options for permission mode, allowed tools, setting sources, skills, plugins and MCP. It
has a `skill-used` assertion and exposes the raw tool calls to JavaScript assertions.

If you already use promptfoo, or you want one tool for prompts, models and agents, it can
cover much of what aptitude's `run` does. What aptitude adds:

- **The A/B against your steering** as a first-class step: `--without-context` removes or swaps
  the files under test, and `--without file:line` removes one instruction, with the same
  assertions on every arm and a label per assertion (`discriminates`, `guard`, ...).
- **Tool call outcomes from the session log**: denied vs errored vs ran, with Claude Code's
  reason, and the steering line that prescribed each denied command.
- **A run ledger** that reuses earlier runs and prints before/after tables per steering
  version.
- **`lint` and `profile`**, which need no agent runs at all.

promptfoo is much broader: many providers, model comparison, red-teaming, a web viewer.

## DeepEval

DeepEval calls itself "The LLM Evaluation Framework", "similar to Pytest but specialized for
unit testing LLM apps". You write Python test cases and score them with metrics, most of them
LLM-as-a-judge. Its agent metrics (tool correctness, task completion, plan adherence) apply to
traces of your own application, through framework integrations.

It answers a different question: is my LLM app good? aptitude answers: does the steering I
gave a coding agent change what the agent does? If you build an LLM app, DeepEval fits;
if you maintain CLAUDE.md files and skills, aptitude fits. aptitude's only judge is the
optional `stdout: review:` assertion; everything else is deterministic matching on the log.

## Inspect AI

Inspect is "a framework for large language model evaluations created by the UK AI Security
Institute". Evals are Python tasks (dataset, solver, scorer), with sandboxes (Docker,
Kubernetes and others), a log viewer and a large set of pre-built evaluations. Its agent
bridge can run external agents such as Claude Code and Codex CLI inside a sandbox.

Inspect is built for evaluating models and agents at scale, with real sandboxing. aptitude is
built for one repo's steering: tests live next to the skills they test, and the output is
about lines in your CLAUDE.md, not model capability. aptitude runs the agent on a temp copy of
a fixture on your machine; it is not a security sandbox.

## agnix

agnix is a Rust linter and language server for agent configs: "Validate CLAUDE.md, AGENTS.md,
SKILL.md, hooks, MCP." Its README lists hundreds of rules across Claude Code, Codex CLI,
Cursor, Copilot, Kiro and others, with auto-fix, editor extensions, a GitHub Action and
pre-commit hooks. It makes no model calls.

This overlaps with `aptitude lint` only. The two are built differently:

- agnix has many rules across many tools and checks config files against their specs.
- `aptitude lint` has 12 built-in rules, all facts or thresholds (a broken reference, an
  orphan file, a command Claude Code will always stop to ask about), and leaves opinions to
  rules you write yourself ([rules](reference/rules.md)). With `--base` it reports only what
  a change introduced.

If you want broad, multi-tool config validation, use agnix; nothing stops you running both.
`lint` is one third of aptitude; `run` and `profile` have no counterpart in agnix.

## When aptitude is the wrong tool

- You want to compare models or prompts for an app you are building: promptfoo, DeepEval or
  Inspect.
- You need a real sandbox for untrusted agent actions: Inspect.
- Your agent is not Claude Code or Kiro: aptitude does not support it.
- You want a hosted dashboard: aptitude prints to the terminal and writes JSON and pprof files.
