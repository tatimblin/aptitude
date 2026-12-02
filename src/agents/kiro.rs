//! Kiro agent adapter.
//!
//! This adapter integrates with Kiro CLI (`kiro chat --no-interactive`).
//! Unlike Claude which uses JSONL files, Kiro stores session data in a SQLite database.

use anyhow::{anyhow, Context, Result};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{Agent, ExecutionConfig, RawExecutionResult, ToolNameMapping};
use crate::parser::ToolCall;

// =========================================================================
// Kiro JSON data structures for parsing session logs
// =========================================================================

/// Tool use entry from Kiro's JSON format.
#[derive(Debug, Deserialize)]
struct KiroToolUse {
    name: String,
    args: Value,
}

/// Wrapper for the tool_uses array in Kiro's ToolUse content.
#[derive(Debug, Deserialize)]
struct KiroToolUseWrapper {
    tool_uses: Vec<KiroToolUse>,
}

/// Assistant response - can be ToolUse or other types.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum KiroAssistantResponse {
    ToolUse {
        #[serde(rename = "ToolUse")]
        tool_use: KiroToolUseWrapper,
    },
    #[allow(dead_code)]
    Other(Value),
}

/// User message structure to extract timestamp.
#[derive(Debug, Deserialize)]
struct KiroUserMessage {
    timestamp: Option<String>,
}

/// A history entry containing user and assistant messages.
#[derive(Debug, Deserialize)]
struct KiroHistoryEntry {
    user: KiroUserMessage,
    assistant: Option<KiroAssistantResponse>,
}

/// Top-level conversation structure from Kiro's database.
#[derive(Debug, Deserialize)]
struct KiroConversation {
    history: Vec<KiroHistoryEntry>,
}

// =========================================================================
// Helper functions for Kiro database access
// =========================================================================

/// The platform data directory, as the `dirs` crate's `data_dir()` gave it.
fn data_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        std::env::home_dir().map(|h| h.join("Library/Application Support"))
    } else if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|h| h.join("AppData").join("Roaming")))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::home_dir().map(|h| h.join(".local/share")))
    }
}

/// Get the path to Kiro's SQLite database.
///
/// Resolution order:
/// 1. `KIRO_DB_PATH` environment variable (for testing and custom installs)
/// 2. Platform data directory via [`data_dir`]:
///    - macOS: `~/Library/Application Support/kiro-cli/data.sqlite3`
///    - Linux: `$XDG_DATA_HOME/kiro-cli/data.sqlite3` (or `~/.local/share/...`)
///    - Windows: `%APPDATA%/kiro-cli/data.sqlite3` (or `~/AppData/Roaming/...`)
fn get_kiro_db_path() -> Result<PathBuf> {
    // Allow override via environment variable
    if let Ok(path) = std::env::var("KIRO_DB_PATH") {
        let db_path = PathBuf::from(path);
        if !db_path.exists() {
            return Err(anyhow!(
                "Kiro database not found at {} (from KIRO_DB_PATH).",
                db_path.display()
            ));
        }
        return Ok(db_path);
    }

    let data_dir =
        data_dir().ok_or_else(|| anyhow!("Could not determine platform data directory"))?;

    let db_path = data_dir.join("kiro-cli").join("data.sqlite3");

    if !db_path.exists() {
        return Err(anyhow!(
            "Kiro database not found at {}. Kiro may not be installed or has not been used yet.",
            db_path.display()
        ));
    }

    Ok(db_path)
}

/// Parse tool uses from Kiro's JSON content format.
/// Extracts tool calls from assistant messages containing ToolUse content.
///
/// Names stay native here; `AgentHarness` maps the known ones (see
/// [`KiroAdapter::new`]) and passes every other name through unchanged.
///
/// `outcome` is always `None` for Kiro. This parser reads only
/// `history[].assistant.ToolUse.tool_uses[].{name,args}`. Kiro (like the
/// Amazon Q CLI it derives from) appears to record results on the *next*
/// history entry's user message (`ToolUseResults.tool_use_results[]` with a
/// `tool_use_id` and a `status` of `Success`/`Error`), and each tool use
/// carries an `id`. That would support an outcome join, but it has not been
/// checked against a real Kiro database (none was available), and there is no
/// denial marker, so nothing is built on it yet.
pub(crate) fn parse_kiro_tool_uses(content: &str) -> Result<Vec<ToolCall>> {
    let conversation: KiroConversation =
        serde_json::from_str(content).context("Failed to parse Kiro conversation JSON")?;

    let mut tool_calls = Vec::new();

    for entry in conversation.history {
        // Get timestamp from user message for this exchange (keep full ISO format)
        let timestamp = entry
            .user
            .timestamp
            .clone()
            .unwrap_or_default();

        if let Some(KiroAssistantResponse::ToolUse { tool_use }) = entry.assistant {
            for tu in tool_use.tool_uses {
                tool_calls.push(ToolCall::new(tu.name, tu.args, timestamp.clone()));
            }
        }
    }

    Ok(tool_calls)
}

/// Query tool calls from the Kiro database for a specific working directory.
/// If start_time_ms is provided, only returns conversations updated after that time.
///
/// **Known limitation (TOCTOU):** The start timestamp is recorded before spawning
/// the Kiro process. If another Kiro session writes to the same working directory
/// between the timestamp snapshot and execution, its data may be included.
/// A session-ID–based approach would eliminate this race but requires upstream
/// Kiro support.
fn query_tool_calls(db_path: &Path, working_dir: &Path, start_time_ms: Option<u64>) -> Result<Vec<ToolCall>> {
    let conn = Connection::open(db_path).context("Failed to open Kiro database")?;

    let working_dir_str = working_dir.to_string_lossy();

    let mut tool_calls = Vec::new();

    // Use 0 as the default start time to match all conversations
    let start_ms = start_time_ms.unwrap_or(0) as i64;

    let mut stmt = conn
        .prepare(
            "SELECT value FROM conversations_v2 WHERE key = ?1 AND updated_at >= ?2 ORDER BY updated_at DESC LIMIT 1",
        )
        .context("Failed to prepare SQL query")?;

    let rows: Vec<String> = stmt
        .query_map(rusqlite::params![&working_dir_str, start_ms], |row| {
            row.get::<_, String>(0)
        })
        .context("Failed to execute SQL query")?
        .filter_map(|r| match r {
            Ok(val) => Some(val),
            Err(e) => {
                eprintln!("Warning: Failed to read database row: {}", e);
                None
            }
        })
        .collect();

    for content in rows {
        match parse_kiro_tool_uses(&content) {
            Ok(calls) => tool_calls.extend(calls),
            Err(e) => {
                // Log parsing errors but continue with other conversations
                eprintln!("Warning: Failed to parse conversation content: {}", e);
            }
        }
    }

    Ok(tool_calls)
}

/// Agent-specific context for Kiro session recovery.
///
/// Stored in `RawExecutionResult::agent_context` by `execute()` and
/// downcast in `parse_session()` to query the correct conversation.
struct KiroSessionContext {
    working_dir: PathBuf,
    start_time_ms: u64,
}

/// Kiro agent adapter.
pub struct KiroAdapter {
    mapping: ToolNameMapping,
}

impl KiroAdapter {
    pub fn new() -> Self {
        // Kiro tool name mappings to canonical names
        let mut mapping = ToolNameMapping::new();
        mapping.add("fs_read", "Read");
        mapping.add("execute_bash", "Bash");
        mapping.add("fs_write", "Write");
        mapping.add("fs_edit", "Edit");
        mapping.add("glob", "Glob");
        mapping.add("grep", "Grep");
        Self { mapping }
    }
}

impl Default for KiroAdapter {
    fn default() -> Self {
        Self::new()
    }
}

/// Get current time in milliseconds since Unix epoch.
fn current_time_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Build the `kiro-cli chat --no-interactive` command (without working dir or stdio).
///
/// Kiro supports only the `model` and `extra_args` run options; any other
/// option is rejected rather than silently ignored.
pub(crate) fn build_kiro_command(config: &ExecutionConfig) -> Result<Command> {
    let options = &config.options;
    let mut unsupported = Vec::new();
    if options.permission_mode.is_some() {
        unsupported.push("permission_mode");
    }
    if !options.allowed_tools.is_empty() {
        unsupported.push("allowed_tools");
    }
    if !options.disallowed_tools.is_empty() {
        unsupported.push("disallowed_tools");
    }
    if !unsupported.is_empty() {
        anyhow::bail!(
            "{} not supported by the kiro agent",
            unsupported.join(", ")
        );
    }

    let mut cmd = Command::new("kiro-cli");
    cmd.arg("chat").arg("--no-interactive");
    if let Some(model) = &options.model {
        cmd.arg("--model").arg(model);
    }
    cmd.args(config.all_extra_args());
    cmd.envs(config.env.iter().map(|(k, v)| (k, v)));
    Ok(cmd)
}

impl Agent for KiroAdapter {
    fn name(&self) -> &'static str {
        "kiro"
    }

    fn execute(&self, prompt: &str, config: &ExecutionConfig) -> Result<RawExecutionResult> {
        // Record start time for filtering database queries
        let start_time_ms = current_time_ms();

        let mut cmd = build_kiro_command(config)?;

        // Set working directory if provided, canonicalize for database matching
        let working_dir = if let Some(dir) = &config.working_dir {
            cmd.current_dir(dir);
            // Canonicalize to match how Kiro stores paths in the database
            dir.canonicalize().ok().or_else(|| Some(dir.clone()))
        } else {
            // Use current directory as working_dir for database queries
            std::env::current_dir().ok().and_then(|d| d.canonicalize().ok())
        };

        // Set up stdin pipe for prompt
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn().context("Failed to spawn kiro command")?;

        // Write prompt to stdin
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(prompt.as_bytes())
                .context("Failed to write prompt to kiro stdin")?;
        }

        let output = child
            .wait_with_output()
            .context("Failed to wait for kiro command")?;

        // Capture stdout
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stdout = if stdout.is_empty() { None } else { Some(stdout) };

        let agent_context: Option<Box<dyn std::any::Any + Send>> = working_dir.map(|dir| {
            Box::new(KiroSessionContext {
                working_dir: dir,
                start_time_ms,
            }) as Box<dyn std::any::Any + Send>
        });

        Ok(RawExecutionResult {
            session_log_path: None, // Kiro uses SQLite database, not log files
            stdout,
            agent_context,
            exit_code: output.status.code(),
        })
    }

    fn parse_session(&self, result: &RawExecutionResult) -> Result<Vec<ToolCall>> {
        let db_path = get_kiro_db_path()?;

        let ctx = result
            .agent_context
            .as_ref()
            .and_then(|c| c.downcast_ref::<KiroSessionContext>())
            .ok_or_else(|| {
                anyhow!("No Kiro session context in execution result - cannot query database")
            })?;

        query_tool_calls(&db_path, &ctx.working_dir, Some(ctx.start_time_ms))
    }

    fn tool_mapping(&self) -> &ToolNameMapping {
        &self.mapping
    }

    fn is_available(&self) -> bool {
        Command::new("kiro-cli")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn grade(&self, prompt: &str, model: Option<&str>) -> Result<String> {
        let mut cmd = Command::new("kiro-cli");
        cmd.arg("chat").arg("--no-interactive");

        // Pass model override if provided
        if let Some(m) = model {
            cmd.arg("--model").arg(m);
        }

        // Set up stdin pipe for prompt
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .context("Failed to spawn kiro command for grading")?;

        // Write prompt to stdin
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(prompt.as_bytes())
                .context("Failed to write prompt to kiro stdin")?;
        }

        let output = child
            .wait_with_output()
            .context("Failed to wait for kiro command")?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();

        if stdout.trim().is_empty() {
            anyhow::bail!("Grading agent returned empty response");
        }

        Ok(stdout)
    }

}


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_kiro_rejects_unsupported_options() {
        for config in [
            ExecutionConfig::new().with_permission_mode("acceptEdits"),
            ExecutionConfig::new().with_allowed_tools(["Edit"]),
            ExecutionConfig::new().with_disallowed_tools(["Bash"]),
        ] {
            let err = build_kiro_command(&config).unwrap_err().to_string();
            assert!(err.contains("not supported by the kiro agent"), "{err}");
        }
    }

    #[test]
    fn test_kiro_maps_model_and_args() {
        let config = ExecutionConfig::new().with_model("m1").with_args(["--trust-all-tools"]);
        let cmd = build_kiro_command(&config).unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["chat", "--no-interactive", "--model", "m1", "--trust-all-tools"]);
    }

    #[test]
    fn test_kiro_adapter_tool_mapping_maps_known_tools() {
        let adapter = KiroAdapter::new();
        let mapping = adapter.tool_mapping();
        assert_eq!(mapping.to_canonical("fs_read"), "Read");
        assert_eq!(mapping.to_canonical("execute_bash"), "Bash");
        assert_eq!(mapping.to_canonical("fs_write"), "Write");
        assert_eq!(mapping.to_canonical("fs_edit"), "Edit");
        assert_eq!(mapping.to_canonical("glob"), "Glob");
        assert_eq!(mapping.to_canonical("grep"), "Grep");
        // Unmapped names pass through unchanged
        assert_eq!(mapping.to_canonical("unknown_tool"), "unknown_tool");
    }

    /// A Kiro conversation: one history entry per turn, each an assistant
    /// `ToolUse` with the given `tool_uses` (orig_name/orig_args omitted:
    /// they're optional).
    fn history(turns: &[Value]) -> String {
        let entries: Vec<Value> = turns
            .iter()
            .map(|tool_uses| {
                json!({
                    "user": {},
                    "assistant": {"ToolUse": {
                        "message_id": "test-id", "content": "test", "tool_uses": tool_uses
                    }}
                })
            })
            .collect();
        json!({ "history": entries }).to_string()
    }

    #[test]
    fn test_parse_kiro_tool_uses_basic() {
        let json = json!({"history": [{
            "user": {"timestamp": "2026-02-23T21:20:31.146289-08:00"},
            "assistant": {"ToolUse": {"message_id": "m", "content": "c", "tool_uses": [{
                "id": "tool_123", "name": "readFile", "orig_name": "readFile",
                "args": {"path": "src/main.rs"}, "orig_args": {"path": "src/main.rs"}
            }]}}
        }]})
        .to_string();
        let calls = parse_kiro_tool_uses(&json).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "readFile");
        assert_eq!(calls[0].params["path"], "src/main.rs");
        assert_eq!(calls[0].timestamp, "2026-02-23T21:20:31.146289-08:00");
    }

    #[test]
    fn test_parse_shapes() {
        let calls = parse_kiro_tool_uses(&history(&[json!([
            {"id": "tool_789", "name": "listFiles", "args": {"directory": "/tmp"}}
        ])]))
        .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "listFiles");
        assert_eq!(calls[0].params["directory"], "/tmp");

        // Several tool uses in one entry, and several entries, keep their order.
        let names = |json: String| -> Vec<String> {
            parse_kiro_tool_uses(&json).unwrap().into_iter().map(|c| c.name).collect()
        };
        assert_eq!(
            names(history(&[json!([
                {"id": "tool_1", "name": "readFile", "args": {"path": "a.txt"}},
                {"id": "tool_2", "name": "writeFile", "args": {"path": "b.txt", "content": "hello"}}
            ])])),
            ["readFile", "writeFile"]
        );
        assert_eq!(
            names(history(&[
                json!([{"id": "t1", "name": "tool1", "args": {}}]),
                json!([{"id": "t2", "name": "tool2", "args": {}}]),
            ])),
            ["tool1", "tool2"]
        );

        let calls = parse_kiro_tool_uses(&history(&[json!([
            {"id": "tool_null", "name": "noArgsCommand", "args": null}
        ])]))
        .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "noArgsCommand");
        assert!(calls[0].params.is_null());
    }

    #[test]
    fn test_parse_empty() {
        for json in [
            history(&[json!([])]),
            history(&[]),
            r#"{"history": [{"user": {}, "assistant": null}]}"#.to_string(),
        ] {
            assert!(parse_kiro_tool_uses(&json).unwrap().is_empty(), "{json}");
        }
    }

    #[test]
    fn test_parse_errors() {
        let err = parse_kiro_tool_uses("{ invalid json }").unwrap_err().to_string();
        assert!(err.contains("parse") || err.contains("JSON"), "{err}");
        assert!(parse_kiro_tool_uses("not valid json").is_err());
        // Valid JSON but wrong structure
        assert!(parse_kiro_tool_uses(r#"{"foo": "bar"}"#).is_err());
    }
}
