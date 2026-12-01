//! Claude Code agent adapter.
//!
//! This adapter integrates with Claude Code CLI (`claude --print`).

use anyhow::{Context, Result};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::parser::{
    merge_by_timestamp, parse_jsonl_file_with, AgentRef, ParseOptions, ToolCall,
};
use super::{Agent, ExecutionConfig, RawExecutionResult, ToolNameMapping};

/// Claude Code agent adapter.
pub struct ClaudeAdapter {
    mapping: ToolNameMapping,
}

impl ClaudeAdapter {
    pub fn new() -> Self {
        // Claude's tool names are already canonical — no mapping needed.
        // The ToolNameMapping fallback returns the original name unchanged.
        Self {
            mapping: ToolNameMapping::new(),
        }
    }
}

impl Default for ClaudeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Agent for ClaudeAdapter {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn execute(&self, prompt: &str, config: &ExecutionConfig) -> Result<RawExecutionResult> {
        let (mut cmd, locator) = build_claude_command(prompt, config)?;

        let output = cmd.output().context("Failed to execute claude command")?;

        // Capture stdout
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stdout = if stdout.is_empty() { None } else { Some(stdout) };

        // Find the session log by its exact ID; never guess.
        let session_log_path = locator
            .wait_for(SESSION_FILE_GRACE)
            .ok_or_else(|| locator.missing_error(&output.status, &output.stderr))?;

        Ok(RawExecutionResult {
            session_log_path: Some(session_log_path),
            stdout,
            agent_context: None,
            exit_code: output.status.code(),
        })
    }

    fn reports_outcomes(&self) -> bool {
        true
    }

    fn parse_session(&self, result: &RawExecutionResult) -> Result<Vec<ToolCall>> {
        let path = result
            .session_log_path
            .as_ref()
            .context("Claude requires session log path")?;
        parse_session_with_subagents(path, SUBAGENT_SETTLE_MAX)
    }

    fn tool_mapping(&self) -> &ToolNameMapping {
        &self.mapping
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn is_available(&self) -> bool {
        Command::new("claude")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn grade(&self, prompt: &str, model: Option<&str>) -> Result<String> {
        // Grade from an empty temp dir so the grader neither loads the caller's
        // CLAUDE.md nor sees its files, and never writes a session log.
        let grader_dir = tempfile::Builder::new()
            .prefix("aptitude-grader-")
            .tempdir()
            .context("Failed to create grader working directory")?;
        let mut cmd = build_grader_command(prompt, model, grader_dir.path());

        let output = cmd.output().context("Failed to execute claude command for grading")?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();

        if stdout.trim().is_empty() {
            anyhow::bail!("Grading agent returned empty response");
        }

        Ok(stdout)
    }

}

/// Build the `claude` command used for LLM grading.
///
/// `--no-session-persistence` keeps grader runs out of `~/.claude/projects`,
/// where they would otherwise be mistaken for real sessions of the repo.
fn build_grader_command(prompt: &str, model: Option<&str>, cwd: &Path) -> Command {
    let mut cmd = Command::new("claude");
    cmd.arg("--print")
        .arg("--no-session-persistence")
        .arg(prompt)
        .current_dir(cwd)
        .stdin(Stdio::null());

    if let Some(m) = model {
        cmd.arg("--model").arg(m);
    }
    cmd
}

// =========================================================================
// Session parsing with subagents
// =========================================================================

/// Longest time to wait for background subagent transcripts to stop growing.
pub(crate) const SUBAGENT_SETTLE_MAX: Duration = Duration::from_secs(3);

/// Interval between subagent-file size checks.
const SUBAGENT_POLL: Duration = Duration::from_millis(250);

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
struct SubagentFile {
    id: String,
    jsonl: PathBuf,
    meta: Option<SubagentMeta>,
}

/// `<dir>/<sessionId>.jsonl` -> `<dir>/<sessionId>/subagents`.
pub(crate) fn subagents_dir(session_log: &Path) -> PathBuf {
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
///
/// Background subagents can keep writing after `claude` exits.
fn wait_for_subagents(dir: &Path, max: Duration) -> Vec<SubagentFile> {
    let deadline = Instant::now() + max;
    let mut last_sizes: Option<Vec<(String, u64)>> = None;
    loop {
        let files = list_subagents(dir);
        if files
            .iter()
            .all(|f| f.meta.as_ref().is_some_and(SubagentMeta::is_settled))
        {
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

/// Parse a Claude session log plus all of its subagent transcripts.
///
/// - The main file is parsed with sidechain lines skipped; each
///   `<session>/subagents/agent-<id>.jsonl` is parsed in full.
/// - When there is no `subagents/` directory (logs written before 2.1.332,
///   which interleave subagent traffic into the main file), the main file's
///   `isSidechain: true` lines are kept as subagent calls tagged
///   `AgentRef { agent_type: "unknown", id: <agentId or "">, depth: 1 }`.
///   With the directory present they are skipped, to avoid double counting.
/// - Outcomes are joined within each file.
/// - Subagent calls are tagged `AgentRef { agent_type, id, depth }` from the
///   meta file (`agentType`, default `"unknown"`; `spawnDepth`, default 1).
/// - All calls are merged by timestamp; ties keep main-file order first,
///   then subagents by (depth, id), then file order.
/// - Waits at most `settle` for background subagent files to stop growing.
pub(crate) fn parse_session_with_subagents(
    session_log: &Path,
    settle: Duration,
) -> Result<Vec<ToolCall>> {
    let dir = subagents_dir(session_log);
    let mut subagents = wait_for_subagents(&dir, settle);
    let main_opts = if dir.is_dir() {
        ParseOptions::main_session()
    } else {
        ParseOptions::legacy_main_session()
    };
    let main = parse_jsonl_file_with(session_log, main_opts)?;
    subagents.sort_by_key(|f| {
        let depth = f.meta.as_ref().and_then(|m| m.spawn_depth).unwrap_or(1);
        (depth, f.id.clone())
    });

    let mut groups = vec![main];
    for sub in subagents {
        let meta = sub.meta.unwrap_or_default();
        let agent = AgentRef {
            agent_type: meta.agent_type.unwrap_or_else(|| "unknown".to_string()),
            id: sub.id,
            depth: meta.spawn_depth.unwrap_or(1),
        };
        let mut calls = parse_jsonl_file_with(&sub.jsonl, ParseOptions::subagent())
            .with_context(|| format!("Failed to parse subagent log {}", sub.jsonl.display()))?;
        for call in &mut calls {
            call.agent = Some(agent.clone());
        }
        groups.push(calls);
    }

    Ok(merge_by_timestamp(groups))
}

/// How long to keep polling for the session file after Claude exits.
pub(crate) const SESSION_FILE_GRACE: Duration = Duration::from_millis(1500);

/// Get the Claude projects directory (`~/.claude/projects`).
///
/// The directory may not exist yet (e.g. Claude has never run); the session
/// locator handles that by reporting a missing session after the run.
pub(crate) fn get_claude_projects_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Could not find home directory")?;
    Ok(home.join(".claude").join("projects"))
}

/// Resolve the working directory Claude will run in, as Claude sees it.
fn resolve_workdir(working_dir: &Option<PathBuf>) -> Result<PathBuf> {
    match working_dir {
        Some(dir) => dir
            .canonicalize()
            .context("Failed to canonicalize working directory"),
        None => std::env::current_dir().context("Failed to get current directory"),
    }
}

/// Encode a working directory the way Claude Code names its project directories:
/// every character that is not ASCII alphanumeric becomes `-`.
/// E.g. `/Users/foo/my_app.v2` becomes `-Users-foo-my-app-v2`.
pub(crate) fn encode_project_dir_name(workdir: &Path) -> String {
    workdir
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Determine the session ID for a run from the caller's extra args.
///
/// Returns `(session_id, args_to_append)`: if `extra_args` already contains
/// `--session-id <id>` (or `--session-id=<id>`) that ID is used and nothing is
/// appended; otherwise a fresh UUID v4 is generated and `--session-id <uuid>`
/// is returned for appending. Resume/continue modes are rejected because the
/// resulting session cannot be attributed reliably to this run.
pub(crate) fn resolve_session_id(extra_args: &[String]) -> Result<(String, Vec<String>)> {
    let mut existing: Option<String> = None;
    let mut iter = extra_args.iter();
    while let Some(arg) = iter.next() {
        let a = arg.as_str();
        if matches!(a, "--resume" | "-r" | "--continue" | "-c")
            || a.starts_with("--resume=")
            || a.starts_with("--continue=")
        {
            anyhow::bail!(
                "`{}` is not supported: aptitude must start a new Claude session so it \
                 can attribute the session log to this run (use --session-id instead)",
                a
            );
        }
        if a == "--session-id" {
            let id = iter
                .next()
                .context("`--session-id` in extra args requires a value")?;
            existing = Some(id.clone());
        } else if let Some(id) = a.strip_prefix("--session-id=") {
            existing = Some(id.to_string());
        }
    }

    match existing {
        Some(id) if id.is_empty() => anyhow::bail!("`--session-id` value must not be empty"),
        Some(id) => Ok((id, Vec::new())),
        None => {
            let id = uuid::Uuid::new_v4().to_string();
            Ok((id.clone(), vec!["--session-id".to_string(), id]))
        }
    }
}

/// Build the `claude --print` command for a run, pinned to a known session ID.
///
/// Shared by the blocking adapter and the streaming orchestrator.
pub(crate) fn build_claude_command(
    prompt: &str,
    config: &ExecutionConfig,
) -> Result<(Command, SessionLocator)> {
    let extra_args = config.all_extra_args();
    let (session_id, session_args) = resolve_session_id(&extra_args)?;
    let locator = SessionLocator {
        projects_dir: get_claude_projects_dir()?,
        workdir: resolve_workdir(&config.working_dir)?,
        session_id,
    };

    let mut cmd = Command::new("claude");
    cmd.arg("--print").arg(prompt).stdin(Stdio::null());
    if let Some(dir) = &config.working_dir {
        cmd.current_dir(dir);
    }
    cmd.args(claude_option_args(&config.options))
        .args(mcp_isolation_args(&config.options, &locator.workdir, &extra_args))
        .args(&extra_args)
        .args(&session_args)
        .envs(config.env.iter().map(|(k, v)| (k, v)));

    Ok((cmd, locator))
}

/// `claude --version` (e.g. `2.1.333 (Claude Code)`), read once per process; `None` when
/// `claude` does not run.
pub fn claude_version() -> Option<String> {
    static VERSION: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VERSION
        .get_or_init(|| {
            let out = Command::new("claude").arg("--version").stdin(Stdio::null()).output().ok()?;
            let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (out.status.success() && !v.is_empty()).then_some(v)
        })
        .clone()
}

/// The flags that keep the user's own MCP servers out of a run (see
/// [`AgentOptions::isolate_mcp`](super::AgentOptions::isolate_mcp)).
///
/// Verified live on Claude Code 2.1.333 (FACTS.md): under `--setting-sources project` the
/// account's claude.ai connectors still load; `--strict-mcp-config` drops them, and also the
/// project's `.mcp.json`, which `--mcp-config <file>` puts back.
pub(crate) fn mcp_isolation_args(
    options: &super::AgentOptions,
    workdir: &Path,
    extra_args: &[String],
) -> Vec<String> {
    if !options.isolate_mcp || extra_args.iter().any(|a| a == "--strict-mcp-config") {
        return Vec::new();
    }
    let mut args = vec!["--strict-mcp-config".to_string()];
    let project = workdir.join(".mcp.json");
    if project.is_file() {
        args.push("--mcp-config".to_string());
        args.push(project.to_string_lossy().into_owned());
    }
    args
}

/// Map [`AgentOptions`](super::AgentOptions) (minus `extra_args`) onto Claude CLI flags.
///
/// Tool lists are passed as one comma-joined value after a single flag, which
/// `claude` accepts for its variadic `--allowedTools` / `--disallowedTools`.
pub(crate) fn claude_option_args(options: &super::AgentOptions) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(mode) = &options.permission_mode {
        args.push("--permission-mode".to_string());
        args.push(mode.clone());
    }
    if !options.allowed_tools.is_empty() {
        args.push("--allowedTools".to_string());
        args.push(options.allowed_tools.join(","));
    }
    if !options.disallowed_tools.is_empty() {
        args.push("--disallowedTools".to_string());
        args.push(options.disallowed_tools.join(","));
    }
    if let Some(model) = &options.model {
        args.push("--model".to_string());
        args.push(model.clone());
    }
    args
}

/// Locates the session log for one specific Claude session ID.
#[derive(Debug, Clone)]
pub(crate) struct SessionLocator {
    pub projects_dir: PathBuf,
    pub workdir: PathBuf,
    pub session_id: String,
}

impl SessionLocator {
    /// Look for `<session_id>.jsonl`, never any other file.
    pub fn locate(&self) -> Option<PathBuf> {
        locate_session_log(&self.projects_dir, &self.workdir, &self.session_id)
    }

    /// Poll for the session file for up to `grace`.
    pub fn wait_for(&self, grace: Duration) -> Option<PathBuf> {
        let deadline = Instant::now() + grace;
        loop {
            if let Some(path) = self.locate() {
                return Some(path);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Error for a run whose session file never appeared.
    pub fn missing_error(&self, status: &ExitStatus, stderr: &[u8]) -> anyhow::Error {
        let status = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "terminated by signal".to_string());
        let stderr = String::from_utf8_lossy(stderr);
        let stderr = stderr.trim();
        let excerpt: String = if stderr.is_empty() {
            "<no stderr>".to_string()
        } else {
            let tail: Vec<char> = stderr.chars().rev().take(500).collect();
            tail.into_iter().rev().collect()
        };
        anyhow::anyhow!(
            "Claude exited without writing session {} (exit status {}): {}",
            self.session_id,
            status,
            excerpt
        )
    }
}

/// Find the session log `<session_id>.jsonl` under `projects_dir`.
///
/// Checks `<projects_dir>/<encoded workdir>/<id>.jsonl` first, then scans each
/// project directory one level deep for `<id>.jsonl`. Subagent logs (which live
/// under `<project>/<session>/subagents/`) are never considered.
pub(crate) fn locate_session_log(
    projects_dir: &Path,
    workdir: &Path,
    session_id: &str,
) -> Option<PathBuf> {
    let file_name = format!("{}.jsonl", session_id);

    let direct = projects_dir
        .join(encode_project_dir_name(workdir))
        .join(&file_name);
    if direct.is_file() {
        return Some(direct);
    }

    std::fs::read_dir(projects_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path().join(&file_name))
        .find(|p| p.is_file() && !p.to_string_lossy().contains("/subagents/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const ID: &str = "0b7c1f4e-2d5a-4c8e-9f1a-3b6d8e2c4a10";

    #[test]
    fn grader_command_does_not_persist_and_runs_in_given_dir() {
        let dir = TempDir::new().unwrap();
        let cmd = build_grader_command("grade this", Some("haiku"), dir.path());
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            ["--print", "--no-session-persistence", "grade this", "--model", "haiku"]
        );
        assert_eq!(cmd.get_current_dir(), Some(dir.path()));
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn command_args(config: &ExecutionConfig) -> Vec<String> {
        let (cmd, _) = build_claude_command("hi", config).unwrap();
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn env_reaches_the_command() {
        let config = ExecutionConfig::new().with_env([("CLAUDE_CODE_PROMPT_CACHE_TTL".to_string(), "5m".to_string())]);
        let (cmd, _) = build_claude_command("hi", &config).unwrap();
        let env: Vec<_> = cmd.get_envs().map(|(k, v)| (k.to_owned(), v.map(|v| v.to_owned()))).collect();
        assert_eq!(env, [("CLAUDE_CODE_PROMPT_CACHE_TTL".into(), Some("5m".into()))]);
    }

    #[test]
    fn options_map_to_permission_mode_flag() {
        let config = ExecutionConfig::new().with_permission_mode("acceptEdits");
        let a = command_args(&config);
        assert_eq!(&a[..4], &args(&["--print", "hi", "--permission-mode", "acceptEdits"]));
    }

    #[test]
    fn options_map_to_allowed_tools_flag() {
        let config = ExecutionConfig::new().with_allowed_tools(["Bash(make *)", "Edit"]);
        let a = command_args(&config);
        assert_eq!(&a[2..4], &args(&["--allowedTools", "Bash(make *),Edit"]));
    }

    #[test]
    fn options_map_to_disallowed_tools_flag() {
        let config = ExecutionConfig::new().with_disallowed_tools(["WebFetch"]);
        let a = command_args(&config);
        assert_eq!(&a[2..4], &args(&["--disallowedTools", "WebFetch"]));
    }

    #[test]
    fn options_map_to_model_flag() {
        let config = ExecutionConfig::new().with_model("opus");
        let a = command_args(&config);
        assert_eq!(&a[2..4], &args(&["--model", "opus"]));
    }

    #[test]
    fn empty_options_add_no_flags() {
        let a = command_args(&ExecutionConfig::new());
        assert_eq!(a.len(), 4);
        assert_eq!(&a[..3], &args(&["--print", "hi", "--session-id"]));
    }

    #[test]
    fn options_extra_args_appended_and_session_id_respected() {
        let mut config = ExecutionConfig::new()
            .with_model("opus")
            .with_args(["--setting-sources", "project", "--session-id", ID]);
        config.extra_args = args(&["--verbose"]);
        let a = command_args(&config);
        assert_eq!(
            a,
            args(&[
                "--print", "hi", "--model", "opus", "--verbose", "--setting-sources",
                "project", "--session-id", ID,
            ])
        );
        // A --resume in options.extra_args is still rejected.
        let bad = ExecutionConfig::new().with_args(["--resume"]);
        assert!(build_claude_command("hi", &bad).is_err());
    }

    #[test]
    fn mcp_isolation_adds_strict_flag_and_keeps_project_servers() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = ExecutionConfig::new().with_working_dir(dir.path().to_path_buf());
        // Off by default at the adapter level (fluent API, `log`).
        assert!(!command_args(&config).iter().any(|a| a.contains("mcp")));

        config.options.isolate_mcp = true;
        let a = command_args(&config);
        assert!(a.contains(&"--strict-mcp-config".to_string()), "{a:?}");
        assert!(!a.contains(&"--mcp-config".to_string()), "{a:?}");

        std::fs::write(dir.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        let a = command_args(&config);
        let i = a.iter().position(|x| x == "--mcp-config").expect("project config passed");
        assert!(a[i + 1].ends_with(".mcp.json"), "{a:?}");

        // A user who passes --strict-mcp-config themselves gets no duplicate.
        config.options.extra_args = args(&["--strict-mcp-config"]);
        let a = command_args(&config);
        assert_eq!(a.iter().filter(|x| *x == "--strict-mcp-config").count(), 1, "{a:?}");
    }

    #[test]
    fn encode_replaces_all_non_alphanumerics() {
        assert_eq!(
            encode_project_dir_name(Path::new("/Users/foo/my_app.v2/a-b c")),
            "-Users-foo-my-app-v2-a-b-c"
        );
    }

    #[test]
    fn found_when_project_dir_did_not_exist_before_run() {
        let projects = TempDir::new().unwrap();
        let workdir = Path::new("/tmp/fresh/workdir");
        assert!(locate_session_log(projects.path(), workdir, ID).is_none());

        // Claude creates the project dir and session file during the run.
        let proj = projects.path().join(encode_project_dir_name(workdir));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join(format!("{}.jsonl", ID)), "{}\n").unwrap();

        assert_eq!(
            locate_session_log(projects.path(), workdir, ID),
            Some(proj.join(format!("{}.jsonl", ID)))
        );
    }

    #[test]
    fn newer_decoys_are_ignored() {
        let projects = TempDir::new().unwrap();
        let workdir = Path::new("/w/proj");
        let proj = projects.path().join(encode_project_dir_name(workdir));
        let other = projects.path().join("-some-other-project");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let target = proj.join(format!("{}.jsonl", ID));
        std::fs::write(&target, "{}\n").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        // Newer, unrelated logs in the same project and in another project.
        std::fs::write(proj.join("decoy-same.jsonl"), "{}\n").unwrap();
        std::fs::write(other.join("decoy-other.jsonl"), "{}\n").unwrap();

        assert_eq!(locate_session_log(projects.path(), workdir, ID), Some(target));
    }

    #[test]
    fn found_with_full_encoding_for_underscore_and_dot() {
        let projects = TempDir::new().unwrap();
        let workdir = Path::new("/Users/me/my_project.v2");
        let proj = projects.path().join("-Users-me-my-project-v2");
        std::fs::create_dir_all(&proj).unwrap();
        let target = proj.join(format!("{}.jsonl", ID));
        std::fs::write(&target, "{}\n").unwrap();

        assert_eq!(locate_session_log(projects.path(), workdir, ID), Some(target));
    }

    #[test]
    fn found_by_scan_when_dir_name_differs() {
        let projects = TempDir::new().unwrap();
        let proj = projects.path().join("-unexpected-name");
        std::fs::create_dir_all(&proj).unwrap();
        let target = proj.join(format!("{}.jsonl", ID));
        std::fs::write(&target, "{}\n").unwrap();

        assert_eq!(
            locate_session_log(projects.path(), Path::new("/w/x"), ID),
            Some(target)
        );
    }

    #[test]
    fn subagent_logs_are_ignored() {
        let projects = TempDir::new().unwrap();
        let sub = projects.path().join("-w-x").join("parent").join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(format!("{}.jsonl", ID)), "{}\n").unwrap();

        assert!(locate_session_log(projects.path(), Path::new("/w/x"), ID).is_none());
    }

    #[test]
    fn missing_file_is_an_error_not_a_fallback() {
        let projects = TempDir::new().unwrap();
        let workdir = Path::new("/w/proj");
        let proj = projects.path().join(encode_project_dir_name(workdir));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("previous-run.jsonl"), "{}\n").unwrap();

        let locator = SessionLocator {
            projects_dir: projects.path().to_path_buf(),
            workdir: workdir.to_path_buf(),
            session_id: ID.to_string(),
        };
        assert!(locator.wait_for(Duration::from_millis(200)).is_none());

        let status = Command::new("sh").arg("-c").arg("exit 3").status().unwrap();
        let msg = locator.missing_error(&status, b"boom").to_string();
        assert!(msg.contains(ID), "{msg}");
        assert!(msg.contains("exit status 3"), "{msg}");
        assert!(msg.contains("boom"), "{msg}");
    }

    #[test]
    fn generates_session_id_when_absent() {
        let (id, extra) = resolve_session_id(&args(&["--model", "sonnet"])).unwrap();
        assert!(uuid::Uuid::parse_str(&id).is_ok());
        assert_eq!(extra, args(&["--session-id", &id]));

        let (id2, _) = resolve_session_id(&[]).unwrap();
        assert_ne!(id, id2);
    }

    #[test]
    fn uses_existing_session_id() {
        let (id, extra) = resolve_session_id(&args(&["--session-id", ID])).unwrap();
        assert_eq!(id, ID);
        assert!(extra.is_empty());

        let (id, extra) =
            resolve_session_id(&args(&[&format!("--session-id={}", ID)])).unwrap();
        assert_eq!(id, ID);
        assert!(extra.is_empty());

        assert!(resolve_session_id(&args(&["--session-id"])).is_err());
    }

    fn fixture(rel: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/claude-2.1.332")
            .join(rel)
    }

    const SUB_SESSION: &str = "subagents/22222222-0000-4000-8000-000000000002.jsonl";

    #[test]
    fn subagents_are_tagged_merged_and_joined() {
        use crate::parser::ToolOutcome;
        let calls =
            parse_session_with_subagents(&fixture(SUB_SESSION), SUBAGENT_SETTLE_MAX).unwrap();
        let view: Vec<(&str, Option<&str>, Option<u32>)> = calls
            .iter()
            .map(|c| {
                (
                    c.id.as_deref().unwrap(),
                    c.agent.as_ref().map(|a| a.id.as_str()),
                    c.agent.as_ref().map(|a| a.depth),
                )
            })
            .collect();
        assert_eq!(
            view,
            [
                ("toolu_main_agent", None, None),
                // Same timestamp as the main Agent call: main stays first.
                ("toolu_a1_glob", Some("a1000000000000001"), Some(1)),
                ("toolu_a1_read", Some("a1000000000000001"), Some(1)),
                ("toolu_a1_agent", Some("a1000000000000001"), Some(1)),
                // Depth 2, meta has parentAgentId.
                ("toolu_a2_grep", Some("a2000000000000002"), Some(2)),
                ("toolu_main_bash", None, None),
                // Meta has no toolUseId and no spawnDepth: depth defaults to 1.
                ("toolu_a3_bash", Some("a3000000000000003"), Some(1)),
            ]
        );

        let by_id = |id: &str| calls.iter().find(|c| c.id.as_deref() == Some(id)).unwrap();
        assert_eq!(by_id("toolu_a1_glob").agent.as_ref().unwrap().agent_type, "pg-lock-auditor");
        assert_eq!(by_id("toolu_a2_grep").agent.as_ref().unwrap().agent_type, "general-purpose");
        // Outcomes are joined inside each subagent file.
        assert_eq!(by_id("toolu_main_agent").outcome, Some(ToolOutcome::Success));
        assert_eq!(by_id("toolu_a1_read").outcome, Some(ToolOutcome::Denied));
        assert_eq!(by_id("toolu_a2_grep").outcome, Some(ToolOutcome::Error));
        assert_eq!(by_id("toolu_a3_bash").outcome, None);
    }

    #[test]
    fn adapter_parse_session_includes_subagents() {
        let raw = RawExecutionResult {
            session_log_path: Some(fixture(SUB_SESSION)),
            stdout: None,
            agent_context: None,
            exit_code: None,
        };
        let calls = ClaudeAdapter::new().parse_session(&raw).unwrap();
        assert_eq!(calls.len(), 7);
        assert_eq!(calls.iter().filter(|c| c.agent.is_none()).count(), 2);
    }

    #[test]
    fn no_subagents_dir_is_fine() {
        let calls = parse_session_with_subagents(
            &fixture("outcomes/11111111-0000-4000-8000-000000000001.jsonl"),
            SUBAGENT_SETTLE_MAX,
        )
        .unwrap();
        // 6 main calls plus the interleaved sidechain call, which (with no
        // subagents/ dir) is kept as an untyped subagent call.
        assert_eq!(calls.len(), 7);
        assert_eq!(calls.iter().filter(|c| c.agent.is_some()).count(), 1);
    }

    fn tool_line(id: &str, ts: &str) -> String {
        format!(
            r#"{{"type":"assistant","isSidechain":true,"timestamp":"{ts}","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"Read","input":{{}}}}]}}}}"#
        ) + "\n"
    }

    #[test]
    fn legacy_sidechain_lines_without_subagents_dir_are_subagent_calls() {
        let dir = TempDir::new().unwrap();
        let session = dir.path().join("s.jsonl");
        let main_line = r#"{"type":"assistant","timestamp":"2026-01-01T00:00:00.000Z","message":{"content":[{"type":"tool_use","id":"m","name":"Read","input":{}}]}}"#;
        std::fs::write(&session, format!("{main_line}\n{}", tool_line("side", "2026-01-01T00:00:01.000Z"))).unwrap();

        let calls = parse_session_with_subagents(&session, SUBAGENT_SETTLE_MAX).unwrap();
        assert_eq!(calls.len(), 2, "sidechain call must not be dropped");
        assert!(calls[0].agent.is_none());
        let a = calls[1].agent.as_ref().unwrap();
        assert_eq!((a.agent_type.as_str(), a.id.as_str(), a.depth), ("unknown", "", 1));

        // With a subagents/ dir, interleaved lines are skipped (no double count).
        std::fs::create_dir_all(dir.path().join("s").join("subagents")).unwrap();
        let calls = parse_session_with_subagents(&session, SUBAGENT_SETTLE_MAX).unwrap();
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn waits_for_growing_background_subagent() {
        use std::io::Write;
        let dir = TempDir::new().unwrap();
        let session = dir.path().join("s.jsonl");
        std::fs::write(&session, "").unwrap();
        let sub = dir.path().join("s").join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            sub.join("agent-b1.meta.json"),
            r#"{"agentType":"general-purpose","spawnDepth":1,"requestShape":"background"}"#,
        )
        .unwrap();
        let log = sub.join("agent-b1.jsonl");
        std::fs::write(&log, tool_line("first", "2026-01-01T00:00:01.000Z")).unwrap();

        let writer = {
            let log = log.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
                f.write_all(tool_line("second", "2026-01-01T00:00:02.000Z").as_bytes())
                    .unwrap();
            })
        };
        let start = Instant::now();
        let calls = parse_session_with_subagents(&session, SUBAGENT_SETTLE_MAX).unwrap();
        writer.join().unwrap();
        assert!(start.elapsed() < SUBAGENT_SETTLE_MAX + Duration::from_millis(500));
        let ids: Vec<_> = calls.iter().map(|c| c.id.clone().unwrap()).collect();
        assert_eq!(ids, ["first", "second"]);
        assert_eq!(calls[0].agent.as_ref().unwrap().id, "b1");
    }

    #[test]
    fn settled_metas_skip_polling() {
        let start = Instant::now();
        let files = wait_for_subagents(&subagents_dir(&fixture(SUB_SESSION)), Duration::from_secs(10));
        assert_eq!(files.len(), 3);
        assert!(start.elapsed() < SUBAGENT_POLL, "all metas are finished");
    }

    #[test]
    fn rejects_resume_and_continue() {
        for flag in [&["--resume"][..], &["-r", ID], &["--resume", ID], &["--continue"], &["-c"]] {
            let err = resolve_session_id(&args(flag)).unwrap_err().to_string();
            assert!(err.contains("not supported"), "{flag:?}: {err}");
        }
    }
}
