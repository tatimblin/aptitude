use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

/// A tool call extracted from Claude Code logs
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolCall {
    pub name: String,
    pub params: Value,
    /// RFC3339 timestamp string from the session log (e.g. "2024-01-19T12:00:00Z").
    pub timestamp: String,
    /// The agent-assigned tool-use id (e.g. Claude's `tool_use.id`), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// How the call resolved, if a matching result was found in the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ToolOutcome>,
    /// The subagent that made this call. `None` means the main agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentRef>,
}

impl ToolCall {
    /// Create a tool call with no id, outcome, or agent attribution.
    pub fn new(name: impl Into<String>, params: Value, timestamp: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            params,
            timestamp: timestamp.into(),
            ..Default::default()
        }
    }

    /// What the call targets, for display: the skill (Skill), subagent type (Agent/Task),
    /// command (Bash), or path / pattern / URL; empty when it has none of these.
    pub fn target(&self) -> &str {
        const KEYS: [&str; 8] =
            ["skill", "subagent_type", "command", "file_path", "notebook_path", "path", "url", "pattern"];
        KEYS.iter().find_map(|k| self.params.get(*k).and_then(Value::as_str)).unwrap_or("")
    }

    /// The call was denied (by permissions or the user): it did not run.
    pub fn is_denied(&self) -> bool {
        self.outcome == Some(ToolOutcome::Denied)
    }
}

/// How a tool call resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    /// The tool ran and reported success.
    Success,
    /// The tool ran and reported an error (e.g. a non-zero Bash exit).
    Error,
    /// The tool call was rejected by permissions or the user.
    Denied,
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

/// Identifies the subagent that made a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRef {
    /// The subagent type (e.g. `general-purpose`).
    pub agent_type: String,
    /// The subagent's id.
    pub id: String,
    /// Spawn depth: 1 for a subagent of the main agent, 2 for its child, and so on.
    pub depth: u32,
}

/// Lightweight struct to check entry type before full parse
#[derive(Debug, Deserialize)]
struct EntryTypeCheck {
    #[serde(rename = "type")]
    entry_type: Option<String>,
    /// `true` on lines that belong to a subagent transcript. Older Claude Code
    /// versions interleaved these into the main session file.
    #[serde(rename = "isSidechain", default)]
    is_sidechain: Option<bool>,
    /// The subagent id on sidechain lines (older interleaved logs).
    #[serde(rename = "agentId", default)]
    agent_id: Option<String>,
}

/// Raw log entry from JSONL (only valid for assistant messages)
#[derive(Debug, Deserialize)]
struct LogEntry {
    timestamp: Option<String>,
    message: Option<MessageContent>,
}

#[derive(Debug, Deserialize)]
struct MessageContent {
    content: Option<Vec<ContentBlock>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
#[allow(dead_code)]
enum ContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: Option<Value>,
    },
    #[serde(other)]
    Other,
}

/// What one session-log line contributes.
#[derive(Debug, Clone)]
pub(crate) enum LineRecord {
    /// Nothing relevant: metadata lines (`attachment`, `api-request*`,
    /// `session-owner`, `cost-state`, ...), text-only messages, or skipped
    /// sidechain lines.
    Skip,
    /// An `assistant` line with one or more `tool_use` blocks.
    Calls(Vec<ToolCall>),
    /// A `user` line with one or more `tool_result` blocks, as
    /// `(tool_use_id, outcome)` pairs.
    Results(Vec<(String, ToolOutcome)>),
}

/// Options for parsing one session-log file.
#[derive(Debug, Clone, Copy, Default)]
pub struct ParseOptions {
    /// Keep lines marked `isSidechain: true`.
    ///
    /// `false` for a main session file (sidechain lines there are subagent
    /// traffic, which is read from the subagent files instead); `true` for a
    /// subagent transcript, where every line is a sidechain line.
    pub include_sidechain: bool,
    /// Keep `isSidechain: true` lines and tag their calls as subagent calls
    /// (`AgentRef { agent_type: "unknown", id: <agentId or "">, depth: 1 }`).
    ///
    /// For main session files written before Claude Code 2.1.332, which
    /// interleave subagent traffic into the main file and have no
    /// `subagents/` directory. Implies `include_sidechain`.
    pub tag_sidechain: bool,
}

impl ParseOptions {
    /// Options for a main session file: sidechain lines are skipped.
    pub fn main_session() -> Self {
        Self { include_sidechain: false, tag_sidechain: false }
    }

    /// Options for a subagent transcript: sidechain lines are kept.
    pub fn subagent() -> Self {
        Self { include_sidechain: true, tag_sidechain: false }
    }

    /// Options for a legacy main session file with interleaved sidechain
    /// lines (no `subagents/` directory): see [`ParseOptions::tag_sidechain`].
    pub fn legacy_main_session() -> Self {
        Self { include_sidechain: true, tag_sidechain: true }
    }
}

/// Parse a main Claude Code session file and extract all tool calls, with
/// outcomes joined from the matching `tool_result` lines.
///
/// Lines marked `isSidechain: true` are skipped. Subagent transcripts are not
/// read here; use the agent's `parse_session` (or
/// `AgentHarness::parse_session_file`) for the merged view including subagents.
pub fn parse_jsonl_file(path: &Path) -> Result<Vec<ToolCall>> {
    parse_jsonl_file_with(path, ParseOptions::main_session())
}

/// Parse one session-log file with explicit options, joining outcomes.
pub fn parse_jsonl_file_with(path: &Path, opts: ParseOptions) -> Result<Vec<ToolCall>> {
    let mut file = File::open(path)
        .with_context(|| format!("Failed to open JSONL file {}", path.display()))?;
    let mut content = String::new();
    file.read_to_string(&mut content)
        .with_context(|| format!("Failed to read JSONL file {}", path.display()))?;
    parse_jsonl_str(&content, opts)
}

/// Parse session-log content (one JSON object per line), joining each
/// `tool_use` with its `tool_result` on `tool_use_id`.
///
/// A final line without a trailing newline that fails to parse is ignored: it
/// is a line the agent is still writing. Any other malformed line is an error.
pub fn parse_jsonl_str(content: &str, opts: ParseOptions) -> Result<Vec<ToolCall>> {
    let mut calls = Vec::new();
    let mut outcomes: HashMap<String, ToolOutcome> = HashMap::new();

    let complete = content.ends_with('\n');
    let lines: Vec<&str> = content.lines().collect();
    let last = lines.len().saturating_sub(1);

    for (i, line) in lines.iter().enumerate() {
        let record = match parse_line_record(line, opts) {
            Ok(r) => r,
            Err(_) if i == last && !complete => break,
            Err(e) => return Err(e.context(format!("line {}", i + 1))),
        };
        match record {
            LineRecord::Skip => {}
            LineRecord::Calls(c) => calls.extend(c),
            LineRecord::Results(results) => {
                for (id, outcome) in results {
                    outcomes.entry(id).or_insert(outcome);
                }
            }
        }
    }

    join_outcomes(&mut calls, &outcomes);
    Ok(calls)
}

/// Set each call's `outcome` from `outcomes`, keyed by the call's `id`.
///
/// Calls with no id, or no matching result, are left unchanged.
pub fn join_outcomes(calls: &mut [ToolCall], outcomes: &HashMap<String, ToolOutcome>) {
    for call in calls.iter_mut() {
        if let Some(outcome) = call.id.as_ref().and_then(|id| outcomes.get(id)) {
            call.outcome = Some(*outcome);
        }
    }
}

/// Merge several per-file call lists into one, ordered by timestamp.
///
/// The sort is stable: calls with equal timestamps keep group order (so put
/// the main session first) and then file order. A call with an empty
/// timestamp sorts with the previous call of its own group. Timestamps are
/// compared as strings, which is chronological for Claude Code's fixed-width
/// UTC RFC3339 format (`2026-11-28T01:11:26.140Z`).
pub fn merge_by_timestamp(groups: Vec<Vec<ToolCall>>) -> Vec<ToolCall> {
    let mut keyed: Vec<(String, ToolCall)> = Vec::new();
    for group in groups {
        let mut prev = String::new();
        for call in group {
            if !call.timestamp.is_empty() {
                prev = call.timestamp.clone();
            }
            keyed.push((prev.clone(), call));
        }
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    keyed.into_iter().map(|(_, call)| call).collect()
}

/// Per-line parse used by streaming: the `tool_use` calls on an assistant line.
///
/// Sidechain lines are skipped. Outcomes are never set; they need the whole
/// file (see [`parse_jsonl_str`]).
pub(crate) fn parse_line_internal(line: &str) -> Result<Option<Vec<ToolCall>>> {
    match parse_line_record(line, ParseOptions::main_session())? {
        LineRecord::Calls(calls) => Ok(Some(calls)),
        _ => Ok(None),
    }
}

/// Classify one line: tool calls, tool results, or nothing.
pub(crate) fn parse_line_record(line: &str, opts: ParseOptions) -> Result<LineRecord> {
    if line.trim().is_empty() {
        return Ok(LineRecord::Skip);
    }

    // Lightweight parse first: most lines are neither assistant nor user.
    let header: EntryTypeCheck =
        serde_json::from_str(line).context("Failed to parse JSON line")?;

    let sidechain = header.is_sidechain == Some(true);
    if sidechain && !(opts.include_sidechain || opts.tag_sidechain) {
        return Ok(LineRecord::Skip);
    }

    match header.entry_type.as_deref() {
        Some("assistant") => {
            let entry: LogEntry =
                serde_json::from_str(line).context("Failed to parse assistant message")?;
            let Some(mut calls) = extract_tool_calls(&entry) else {
                return Ok(LineRecord::Skip);
            };
            if sidechain && opts.tag_sidechain {
                let agent = AgentRef {
                    agent_type: "unknown".to_string(),
                    id: header.agent_id.unwrap_or_default(),
                    depth: 1,
                };
                for call in &mut calls {
                    call.agent = Some(agent.clone());
                }
            }
            Ok(LineRecord::Calls(calls))
        }
        Some("user") => {
            let entry: Value =
                serde_json::from_str(line).context("Failed to parse user message")?;
            let results = extract_tool_results(&entry);
            if results.is_empty() {
                Ok(LineRecord::Skip)
            } else {
                Ok(LineRecord::Results(results))
            }
        }
        _ => Ok(LineRecord::Skip),
    }
}

/// Extract `(tool_use_id, outcome)` for each `tool_result` block on a user line.
///
/// In Claude Code 2.1.332 the denial markers are top-level fields of the user
/// line (not of `toolUseResult`): `permissionDecision: {decision: "reject", ..}`
/// and `toolDenialKind: "user-rejected"`. Each result line carries one
/// `tool_result`, so a line-level denial applies to every result on the line.
fn extract_tool_results(entry: &Value) -> Vec<(String, ToolOutcome)> {
    let Some(blocks) = entry
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let rejected = entry
        .get("permissionDecision")
        .and_then(|p| p.get("decision"))
        .and_then(Value::as_str)
        == Some("reject");
    let denial_kind = entry.get("toolDenialKind").is_some_and(|v| !v.is_null());
    let denied = rejected || denial_kind;

    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        .filter_map(|b| {
            let id = b.get("tool_use_id")?.as_str()?.to_string();
            let outcome = if denied {
                ToolOutcome::Denied
            } else if b.get("is_error").and_then(Value::as_bool) == Some(true) {
                ToolOutcome::Error
            } else {
                ToolOutcome::Success
            };
            Some((id, outcome))
        })
        .collect()
}

fn extract_tool_calls(entry: &LogEntry) -> Option<Vec<ToolCall>> {
    let timestamp = entry.timestamp.clone().unwrap_or_default();

    let message = entry.message.as_ref()?;
    let content = message.content.as_ref()?;

    let calls: Vec<ToolCall> = content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, input } => Some(ToolCall {
                id: Some(id.clone()),
                ..ToolCall::new(name.clone(), input.clone(), timestamp.clone())
            }),
            _ => None,
        })
        .collect();

    if calls.is_empty() {
        None
    } else {
        Some(calls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_shows_skill_and_falls_back_to_paths() {
        let t = |name: &str, p: Value| ToolCall::new(name, p, "").target().to_string();
        assert_eq!(t("Skill", serde_json::json!({"skill": "planner", "args": "x"})), "planner");
        assert_eq!(t("Agent", serde_json::json!({"subagent_type": "reviewer", "prompt": "p"})), "reviewer");
        assert_eq!(t("Bash", serde_json::json!({"command": "ls"})), "ls");
        assert_eq!(t("Read", serde_json::json!({"file_path": "/a"})), "/a");
        assert_eq!(t("TodoWrite", serde_json::json!({"todos": []})), "");
    }

    #[test]
    fn test_parse_tool_use() {
        let json = r#"{"type":"assistant","timestamp":"2024-01-19T12:00:00Z","message":{"content":[{"type":"tool_use","id":"123","name":"Read","input":{"file_path":"/tmp/test.txt"}}]}}"#;
        let calls = parse_line_internal(json).unwrap().unwrap_or_default();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "Read");
        assert_eq!(calls[0].id.as_deref(), Some("123"));
        assert!(calls[0].outcome.is_none());
        assert!(calls[0].agent.is_none());
    }

    #[test]
    fn test_tool_outcome_serde_names() {
        for (outcome, name) in [
            (ToolOutcome::Success, "\"success\""),
            (ToolOutcome::Error, "\"error\""),
            (ToolOutcome::Denied, "\"denied\""),
        ] {
            assert_eq!(serde_json::to_string(&outcome).unwrap(), name);
            assert_eq!(serde_json::from_str::<ToolOutcome>(name).unwrap(), outcome);
        }
    }

    #[test]
    fn decided_by_reads_every_source() {
        use serde_json::json;
        let d = |pd: Value| DecidedBy::of_line(&json!({ "permissionDecision": pd }));
        assert_eq!(d(json!({"decision":"accept","source":"config","reasonType":"rule"})), Some(DecidedBy::Config));
        assert_eq!(d(json!({"decision":"reject","source":"config","reasonCode":"bashMiss:too-complex"})), Some(DecidedBy::Config));
        assert_eq!(d(json!({"decision":"accept","source":"user_temporary"})), Some(DecidedBy::UserOnce));
        assert_eq!(d(json!({"decision":"accept","source":"user_temporary","grantScope":"once"})), Some(DecidedBy::UserOnce));
        assert_eq!(d(json!({"decision":"accept","source":"user_temporary","grantScope":"session"})), Some(DecidedBy::UserSession));
        assert_eq!(d(json!({"decision":"accept","source":"user_permanent"})), Some(DecidedBy::UserPermanent));
        assert_eq!(d(json!({"decision":"reject","source":"user_reject"})), Some(DecidedBy::UserReject));
        assert_eq!(d(json!({"decision":"reject","source":"user_abort"})), Some(DecidedBy::UserReject));
        assert_eq!(d(json!({"decision":"reject","source":"hook","reasonType":"hook"})), Some(DecidedBy::Hook));
        assert_eq!(d(json!({"decision":"accept","source":"martian"})), None);
        assert_eq!(DecidedBy::of_line(&json!({"type":"user"})), None);
        assert!(DecidedBy::UserSession.is_user_approval() && !DecidedBy::UserReject.is_user_approval());
        assert_eq!(serde_json::to_string(&DecidedBy::UserOnce).unwrap(), "\"user_once\"");
    }

    #[test]
    fn test_skip_user_messages() {
        // User messages are skipped early (before full parse) based on type field
        let json = r#"{"type":"user","timestamp":"2024-01-19T12:00:00Z","message":{"content":"hello"}}"#;
        let calls = parse_line_internal(json).unwrap();
        assert!(calls.is_none());
    }

    #[test]
    fn test_skip_system_messages() {
        // System/meta messages are also skipped
        let json = r#"{"type":"system","subtype":"turn_duration","durationMs":318950}"#;
        let calls = parse_line_internal(json).unwrap();
        assert!(calls.is_none());
    }

    fn fixture(rel: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/claude-2.1.332")
            .join(rel)
    }

    fn outcome_of(calls: &[ToolCall], id: &str) -> Option<ToolOutcome> {
        calls
            .iter()
            .find(|c| c.id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("no call {id}"))
            .outcome
    }

    #[test]
    fn test_outcome_join_on_real_shapes() {
        let calls =
            parse_jsonl_file(&fixture("outcomes/11111111-0000-4000-8000-000000000001.jsonl"))
                .unwrap();
        let names: Vec<&str> = calls.iter().map(|c| c.name.as_str()).collect();
        // api-request-blob echoes and the sidechain Grep are not calls.
        assert_eq!(names, ["Read", "Bash", "Write", "Edit", "Bash", "Glob"]);

        assert_eq!(outcome_of(&calls, "toolu_read"), Some(ToolOutcome::Success));
        assert_eq!(outcome_of(&calls, "toolu_bash_fail"), Some(ToolOutcome::Error));
        assert_eq!(outcome_of(&calls, "toolu_write_denied"), Some(ToolOutcome::Denied));
        assert_eq!(outcome_of(&calls, "toolu_edit_denied"), Some(ToolOutcome::Denied));
        assert_eq!(outcome_of(&calls, "toolu_bash_ok"), Some(ToolOutcome::Success));
        assert_eq!(outcome_of(&calls, "toolu_glob_noresult"), None);
        assert!(calls.iter().all(|c| c.agent.is_none()));
    }

    #[test]
    fn test_denied_via_permission_decision_only() {
        let log = concat!(
            r#"{"type":"assistant","timestamp":"t1","message":{"content":[{"type":"tool_use","id":"x","name":"Write","input":{}}]}}"#,
            "\n",
            r#"{"type":"user","timestamp":"t2","message":{"content":[{"type":"tool_result","tool_use_id":"x","content":"no","is_error":true}]},"permissionDecision":{"decision":"reject","source":"config"}}"#,
            "\n"
        );
        let calls = parse_jsonl_str(log, ParseOptions::main_session()).unwrap();
        assert_eq!(calls[0].outcome, Some(ToolOutcome::Denied));
    }

    #[test]
    fn test_legacy_sidechain_lines_tagged_as_subagent_calls() {
        let content = concat!(
            r#"{"type":"assistant","timestamp":"t1","message":{"content":[{"type":"tool_use","id":"m","name":"Read","input":{}}]}}"#, "\n",
            r#"{"type":"assistant","isSidechain":true,"agentId":"a7","timestamp":"t2","message":{"content":[{"type":"tool_use","id":"s1","name":"Read","input":{"file_path":"/w/.env"}}]}}"#, "\n",
            r#"{"type":"assistant","isSidechain":true,"timestamp":"t3","message":{"content":[{"type":"tool_use","id":"s2","name":"Bash","input":{}}]}}"#, "\n",
            r#"{"type":"user","isSidechain":true,"message":{"content":[{"type":"tool_result","tool_use_id":"s1","is_error":true}]}}"#, "\n",
        );
        // Main-session parse (2.1.332+ layout) drops them.
        let calls = parse_jsonl_str(content, ParseOptions::main_session()).unwrap();
        assert_eq!(calls.len(), 1);
        // Legacy parse keeps and tags them.
        let calls = parse_jsonl_str(content, ParseOptions::legacy_main_session()).unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[0].agent.is_none());
        let a = calls[1].agent.as_ref().unwrap();
        assert_eq!((a.agent_type.as_str(), a.id.as_str(), a.depth), ("unknown", "a7", 1));
        assert_eq!(calls[1].outcome, Some(ToolOutcome::Error));
        assert_eq!(calls[2].agent.as_ref().unwrap().id, "");
    }

    #[test]
    fn test_sidechain_kept_for_subagent_files() {
        let line = r#"{"type":"assistant","isSidechain":true,"timestamp":"t","message":{"content":[{"type":"tool_use","id":"s","name":"Grep","input":{}}]}}"#;
        assert!(parse_line_internal(line).unwrap().is_none());
        let calls = parse_jsonl_str(&format!("{line}\n"), ParseOptions::subagent()).unwrap();
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn test_partial_trailing_line_ignored_but_bad_line_errors() {
        let good = r#"{"type":"assistant","timestamp":"t","message":{"content":[{"type":"tool_use","id":"a","name":"Read","input":{}}]}}"#;
        let partial = format!("{good}\n{{\"type\":\"user\",\"mess");
        assert_eq!(parse_jsonl_str(&partial, ParseOptions::main_session()).unwrap().len(), 1);
        let bad = format!("{{not json\n{good}\n");
        assert!(parse_jsonl_str(&bad, ParseOptions::main_session()).is_err());
    }

    #[test]
    fn test_new_metadata_line_types_skipped() {
        for line in [
            r#"{"type":"session-owner","accountUuid":"x","sessionId":"s"}"#,
            r#"{"type":"attachment","attachment":{"type":"environment"}}"#,
            r#"{"type":"tools-used","tools":["Agent"]}"#,
            r#"{"type":"api-request","params":{}}"#,
            r#"{"type":"api-request-blob","message":{"content":[{"type":"tool_use","id":"1","name":"Read","input":{}}]}}"#,
            r#"{"type":"cost-state","totalCostUSD":0.1}"#,
        ] {
            assert!(
                matches!(parse_line_record(line, ParseOptions::main_session()).unwrap(), LineRecord::Skip),
                "{line}"
            );
        }
    }

    #[test]
    fn test_merge_by_timestamp_is_stable() {
        let c = |name: &str, ts: &str| ToolCall::new(name, Value::Null, ts);
        let main = vec![c("M1", "2026-01-01T00:00:01.000Z"), c("M2", "2026-01-01T00:00:03.000Z")];
        let sub = vec![
            c("S1", "2026-01-01T00:00:01.000Z"),
            c("S2", ""),
            c("S3", "2026-01-01T00:00:02.000Z"),
        ];
        let merged = merge_by_timestamp(vec![main, sub]);
        let names: Vec<&str> = merged.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["M1", "S1", "S2", "S3", "M2"]);
    }
}
