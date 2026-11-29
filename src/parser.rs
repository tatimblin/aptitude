use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, BufReader};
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

/// Parse a JSONL file and extract all tool calls
pub fn parse_jsonl_file(path: &Path) -> Result<Vec<ToolCall>> {
    let file = File::open(path).context("Failed to open JSONL file")?;
    let reader = BufReader::new(file);
    let mut tool_calls = Vec::new();

    for line in reader.lines() {
        let line = line.context("Failed to read line")?;
        if let Some(calls) = parse_line_internal(&line)? {
            tool_calls.extend(calls);
        }
    }

    Ok(tool_calls)
}

/// Internal parsing: check type first, then parse full entry only for assistant messages
pub(crate) fn parse_line_internal(line: &str) -> Result<Option<Vec<ToolCall>>> {
    if line.trim().is_empty() {
        return Ok(None);
    }

    // First, check if this is an assistant message (lightweight parse)
    let type_check: EntryTypeCheck =
        serde_json::from_str(line).context("Failed to parse JSON line")?;

    if type_check.entry_type.as_deref() != Some("assistant") {
        // Not an assistant message, skip without full parse
        return Ok(None);
    }

    // Now do the full parse for assistant messages
    let entry: LogEntry =
        serde_json::from_str(line).context("Failed to parse assistant message")?;

    Ok(extract_tool_calls(&entry))
}

fn extract_tool_calls(entry: &LogEntry) -> Option<Vec<ToolCall>> {
    let timestamp = entry
        .timestamp
        .clone()
        .unwrap_or_default();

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
}
