//! The Claude Code session-log decoder: JSONL text → [`Trace`].
//!
//! What is read from which line (`tests/fixtures/claude-2.1.332/FACTS.md`):
//! - a tool call: a `tool_use` block of an `assistant` line (other line types that echo
//!   messages, such as `api-request-blob`, are not calls);
//! - its outcome: the `tool_result` with its id on a `user` line: `is_error`, or a denial,
//!   marked on the line itself by `permissionDecision.decision == "reject"` or
//!   `toolDenialKind`; who decided it, from the line's `permissionDecision.source` /
//!   `grantScope` ([`DecidedBy`]); the reason code, `permissionDecision.reasonCode`
//!   ([`crate::reasons::code`]). The first result for an id wins (who decided: the first
//!   that says);
//! - API calls: `assistant` lines, one per `message.id` and log file (one response spans
//!   several lines; a subagent log can repeat messages of its parent's), with
//!   `message.usage` (from the first line that has one) and `message.model`;
//! - steering loads (main log): `attachment.type == "instructions"` (startup, `files[]`) and
//!   `"nested_memory"` (lazy, after a file access);
//! - the skill listing: `attachment.type == "skill_listing"` (`names[]`); a max-turns stop:
//!   `attachment.type == "max_turns_reached"`;
//! - an injected skill body: the `isMeta` user line whose `sourceToolUseID` is the Skill
//!   tool_use id (`"Base directory for this skill: <dir>\n\n<body>"`);
//! - a slash-command skill (`/name`, `/plugin:name`): no tool_use. A prompt line with
//!   `<command-name>`, then its child `isMeta` line with the body. Read as a `Skill` call
//!   `slash:<meta uuid>` (input `{skill, args}`, outcome success) plus its injected body;
//! - prompts (main log): user lines that are neither tool results nor meta;
//! - compaction (main log): a `system` line with `subtype == "compact_boundary"`, or (older
//!   logs) an `isCompactSummary` user line;
//! - which call started a subagent: `toolUseId` of its `.meta.json`, else the main log's
//!   result line of an `Agent`/`Task` call whose `toolUseResult.agentId` names it; its
//!   parent subagent: `parentAgentId` ([`Trace::dispatch_spend`]).
//!
//! A line repeated with the same `uuid` is read once, except that its tool calls are kept,
//! marked [`Call::repeat`] (as is a tool_use repeated with the same id), and its message
//! counts as an API call of its log file. Subagent logs add
//! tool calls, API calls, listings and injected skill bodies, never turn boundaries or
//! steering loads.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{text_hash, Api, Call, DecidedBy, Event, Load, LoadHow, Outcome, Subagent, TokenCounts, Trace, TraceMeta};
use crate::parser::{AgentRef, ToolOutcome};

/// One subagent log of a session (`<session>/subagents/agent-<id>.jsonl`).
#[derive(Debug, Clone, Default)]
pub struct SubagentLog {
    /// The subagent id (`agent-<id>.jsonl`).
    pub id: String,
    /// `agentType` from its `.meta.json` (`"unknown"` without one).
    pub agent_type: Option<String>,
    /// `spawnDepth` from its `.meta.json` (1 without one).
    pub depth: Option<u32>,
    /// `toolUseId` from its `.meta.json`: the `Agent`/`Task` call that started it (in its
    /// parent's log). Missing for some.
    pub tool_use_id: Option<String>,
    /// `parentAgentId` from its `.meta.json`: the subagent that started it (depth >= 2).
    pub parent_id: Option<String>,
    /// `model` from its `.meta.json`: the requested alias (`sonnet`), or the inherited model
    /// id when the call set none.
    pub model: Option<String>,
    /// The JSONL text.
    pub text: String,
}

/// Decode a main session log and its subagent logs (in the order given; [`read_claude`]
/// gives them in file-name order). `subagents` is `None` when the session has no `subagents/` directory
/// (logs written before Claude Code 2.1.332).
pub fn decode_claude(main: &str, subagents: Option<&[SubagentLog]>) -> Trace {
    let mut d = Decoder::default();
    d.trace.meta = TraceMeta { agent: "claude", subagents_dir: subagents.is_some(), ..Default::default() };
    d.file(main, 0, None, "");
    for (i, sub) in subagents.unwrap_or_default().iter().enumerate() {
        d.trace.subagents.push(Subagent {
            id: sub.id.clone(),
            file: i + 1,
            depth: sub.depth.unwrap_or(1),
            tool_use_id: sub.tool_use_id.clone(),
            parent_id: sub.parent_id.clone(),
            model: sub.model.clone(),
        });
        let agent = AgentRef {
            agent_type: sub.agent_type.clone().unwrap_or_else(|| "unknown".to_string()),
            id: sub.id.clone(),
            depth: sub.depth.unwrap_or(1),
        };
        d.file(&sub.text, i + 1, Some(agent), &format!("subagent log agent-{}.jsonl: ", sub.id));
    }
    d.finish()
}

/// Read and decode a session log and its subagent logs. Waits at most `settle` for
/// background subagent logs to stop growing (they can keep writing after `claude` exits;
/// pass [`Duration::ZERO`] for a finished session). Fails only when the main log cannot be
/// read; an unreadable subagent log is a [`Trace::errors`] entry.
pub fn read_claude(path: &Path, settle: Duration) -> anyhow::Result<Trace> {
    use anyhow::Context;
    let main = std::fs::read_to_string(path).with_context(|| format!("Failed to open JSONL file {}", path.display()))?;
    let dir = subagents_dir(path);
    let has_dir = dir.is_dir();
    let mut files = wait_for_subagents(&dir, settle);
    // File-name order, as every reader before the Trace listed them (`agent-a-x.jsonl` sorts
    // before `agent-a.jsonl`); the assertions' view orders them by (depth, id) itself.
    files.sort_by(|a, b| a.jsonl.cmp(&b.jsonl));
    let mut logs = Vec::new();
    let mut unreadable = Vec::new();
    for f in files {
        match std::fs::read_to_string(&f.jsonl) {
            Ok(text) => {
                let meta = f.meta.unwrap_or_default();
                logs.push(SubagentLog {
                    id: f.id,
                    agent_type: meta.agent_type,
                    depth: meta.spawn_depth,
                    tool_use_id: meta.tool_use_id,
                    parent_id: meta.parent_agent_id,
                    model: meta.model,
                    text,
                });
            }
            Err(e) => unreadable.push(format!("Failed to parse subagent log {}: {e}", f.jsonl.display())),
        }
    }
    let mut trace = decode_claude(&main, has_dir.then_some(&logs[..]));
    trace.errors.extend(unreadable);
    trace.meta.session_id = path.file_stem().map(|s| s.to_string_lossy().into_owned()).or(trace.meta.session_id);
    trace.meta.path = Some(path.to_path_buf());
    Ok(trace)
}

// ---------------------------------------------------------------------------------------
// Subagent files
// ---------------------------------------------------------------------------------------

/// Interval between subagent-file size checks.
pub(super) const SUBAGENT_POLL: Duration = Duration::from_millis(250);

/// Fields read from a subagent's `agent-<id>.meta.json`.
///
/// Real 2.1.332 meta files always carry `agentType` and (almost always)
/// `spawnDepth`; `toolUseId` is missing for some, `parentAgentId` is present
/// for depth >= 2, and `finished: true` appears only on some runs.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubagentMeta {
    agent_type: Option<String>,
    spawn_depth: Option<u32>,
    request_shape: Option<String>,
    finished: Option<bool>,
    tool_use_id: Option<String>,
    parent_agent_id: Option<String>,
    model: Option<String>,
}

impl SubagentMeta {
    /// Whether the transcript is known to be complete once Claude has exited:
    /// it says `finished: true`, or it ran in the foreground (the parent waited
    /// for it before exiting).
    fn is_settled(&self) -> bool {
        self.finished == Some(true) || self.request_shape.as_deref() == Some("foreground")
    }
}

/// One subagent transcript next to a session log.
#[derive(Debug)]
pub(super) struct SubagentFile {
    id: String,
    jsonl: PathBuf,
    meta: Option<SubagentMeta>,
}

/// `<dir>/<sessionId>.jsonl` -> `<dir>/<sessionId>/subagents`.
pub(super) fn subagents_dir(session_log: &Path) -> PathBuf {
    session_log.with_extension("").join("subagents")
}

/// List `agent-<id>.jsonl` files (with their meta, if readable), sorted by id.
fn list_subagents(dir: &Path) -> Vec<SubagentFile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<SubagentFile> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_prefix("agent-")?.strip_suffix(".jsonl")?.to_string();
            let meta = std::fs::read_to_string(dir.join(format!("agent-{}.meta.json", id)))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok());
            Some(SubagentFile { id, jsonl: e.path(), meta })
        })
        .collect();
    files.sort_by(|a, b| a.id.cmp(&b.id));
    files
}

/// Wait (at most `max`) until every subagent transcript is settled or has
/// stopped growing between two polls, then return the transcripts.
pub(super) fn wait_for_subagents(dir: &Path, max: Duration) -> Vec<SubagentFile> {
    let deadline = Instant::now() + max;
    let mut last_sizes: Option<Vec<(String, u64)>> = None;
    loop {
        let files = list_subagents(dir);
        if files.iter().all(|f| f.meta.as_ref().is_some_and(SubagentMeta::is_settled)) {
            return files;
        }
        let sizes: Vec<(String, u64)> = files
            .iter()
            .map(|f| {
                let len = std::fs::metadata(&f.jsonl).map(|m| m.len()).unwrap_or(0);
                (f.id.clone(), len)
            })
            .collect();
        if last_sizes.as_ref() == Some(&sizes) || Instant::now() >= deadline {
            return files;
        }
        last_sizes = Some(sizes);
        std::thread::sleep(SUBAGENT_POLL);
    }
}

// ---------------------------------------------------------------------------------------
// Lines
// ---------------------------------------------------------------------------------------

/// Largest Read result kept as text.
const MAX_READ_TEXT: usize = 256 * 1024;

#[derive(Default)]
struct Decoder {
    trace: Trace,
    seen_uuid: HashSet<String>,
    seen_call: HashSet<String>,
    /// (log file, message id) → index of its [`Event::Api`].
    seen_msg: HashMap<(usize, String), usize>,
    outcomes: HashMap<String, Outcome>,
    /// Grep calls in content mode: id → (search path, cwd of the line).
    grep: HashMap<String, (Option<String>, Option<String>)>,
    hits: HashMap<String, Vec<(String, u32)>>,
    /// Read calls of markdown files: id → absolute file_path.
    reads: HashMap<String, String>,
    read_texts: HashMap<String, (u32, u64)>,
    /// The last slash-command prompt line: (uuid, command name without `/`, args).
    slash: Option<(String, String, String)>,
}

impl Decoder {
    fn file(&mut self, text: &str, file: usize, agent: Option<AgentRef>, label: &str) {
        let complete = text.ends_with('\n');
        let lines: Vec<&str> = text.lines().collect();
        let last = lines.len().saturating_sub(1);
        for (i, line) in lines.iter().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let o = match serde_json::from_str::<Value>(line) {
                Ok(o) => o,
                Err(_) if i == last && !complete => break,
                Err(e) => {
                    self.trace.errors.push(format!("{label}line {}: Failed to parse JSON line: {e}", i + 1));
                    continue;
                }
            };
            self.line(&o, file, agent.as_ref(), &format!("{label}line {}", i + 1));
        }
    }

    fn line(&mut self, o: &Value, file: usize, agent: Option<&AgentRef>, at: &str) {
        let main = file == 0;
        let str_of = |k: &str| o.get(k).and_then(Value::as_str).map(String::from);
        let dup = o.get("uuid").and_then(Value::as_str).is_some_and(|u| !self.seen_uuid.insert(u.to_string()));
        let meta = &mut self.trace.meta;
        if main && meta.cwd.is_none() {
            meta.cwd = str_of("cwd");
        }
        if meta.agent_version.is_none() {
            meta.agent_version = str_of("version");
        }
        if meta.session_id.is_none() {
            meta.session_id = str_of("sessionId");
        }
        let ts = str_of("timestamp").unwrap_or_default();
        let sidechain = main && o.get("isSidechain").and_then(Value::as_bool) == Some(true);
        if main {
            let texts: Vec<&str> = match o.pointer("/message/content") {
                Some(Value::String(s)) => vec![s.as_str()],
                Some(Value::Array(a)) => a.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect(),
                _ => Vec::new(),
            };
            let skill = texts.into_iter().filter(|t| t.starts_with(SKILL_BASE)).map(String::from);
            self.trace.skill_base_texts.extend(skill);
        }
        match o.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if main && self.trace.meta.model_id.is_none() {
                    self.trace.meta.model_id = model_of(o);
                }
                self.api(o, &ts, file);
                let actor = match agent {
                    Some(a) => Some(a.clone()),
                    None if sidechain => Some(AgentRef {
                        agent_type: "unknown".to_string(),
                        id: str_of("agentId").unwrap_or_default(),
                        depth: 1,
                    }),
                    None => None,
                };
                // What the assertion parser required of a call it read (it skipped the main
                // log's sidechain lines when the session has a subagents/ directory).
                let strict = !(sidechain && self.trace.meta.subagents_dir);
                let line_cwd = str_of("cwd").or_else(|| self.trace.meta.cwd.clone());
                for part in o.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                    if part.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let id = part.get("id").and_then(Value::as_str);
                    let name = part.get("name").and_then(Value::as_str);
                    if strict && (id.is_none() || name.is_none() || part.get("input").is_none()) {
                        self.trace.errors.push(format!("{at}: Failed to parse assistant message: tool_use without id, name or input"));
                    }
                    let id = id.unwrap_or("").to_string();
                    let tool = name.unwrap_or("").to_string();
                    let input = part.get("input").cloned().unwrap_or(Value::Null);
                    let repeat = dup || (!id.is_empty() && !self.seen_call.insert(id.clone()));
                    if !repeat {
                        if tool == "Grep" && input.get("output_mode").and_then(Value::as_str) == Some("content") {
                            let path = input.get("path").and_then(Value::as_str).map(String::from);
                            self.grep.insert(id.clone(), (path, line_cwd.clone()));
                        }
                        if tool == "Read" {
                            if let Some(p) = input
                                .get("file_path")
                                .and_then(Value::as_str)
                                .filter(|p| p.to_ascii_lowercase().ends_with(".md"))
                            {
                                self.reads.insert(id.clone(), join_path(line_cwd.as_deref(), p));
                            }
                        }
                    }
                    self.trace.events.push(Event::Call(Call {
                        id,
                        ts: ts.clone(),
                        tool,
                        input,
                        actor: actor.clone(),
                        file,
                        sidechain,
                        repeat,
                        outcome: None,
                        grep_hits: Vec::new(),
                        read_text: None,
                    }));
                }
            }
            _ if dup => {}
            Some("user") => self.user(o, &ts, main),
            Some("system") if main => {
                if o.get("subtype").and_then(Value::as_str) == Some("compact_boundary") && !ts.is_empty() {
                    self.trace.events.push(Event::Compaction { ts, summary: false });
                }
            }
            Some("attachment") => self.attachment(o, &ts, file),
            _ => {}
        }
    }

    fn api(&mut self, o: &Value, ts: &str, file: usize) {
        let msg = o.get("message");
        let usage = msg.and_then(|m| m.get("usage")).map(|u| {
            let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
            let cc = &u["cache_creation"];
            TokenCounts {
                input: n(u, "input_tokens"),
                cache_read: n(u, "cache_read_input_tokens"),
                cache_write: n(u, "cache_creation_input_tokens"),
                cache_write_5m: n(cc, "ephemeral_5m_input_tokens"),
                cache_write_1h: n(cc, "ephemeral_1h_input_tokens"),
                output: n(u, "output_tokens"),
            }
        });
        let msg_id = msg.and_then(|m| m.get("id")).and_then(Value::as_str).map(String::from);
        if let Some(id) = &msg_id {
            if let Some(&i) = self.seen_msg.get(&(file, id.clone())) {
                // A later line of the same response: only its usage, when the first had none.
                if let (Event::Api(a), Some(u)) = (&mut self.trace.events[i], usage) {
                    a.usage.get_or_insert(u);
                }
                return;
            }
            self.seen_msg.insert((file, id.clone()), self.trace.events.len());
        }
        let model = msg.and_then(|m| m.get("model")).and_then(Value::as_str).map(String::from);
        self.trace.events.push(Event::Api(Api { msg_id, ts: ts.to_string(), model, usage, file }));
    }

    fn user(&mut self, o: &Value, ts: &str, main: bool) {
        let decided_by = DecidedBy::of_line(o);
        let raw_code = o.pointer("/permissionDecision/reasonCode").and_then(Value::as_str);
        let denied = o.pointer("/permissionDecision/decision").and_then(Value::as_str) == Some("reject")
            || o.get("toolDenialKind").is_some_and(|v| !v.is_null());
        for b in o.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = b.get("tool_use_id").and_then(Value::as_str) else { continue };
            // An Agent/Task call's result names the subagent it started.
            if main {
                if let Some(agent) = o.pointer("/toolUseResult/agentId").and_then(Value::as_str) {
                    self.trace.agent_results.entry(agent.to_string()).or_insert_with(|| id.to_string());
                }
            }
            let status = if denied {
                ToolOutcome::Denied
            } else if b.get("is_error").and_then(Value::as_bool) == Some(true) {
                ToolOutcome::Error
            } else {
                ToolOutcome::Success
            };
            let text = b.get("content").map(text_of).unwrap_or_default();
            if status == ToolOutcome::Success {
                if let Some(path) = self.reads.get(id) {
                    if !self.read_texts.contains_key(id) && text.len() <= MAX_READ_TEXT {
                        if let Some((start, t)) = read_result(o, &text, path) {
                            let h = text_hash(&t);
                            self.trace.texts.entry(h).or_insert(t);
                            self.read_texts.insert(id.to_string(), (start, h));
                        }
                    }
                }
                if let Some((path, cwd)) = self.grep.get(id) {
                    if !self.hits.contains_key(id) {
                        let h = grep_hits(&text, path.as_deref(), cwd.as_deref());
                        self.hits.insert(id.to_string(), h);
                    }
                }
            }
            let reason_code = crate::reasons::code(raw_code, &text);
            // The first result wins; who decided comes from the first result line that says.
            let o = self.outcomes.entry(id.to_string()).or_insert(Outcome { status, decided_by, reason_code, text });
            o.decided_by = o.decided_by.or(decided_by);
        }
        if main && o.get("isCompactSummary").and_then(Value::as_bool) == Some(true) && !ts.is_empty() {
            self.trace.events.push(Event::Compaction { ts: ts.to_string(), summary: true });
        }
        if let Some(src) = o.get("sourceToolUseID").and_then(Value::as_str) {
            if o.get("isMeta").and_then(Value::as_bool) == Some(true) {
                let t = o.pointer("/message/content").map(text_of).unwrap_or_default();
                if t.starts_with(SKILL_BASE) {
                    let body = injected_body(&t);
                    self.trace.texts.entry(text_hash(body)).or_insert_with(|| body.to_string());
                }
                self.trace.events.push(Event::Injected { source: src.to_string(), text: t, main });
                return;
            }
        }
        // A skill invoked as a slash command (`/name args` or `/plugin:name args`): no Skill
        // tool_use; the prompt line carries `<command-name>`, and the next `isMeta` line (its
        // child, no `sourceToolUseID`) the body. Recorded as a Skill call `slash:<uuid>`.
        if main && o.get("isMeta").and_then(Value::as_bool) == Some(true) {
            let t = o.pointer("/message/content").map(text_of).unwrap_or_default();
            let parent = o.get("parentUuid").and_then(Value::as_str);
            if t.starts_with(SKILL_BASE) {
                if let Some((_, name, args)) = self.slash.take().filter(|(u, _, _)| Some(u.as_str()) == parent) {
                    let id = format!("slash:{}", o.get("uuid").and_then(Value::as_str).unwrap_or_default());
                    let body = injected_body(&t);
                    self.trace.texts.entry(text_hash(body)).or_insert_with(|| body.to_string());
                    self.trace.events.push(Event::Call(Call {
                        id: id.clone(),
                        ts: ts.to_string(),
                        tool: "Skill".to_string(),
                        input: serde_json::json!({ "skill": name, "args": args }),
                        actor: None,
                        file: 0,
                        sidechain: false,
                        repeat: false,
                        outcome: None,
                        grep_hits: Vec::new(),
                        read_text: None,
                    }));
                    self.outcomes.insert(
                        id.clone(),
                        Outcome { status: ToolOutcome::Success, decided_by: None, reason_code: None, text: String::new() },
                    );
                    self.trace.events.push(Event::Injected { source: id, text: t, main });
                    return;
                }
            }
        }
        if main && is_prompt(o) {
            self.slash = slash_command(o);
        }
        if main && is_prompt(o) && !ts.is_empty() {
            self.trace.events.push(Event::Prompt { ts: ts.to_string() });
        }
    }

    fn attachment(&mut self, o: &Value, ts: &str, file: usize) {
        let main = file == 0;
        let Some(a) = o.get("attachment") else { return };
        let mut load = |path: &str, mem_type: Option<String>, how: LoadHow, text: &str| {
            if !text.is_empty() {
                self.trace.texts.entry(text_hash(text)).or_insert_with(|| text.to_string());
            }
            self.trace.events.push(Event::Load(Load {
                path: path.to_string(),
                mem_type,
                how,
                text: text.to_string(),
                ts: ts.to_string(),
            }));
        };
        match a.get("type").and_then(Value::as_str) {
            Some("instructions") if main => {
                for f in a.get("files").and_then(Value::as_array).into_iter().flatten() {
                    let Some(p) = f.get("path").and_then(Value::as_str) else { continue };
                    let content = f.get("content").and_then(Value::as_str).unwrap_or("");
                    load(p, f.get("type").and_then(Value::as_str).map(String::from), LoadHow::Startup, content);
                }
            }
            Some("nested_memory") if main => {
                let p = a.get("path").or_else(|| a.pointer("/content/path")).and_then(Value::as_str);
                let Some(p) = p else { return };
                let content = a
                    .pointer("/content/content")
                    .and_then(Value::as_str)
                    .or_else(|| a.get("content").and_then(Value::as_str))
                    .unwrap_or("");
                let mem_type = a.pointer("/content/type").and_then(Value::as_str).map(String::from);
                load(p, mem_type, LoadHow::Nested, content);
            }
            Some("skill_listing") => {
                let names = a
                    .get("names")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|n| n.as_str().map(String::from))
                    .collect();
                self.trace.events.push(Event::Listing { names, file });
            }
            Some("max_turns_reached") => self.trace.events.push(Event::MaxTurns { file }),
            _ => {}
        }
    }

    /// Join each call with its result.
    fn finish(mut self) -> Trace {
        let mut joined = HashSet::new();
        for e in &mut self.trace.events {
            let Event::Call(c) = e else { continue };
            c.outcome = self.outcomes.get(&c.id).cloned();
            joined.insert(c.id.clone());
            if let Some(h) = self.hits.get(&c.id) {
                c.grep_hits = h.clone();
            }
            c.read_text = self.read_texts.get(&c.id).copied();
        }
        self.outcomes.retain(|id, _| !joined.contains(id));
        self.trace.unjoined = self.outcomes;
        self.trace
    }
}

/// The first line of an injected skill body.
pub(crate) const SKILL_BASE: &str = "Base directory for this skill:";

/// The model of an assistant line, unless it is a placeholder (`<synthetic>`).
fn model_of(o: &Value) -> Option<String> {
    o.pointer("/message/model").and_then(Value::as_str).filter(|m| !m.starts_with('<')).map(String::from)
}

impl DecidedBy {
    /// Read `permissionDecision` of a session-log line; `None` without one or for an
    /// unknown `source`.
    pub fn of_line(line: &Value) -> Option<Self> {
        let d = line.get("permissionDecision")?;
        let source = d.get("source").and_then(Value::as_str)?;
        let accept = d.get("decision").and_then(Value::as_str) == Some("accept");
        Some(match source {
            "config" => DecidedBy::Config,
            "hook" => DecidedBy::Hook,
            "user_reject" | "user_abort" => DecidedBy::UserReject,
            _ if !accept => return None,
            "user_permanent" => DecidedBy::UserPermanent,
            "user_temporary" if d.get("grantScope").and_then(Value::as_str) == Some("session") => {
                DecidedBy::UserSession
            }
            "user_temporary" => DecidedBy::UserOnce,
            _ => return None,
        })
    }
}

/// The text of message content: the string, or the text blocks joined with `\n`.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A slash-command prompt line (`<command-name>/name</command-name>`, optional
/// `<command-args>`): `(uuid, name without the leading /, args)`.
fn slash_command(o: &Value) -> Option<(String, String, String)> {
    let text = o.pointer("/message/content").map(text_of)?;
    let tag = |t: &str| {
        let open = format!("<{t}>");
        let start = text.find(&open)? + open.len();
        let end = start + text[start..].find(&format!("</{t}>"))?;
        Some(text[start..end].trim().to_string())
    };
    let name = tag("command-name")?.trim_start_matches('/').to_string();
    let uuid = o.get("uuid").and_then(Value::as_str)?.to_string();
    (!name.is_empty()).then(|| (uuid, name, tag("command-args").unwrap_or_default()))
}

/// Is this user line a genuine prompt (not a tool result, not meta)?
fn is_prompt(o: &Value) -> bool {
    if o.get("isMeta").and_then(Value::as_bool) == Some(true)
        || o.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        || o.get("toolUseResult").is_some()
    {
        return false;
    }
    match o.pointer("/message/content") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(parts)) => {
            !parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("tool_result"))
                && parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("text"))
        }
        _ => false,
    }
}

/// The body of an injected skill line (`Base directory for this skill: <dir>\n\n<body>`,
/// optionally followed by `\n\nARGUMENTS: <args>`), trimmed.
pub fn injected_body(text: &str) -> &str {
    let body = text.split_once('\n').map_or("", |(_, b)| b);
    let body = body.rfind("\n\nARGUMENTS: ").map_or(body, |i| &body[..i]);
    body.trim()
}

/// The file text of a Read result: `(first line, text)`. From the line's
/// `toolUseResult.file` (`content`, `startLine`) when it is for `path`, else from the result
/// text with Claude Code's line-number prefixes (`    12→`, `12\t`) stripped, up to the first
/// line without one.
pub fn read_result(o: &Value, text: &str, path: &str) -> Option<(u32, String)> {
    if let Some(f) = o.pointer("/toolUseResult/file") {
        if f.get("filePath").and_then(Value::as_str) == Some(path) {
            let content = f.get("content").and_then(Value::as_str)?;
            let start = f.get("startLine").and_then(Value::as_u64).unwrap_or(1).max(1);
            return Some((start as u32, content.to_string()));
        }
    }
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"^\s*(\d+)(?:→|\t)(.*)$").unwrap());
    let mut start = None;
    let mut out: Vec<&str> = Vec::new();
    for line in text.lines() {
        let Some(c) = re.captures(line) else { break };
        let n: u32 = c[1].parse().ok()?;
        match start {
            None => start = Some(n),
            Some(s) if n != s + out.len() as u32 => break,
            _ => {}
        }
        out.push(c.get(2).map_or("", |m| m.as_str()));
    }
    Some((start?, out.join("\n")))
}

fn join_path(base: Option<&str>, p: &str) -> String {
    match base {
        Some(b) if !p.starts_with('/') => format!("{}/{}", b.trim_end_matches('/'), p),
        _ => p.to_string(),
    }
}

/// The match lines of a Grep content result: `path:line:text` (path relative to the cwd or
/// absolute), or `line:text` when the search path is a single file. Context lines
/// (`path-line-`) and anything else are skipped.
pub fn grep_hits(text: &str, search_path: Option<&str>, cwd: Option<&str>) -> Vec<(String, u32)> {
    static WITH_PATH: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static BARE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let with_path = WITH_PATH.get_or_init(|| regex::Regex::new(r"^([^\s:][^:]*?):(\d+):").unwrap());
    let bare = BARE.get_or_init(|| regex::Regex::new(r"^(\d+):").unwrap());
    let single = search_path
        .map(|p| join_path(cwd, p))
        .filter(|p| Path::new(p).extension().is_some() && !p.contains('*'));
    let mut out = Vec::new();
    for line in text.lines() {
        if let (Some(c), Some(file)) = (bare.captures(line), single.as_ref()) {
            if let Ok(n) = c[1].parse() {
                out.push((file.clone(), n));
            }
            continue;
        }
        if let Some(c) = with_path.captures(line) {
            if let Ok(n) = c[2].parse() {
                out.push((join_path(cwd, &c[1]), n));
            }
        }
    }
    out
}
