# Claude Code 2.1.332: verified behaviors (live, 2026-11-30)

All facts below come from real `claude -p` runs (`claude --version` = `2.1.332 (Claude Code)`,
`--model haiku`), 11 invocations in total. The fixture lines are real log lines, trimmed:
strings over 400 chars are truncated, thinking signatures and account ids are redacted, the
original scratch directory is rewritten to `/private/tmp/aptv0/`, and `$HOME` is rewritten to `/Users/USER`.

General log facts:
- The session dir is `~/.claude/projects/<realpath(cwd) with every non-alphanumeric char -> '-'>/`.
  The cwd is **canonicalized** first: a run started from `/tmp/x` logs to `-private-tmp-x`, and
  `$TMPDIR` (`/var/folders/...`) logs to `-private-var-folders-...`. The `cwd` field and all absolute paths use the canonical `/private/...` form.
- Many line types besides `user`/`assistant`/`attachment` appear (`api-request*`, `cost-state`,
  `tools-used`, `session-owner`, ...). A parser must skip unknown `type`s.

## 1. Skills (`skills/`)

`claude -p "Give me a formal greeting for Ada" --setting-sources project --max-turns 3 --disallowedTools Bash Edit Write --model haiku`
- The project skill is discovered and invoked in `--print` mode. The assistant `tool_use` is
  `{"name":"Skill","input":{"skill":"demo-greeter","args":"Ada"}}`. The skill name is bare
  for project and user skills, and `plugin:skill` for plugin skills.
- tool_result: `"content":"Launching skill: demo-greeter"`, `toolUseResult:{"success":true,"commandName":"demo-greeter"}`.
- The SKILL.md body is then injected as a `type:"user"` line with `isMeta:true` and `sourceToolUseID:<tool_use id>`.
  Its text is `"Base directory for this skill: <abs dir>\n\n<body without frontmatter>\n\nARGUMENTS: Ada"`.
  **There is no Read of SKILL.md.** The Skill tool loads it.
- Later assistant lines carry `"attributionSkill":"demo-greeter"`.
- Listing: a `type:"attachment"` line with `attachment.type:"skill_listing"`, `names[]`, `skillCount`, `isInitial`, `digests[]`, `content`.
  - With `--setting-sources project`, 16 skills are listed: `demo-greeter` plus 15 bundled built-ins
    (`dataviz update-config keybindings-help code-review simplify fewer-permission-prompts claude-approvals loop schedule claude-api workflow-authoring run plugin-authoring init security-review`).
    **No `~/.claude/skills` user skills and no plugin skills are listed.**
  - With the default sources, 101 skills are listed: the user skills (bare names), then the project skill, then plugin skills (`plugin:name`), then built-ins.
- `--max-turns 3`: the run stops normally (`end_turn`, exit 0) after 2 turns.
  `--max-turns 1` gives exit **1**, stderr `Error: Reached max turns (1)`, and the log
  attachment `{"type":"max_turns_reached","maxTurns":1,"turnCount":2}` (`invoke-max-turns.jsonl`).

## 2. Instructions (`load/`)

**Caveat:** with cwd under Claude's own temp dir (`/private/tmp/claude-501/...`), CLAUDE.md and
rules were **not loaded at all**, with or without `--setting-sources` and with the parent's
`CLAUDE*` env vars unset. Skills and hooks still loaded there. In `/private/tmp/aptv0-*` and
under `$TMPDIR` the files load normally. I did not determine the cause.

- At startup there is one attachment `{"type":"instructions","files":[{"path":<abs>,"type":"Project","content":<text>}]}`
  holding the root `CLAUDE.md` and **unscoped** `.claude/rules/always.md` (`instructions-root.jsonl`).
- Nested `sub/CLAUDE.md` and the `paths:`-scoped rule do **not** load at startup. After a
  `Read` of `sub/x.txt`, each arrives as its own attachment, placed after the tool_result:
  `{"type":"nested_memory","path":<abs>,"displayPath":"sub/CLAUDE.md","content":{"path","type":"Project","content","contentDiffersFromDisk"}}`.
  The scoped rule additionally has `"isRule":true,"globs":["sub"]` (normalized from `sub/**`) and
  `rawContent`. Its `content` has the frontmatter stripped (`nested-on-read.jsonl`).
- I did not test a prompt that never touches `sub/` against the nested files, because the
  root-only run never loaded them.

## 3. PostToolUse hook (`hooks/`)

Project `.claude/settings.json` with matcher `Edit|Write` and a command that saves stdin, prints to stderr, and exits 2.
`claude -p "Create notes.md containing hello" --permission-mode acceptEdits --setting-sources project`
- **Honored** in `-p` mode in an untrusted, non-git temp dir: yes.
- stdin keys: `session_id, transcript_path, cwd, prompt_id, permission_mode, effort, hook_event_name:"PostToolUse", tool_name, tool_input, tool_response, tool_use_id, duration_ms`.
  `tool_input.file_path` is **absolute**. For Edit, `tool_input` is `{file_path, old_string, new_string, replace_all}` and `tool_response` contains `originalFile` and `structuredPatch`.
- Exit 2 **does not block or undo**: the file is written, and the tool_result stays a normal
  success. The stderr is fed back as a separate `attachment` line:
  `{"type":"hook_blocking_error","hookName":"PostToolUse:Write","toolUseID":<id>,"hookEvent":"PostToolUse","blockingError":{"blockingError":"[<command>]: LINT: test finding\n","command":<cmd>}}`.
  The model sees it as a system-reminder `PostToolUse:Write hook blocking error from command: "<cmd>": [<cmd>]: <stderr>`.
- The model reacts. For a meaningless message, it mentions the message only. For an
  actionable message on an Edit (`hook2.sh`: "must end with END"), it ran a second Edit to fix
  it, and on that exit 0 the hook adds no attachment (`exit2-edit-reaction.jsonl`).

## 4. Usage (`load/usage.jsonl`)

`message.usage` = `{input_tokens, cache_creation_input_tokens, cache_read_input_tokens, output_tokens, output_tokens_details{thinking_tokens}, cache_creation{ephemeral_1h_input_tokens, ephemeral_5m_input_tokens}, iterations[], service_tier, ...}`.
One API response is split into several `assistant` lines (thinking, then tool_use), and each line **repeats the same `message.id` and usage**.

## 5. MCP isolation (2.1.333, live, 2026-11-30)

6 `claude -p ... --setting-sources project --model haiku --max-turns 4` runs in fresh
`$TMPDIR/aptmcp-*` dirs, asking the model to ToolSearch "gmail calendar" and list `mcp__*` tools.
Scanned each log for `mcp__` names and `deferred_tools_delta` / `mcp_instructions_delta` attachments.

| Flags | `.mcp.json` in cwd | claude.ai connectors | project server |
|---|---|---|---|
| (none) | no | **loaded**: 65 `mcp__claude_ai_{Gmail,Google_Calendar,Google_Drive,Google_Docs,Claude_Docs}__*` | n/a |
| `--strict-mcp-config` | no | none | n/a |
| (none) | yes (bogus `projfake`) | loaded | loaded (in `failedMcpServers`, ENOENT) |
| `--strict-mcp-config` | yes | none | **dropped** (never mentioned in the log) |
| `--strict-mcp-config --mcp-config .mcp.json` | yes | none | loaded (in `failedMcpServers`) |

- `--setting-sources project` does **not** keep the account's claude.ai connectors (or user
  MCP servers) out. They arrive lazily: a second `deferred_tools_delta` attachment lists the
  `mcp__claude_ai_*` names, and an `mcp_instructions_delta` carries their server instructions.
  The first `deferred_tools_delta` (built-ins only) has `pendingMcpServers`/`failedMcpServers` empty.
- `--strict-mcp-config` alone removes them, and also the project `.mcp.json`;
  `--mcp-config <path to .mcp.json>` restores the project servers. `{"mcpServers":{}}` is not
  needed. aptitude passes `--strict-mcp-config` (+ `--mcp-config <ws>/.mcp.json` if present)
  by default for run/prune/trigger/check; `mcp: allow` opts out.
- Quirk: via `--mcp-config` the bogus server's spawn error read `posix_spawn 'stdio'` instead
  of the command path (it still attempted the server).

## 6. AGENTS.md (from the user's logs, 2026-11-30)

No live runs: scanned every `~/.claude/projects/**/*.jsonl` with an `instructions` attachment
(718 logs) for `AGENTS.md`.
- **Root `AGENTS.md`, no root `CLAUDE.md`:** attached in the startup `instructions` as
  `{"path":"<repo>/AGENTS.md","type":"Project"}` in every session seen: 75 attachments
  across 2.1.296, 2.1.331, 2.1.332 and 2.1.333 (`whois.timblin.io`, `vllm`, an aptitude
  `$TMPDIR` workspace). Same shape as a root `CLAUDE.md` (section 2).
- **Root `AGENTS.md` and root `CLAUDE.md`:** only `CLAUDE.md` is attached; `AGENTS.md` is not
  (19 attachments, 2.1.296 and 2.1.332, `sonos-sdk` and `sonos-cli`; both files predate the
  sessions). The agent sees it only if it reads it (`sonos-sdk`'s CLAUDE.md tells it to).
- **Only `.claude/CLAUDE.md`:** no log covers it; unknown.
- **Nested `AGENTS.md`:** never seen as `nested_memory` in any log. `vllm` has
  `rust/AGENTS.md` and a 2.1.332 session edited 9 files under `rust/` with no attachment for it,
  but those were Edits (section 2 saw nested loads after a Read), so this is not conclusive.
- The steering model follows this: root `AGENTS.md` is `always` without a root `CLAUDE.md`,
  `on_demand` with one, `unknown` otherwise (including every nested `AGENTS.md`).

## 7. Cost of trigger runs (2.1.333, live, 2026-11-30 and 2026-12-01)

Token research (`claude -p ... --setting-sources project --strict-mcp-config --model sonnet
--disallowedTools Bash Edit Write NotebookEdit`), then 12 aptitude runs of
`tests/fixtures/trigger/repo` (2 should + 1 should-not prompt), weighted in Sonnet input
equivalents (input 1, cache read 0.1, 5m cache write 1.25, 1h cache write 2, output 5).
- **The skill fires on the first API call.** In 14/14 runs of should-trigger prompts the
  first assistant message was the `Skill` tool_use. A second turn only does the skill's work,
  so `--max-turns 1` loses no trigger evidence (exit 1 + `max_turns_reached`, section 1).
- **Claude Code writes its prompt cache with the 1-hour TTL by default**:
  `usage.cache_creation.ephemeral_1h_input_tokens` carries every write. The binary reads
  `CLAUDE_CODE_PROMPT_CACHE_TTL` and `CLAUDE_CODE_MESSAGES_PROMPT_CACHE_TTL` (also
  `CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL`; names from `strings $(which claude)`). With both set
  to `5m`, writes move to `ephemeral_5m_input_tokens` (seen in all 9 runs below).
- **The prompt cache is per cwd.** A first run in a fresh random dir writes ~6.8k tokens; a
  repeat in the same dir reads ~18.3k and writes 0.
- Measured, mean weighted tokens per run:
  - aptitude 419824c (`--max-turns 3`, random workspace per run, 1h TTL), 3 runs: **16,714**
    (should runs took 2 API calls).
  - This change (`--max-turns 1`, slot workspaces, 5m TTL), 6 runs (`--runs 2`): **7,846**.
  - Same, `--runs 3` right after (6 runs reused from the ledger, 3 new in the warm slots):
    **3,953**; a should run in a warm slot costs ~2,100.

## Implications for implementers

- The skill trigger detector should match a `tool_use` with `name=="Skill"` on `input.skill`
  (bare or `plugin:name`), not a Read of SKILL.md. As secondary evidence, use an `isMeta` user line whose `sourceToolUseID` points at it, or `attributionSkill`.
- Load-time steering inventory comes from `attachment.type=="instructions"` (startup) and `"nested_memory"` (lazy, triggered by a file access). `skill_listing.names` gives the listed skills.
- `--setting-sources project` hides user and plugin skills but keeps built-ins. A detector that flags "unexpected skills" must allowlist the built-ins.
- Never place workspaces under Claude's temp dir, or CLAUDE.md will silently not load. Use `$TMPDIR`.
- A lint hook must exit 2 with its findings on stderr to reach the model, and must read `tool_input.file_path` as absolute. Expect no blocking.
- Detect hook feedback through an `attachment.type=="hook_blocking_error"` line keyed by `toolUseID`. ToolOutcome stays `Success`.
- Deduplicate usage by `message.id` before summing tokens. Split cache writes by
  `cache_creation.ephemeral_{5m,1h}_input_tokens`: they cost 1.25× and 2× input.
- Reuse a workspace path across repeat runs and set a 5m cache TTL (section 7).
- A max-turns hit means exit code 1 plus a `max_turns_reached` attachment. That is not an agent crash.
- Isolate test runs from the user's accounts with `--strict-mcp-config` (section 5); `--setting-sources project` is not enough.
