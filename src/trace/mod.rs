//! One agent session, decoded once: [`Trace`].
//!
//! A Claude Code session log (the main JSONL plus `<session>/subagents/agent-*.jsonl`) is
//! decoded by [`decode_claude`] (or [`read_claude`] from a path); every reader of a session
//! (assertions, run evidence, ledger facts, `--stats`, trigger rates, the profile) works on
//! the `Trace` through the derive functions in [`derive`] instead of re-scanning the JSONL.
//! Kiro, which keeps its sessions in SQLite, gets a `Trace` with no outcomes from its parsed
//! calls ([`Trace::from_calls`]).
//!
//! Facts per `tests/fixtures/claude-2.1.332/FACTS.md`; see [`decode_claude`] for what is
//! read from which line.

mod decode_claude;
pub mod derive;

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::parser::{AgentRef, ToolCall, ToolOutcome};

pub use decode_claude::{decode_claude, injected_body, read_claude, SubagentLog};

/// One decoded session.
#[derive(Debug, Clone, Default)]
pub struct Trace {
    pub meta: TraceMeta,
    /// What happened, in log order: the main log's lines, then each subagent log's.
    pub events: Vec<Event>,
    /// Steering text the session saw, by [`text_hash`]: the content of each steering load,
    /// each injected SKILL.md body, each markdown `Read` result.
    pub texts: HashMap<u64, String>,
    /// Tool results whose `tool_use` is not in the log, by tool_use id.
    pub unjoined: HashMap<String, Outcome>,
    /// Lines that could not be decoded (a final line without a newline, still being written,
    /// is not one) and subagent logs that could not be read. Readers that need every call
    /// ([`Trace::tool_calls`]) fail on them; the profile skips them.
    pub errors: Vec<String>,
    /// Every main-log text that starts with `Base directory for this skill:` (a whole
    /// string `message.content`, or one text block of it), on any line type, repeated lines
    /// included, in log order: what [`Trace::seen_context`] hashes, as ledger v1/v2 readers
    /// always have.
    pub skill_base_texts: Vec<String>,
    /// The subagent logs, in decode order (empty without a `subagents/` directory).
    pub subagents: Vec<Subagent>,
    /// Main-log `Agent`/`Task` results: subagent id (`toolUseResult.agentId`) → tool_use id.
    pub agent_results: HashMap<String, String>,
}

/// One subagent log of the session, as its `.meta.json` describes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Subagent {
    /// The subagent id (`agent-<id>.jsonl`).
    pub id: String,
    /// Its log's index ([`Call::file`], [`Api::file`]).
    pub file: usize,
    /// `spawnDepth` (1 without one).
    pub depth: u32,
    /// `toolUseId`: the call that started it, if the meta says.
    pub tool_use_id: Option<String>,
    /// `parentAgentId`: the subagent that started it (depth >= 2).
    pub parent_id: Option<String>,
    /// The meta's `model`: the requested alias, or the inherited model id.
    pub model: Option<String>,
}

/// What a main-log `Agent`/`Task` call spent: its subagent's API calls, with the subagents
/// that one started rolled in ([`Trace::dispatch_spend`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Spend {
    /// The model the subagent ran on: the first `message.model` of its own log that is not a
    /// placeholder (`<synthetic>`), else its meta's `model`.
    pub model: Option<String>,
    /// Token usage, once per message and log file; messages a log repeats from its parent's
    /// log and `<synthetic>` messages left out.
    pub usage: crate::ledger::Usage,
    /// API calls counted.
    pub api_calls: u64,
    /// Subagents rolled in: 1, plus the subagents it started.
    pub agents: u32,
}

/// About the session as a whole.
#[derive(Debug, Clone, Default)]
pub struct TraceMeta {
    /// `claude` | `kiro`.
    pub agent: &'static str,
    /// The first `version` field (Claude Code's version): main log, then subagent logs.
    pub agent_version: Option<String>,
    /// The main session's first assistant `message.model` that is not a placeholder
    /// (`<synthetic>`).
    pub model_id: Option<String>,
    /// The first `cwd` in the main log.
    pub cwd: Option<String>,
    /// The log file's stem, else the first `sessionId` field.
    pub session_id: Option<String>,
    /// The main log file, when decoded from one.
    pub path: Option<PathBuf>,
    /// The session has a `subagents/` directory (Claude Code 2.1.332+). Without one, the
    /// main log's `isSidechain` lines are the subagents' traffic (see [`Call::sidechain`]).
    pub subagents_dir: bool,
}

/// One thing that happened in the session.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A tool call (`tool_use`), with its outcome joined from its `tool_result`.
    Call(Call),
    /// A steering file entering context (main log only).
    Load(Load),
    /// A `skill_listing` attachment: the skill names listed to the agent. `file`: which log
    /// it is in (0 the main log, as [`Call::file`]).
    Listing { names: Vec<String>, file: usize },
    /// An API call: an assistant message, once per `message.id` and log file (lines
    /// without an id each count as one).
    Api(Api),
    /// A genuine user prompt, i.e. a turn start (main log only, timestamped).
    Prompt { ts: String },
    /// A compaction (main log only, timestamped): a `compact_boundary` system line, or (older
    /// logs) an `isCompactSummary` user line (`summary: true`).
    Compaction { ts: String, summary: bool },
    /// An `isMeta` user line injected for a tool call (`sourceToolUseID`): a Skill call's
    /// SKILL.md body (`Base directory for this skill: <dir>\n\n<body>`), among others.
    Injected { source: String, text: String, main: bool },
    /// A `max_turns_reached` attachment: the run stopped at `--max-turns`. `file`: which log
    /// it is in (0 the main log, as [`Call::file`]).
    MaxTurns { file: usize },
}

/// One tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// tool_use id.
    pub id: String,
    /// Timestamp of the line (ISO 8601, sortable as a string); empty when the line has none.
    pub ts: String,
    /// Tool name, canonical (see [`Trace::normalize`]).
    pub tool: String,
    /// Tool input.
    pub input: Value,
    /// The subagent that made the call; `None`: the main agent. An `isSidechain` line of the
    /// main log is `{agent_type: "unknown", id: <agentId or "">, depth: 1}`.
    pub actor: Option<AgentRef>,
    /// Which log it came from: 0 the main log, then the subagent logs in order.
    pub file: usize,
    /// An `isSidechain: true` line of the main log. Before 2.1.332 (no `subagents/`
    /// directory) these were the subagents' calls; with the directory they repeat what the
    /// subagent logs hold.
    pub sidechain: bool,
    /// The line's `uuid`, or the call's id, was seen before (a log that repeats lines).
    pub repeat: bool,
    /// How it resolved; `None` when the log has no result for it.
    pub outcome: Option<Outcome>,
    /// For a `Grep` with `output_mode: content`: the `(absolute path, 1-based line)` of each
    /// match line in the result. Paths and numbers only; the matched text is never kept.
    pub grep_hits: Vec<(String, u32)>,
    /// For a successful `Read` of a markdown file: `(first line, hash)` of the text it
    /// returned (in [`Trace::texts`]), line-number prefixes stripped.
    pub read_text: Option<(u32, u64)>,
}

impl Call {
    /// The call came from a subagent log (not the main log's sidechain lines).
    pub fn in_subagent_log(&self) -> bool {
        self.file > 0
    }
}

/// How a tool call resolved, from its `tool_result`.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub status: ToolOutcome,
    /// Who allowed or refused it (`permissionDecision` on the result line).
    pub decided_by: Option<DecidedBy>,
    /// `permissionDecision.reasonCode`, refined by [`crate::reasons::code`].
    pub reason_code: Option<String>,
    /// The result text (text blocks joined with `\n`).
    pub text: String,
}

/// One steering file entering context.
#[derive(Debug, Clone, PartialEq)]
pub struct Load {
    /// Absolute path as logged.
    pub path: String,
    /// `type` of the instructions entry (`Project`, `User`, `AutoMem`, ...), if given.
    pub mem_type: Option<String>,
    pub how: LoadHow,
    /// The loaded content.
    pub text: String,
    /// Timestamp of the attachment line.
    pub ts: String,
}

/// How a steering file entered context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoadHow {
    /// In the startup `instructions` attachment.
    Startup,
    /// In a lazy `nested_memory` attachment.
    Nested,
}

/// One API call.
#[derive(Debug, Clone, PartialEq)]
pub struct Api {
    pub msg_id: Option<String>,
    /// Timestamp of its first line.
    pub ts: String,
    /// `message.model`.
    pub model: Option<String>,
    /// `message.usage`, from the first of its lines that has one.
    pub usage: Option<TokenCounts>,
    /// Which log it is in: 0 the main log, then the subagent logs in order.
    pub file: usize,
}

/// `message.usage` as logged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    pub input: u64,
    pub cache_read: u64,
    /// `cache_creation_input_tokens`.
    pub cache_write: u64,
    /// `cache_creation.ephemeral_5m_input_tokens`.
    pub cache_write_5m: u64,
    /// `cache_creation.ephemeral_1h_input_tokens`.
    pub cache_write_1h: u64,
    pub output: u64,
}

/// Who decided that a tool call may run (or not), from the result line's
/// `permissionDecision {decision, source, grantScope}` (Claude Code 2.1.3xx).
///
/// `source`: `config` (an allow/deny rule, the permission mode, or the auto-mode
/// classifier), `hook`, `user_temporary` (`grantScope`: `once` or `session`; older logs
/// have no `grantScope`, read as once), `user_permanent` (saved as a rule),
/// `user_reject` / `user_abort`. A `user_*` approval is a permission prompt the user
/// answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecidedBy {
    /// A rule, the permission mode or the classifier, without asking.
    Config,
    /// A PreToolUse hook.
    Hook,
    /// The user approved this call once.
    UserOnce,
    /// The user approved it for the rest of the session.
    UserSession,
    /// The user approved it and saved a rule.
    UserPermanent,
    /// The user rejected it (or aborted the prompt).
    UserReject,
}

impl DecidedBy {
    /// The user approved the call at a permission prompt.
    pub fn is_user_approval(self) -> bool {
        matches!(self, DecidedBy::UserOnce | DecidedBy::UserSession | DecidedBy::UserPermanent)
    }

    /// The snake_case name (`user_once`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            DecidedBy::Config => "config",
            DecidedBy::Hook => "hook",
            DecidedBy::UserOnce => "user_once",
            DecidedBy::UserSession => "user_session",
            DecidedBy::UserPermanent => "user_permanent",
            DecidedBy::UserReject => "user_reject",
        }
    }
}

/// A stable hash of steering text, ignoring trailing whitespace and `\r`: compares a
/// session's copy of a file with the working tree's.
pub fn text_hash(text: &str) -> u64 {
    // FNV-1a, so the value does not depend on the process.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.replace("\r\n", "\n").trim_end().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl Trace {
    /// A trace of already-parsed calls (an agent with no JSONL log, such as Kiro): calls
    /// only, in order, with no outcomes beyond what `calls` carry.
    pub fn from_calls(agent: &'static str, calls: &[ToolCall]) -> Trace {
        let events = calls
            .iter()
            .map(|c| {
                Event::Call(Call {
                    id: c.id.clone().unwrap_or_default(),
                    ts: c.timestamp.clone(),
                    tool: c.name.clone(),
                    input: c.params.clone(),
                    actor: c.agent.clone(),
                    file: 0,
                    sidechain: false,
                    repeat: false,
                    outcome: c.outcome.map(|status| Outcome {
                        status,
                        decided_by: None,
                        reason_code: None,
                        text: String::new(),
                    }),
                    grep_hits: Vec::new(),
                    read_text: None,
                })
            })
            .collect();
        Trace { meta: TraceMeta { agent, subagents_dir: true, ..Default::default() }, events, ..Default::default() }
    }

    /// Map every call's tool name to its canonical name.
    pub fn normalize(&mut self, to_canonical: impl Fn(&str) -> String) {
        for e in &mut self.events {
            if let Event::Call(c) = e {
                c.tool = to_canonical(&c.tool);
            }
        }
    }

    /// Every tool call, in log order (repeats and sidechain lines included).
    pub fn calls(&self) -> impl Iterator<Item = &Call> {
        self.events.iter().filter_map(|e| match e {
            Event::Call(c) => Some(c),
            _ => None,
        })
    }

    /// The outcome of the call with tool_use id `id` (also when the call itself is not in
    /// the log).
    pub fn outcome(&self, id: &str) -> Option<&Outcome> {
        self.calls().find(|c| c.id == id).and_then(|c| c.outcome.as_ref()).or_else(|| self.unjoined.get(id))
    }

    /// The calls as [`ToolCall`]s, for assertions: the main log's calls (its sidechain lines
    /// only when there is no `subagents/` directory, tagged as subagent calls) and every
    /// subagent log's, merged by timestamp ([`crate::parser::merge_by_timestamp`]: ties keep
    /// the main log first, then the subagent logs by (depth, id)). Other agents' calls
    /// ([`Trace::from_calls`]) keep their order. Fails on an undecodable line.
    pub fn tool_calls(&self) -> anyhow::Result<Vec<ToolCall>> {
        if let Some(e) = self.errors.first() {
            anyhow::bail!("{e}");
        }
        let mut groups: Vec<Vec<ToolCall>> = Vec::new();
        for c in self.calls() {
            if c.sidechain && self.meta.subagents_dir {
                continue;
            }
            while groups.len() <= c.file {
                groups.push(Vec::new());
            }
            groups[c.file].push(ToolCall {
                name: c.tool.clone(),
                params: c.input.clone(),
                timestamp: c.ts.clone(),
                id: (!c.id.is_empty()).then(|| c.id.clone()),
                outcome: c.outcome.as_ref().map(|o| o.status),
                agent: c.actor.clone(),
            });
        }
        if self.meta.agent != "claude" {
            return Ok(groups.into_iter().flatten().collect());
        }
        if let Some((_, subs)) = groups.split_first_mut() {
            subs.sort_by_key(|g| g.first().and_then(|c| c.agent.as_ref()).map(|a| (a.depth, a.id.clone())));
        }
        Ok(crate::parser::merge_by_timestamp(groups))
    }
}

#[cfg(test)]
mod tests;
