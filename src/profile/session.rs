//! Reading one Claude Code session log into the facts the profile measures.
//!
//! Facts per `tests/fixtures/claude-2.1.332/FACTS.md`:
//! - steering loads: `attachment.type == "instructions"` (startup, `files[]`) and
//!   `"nested_memory"` (lazy, after a file access);
//! - the skill listing: `attachment.type == "skill_listing"` (`names[]`);
//! - a skill invocation: an assistant `tool_use` named `Skill` (`input.skill`, bare or
//!   `plugin:name`); the injected body is the `isMeta` user line whose `sourceToolUseID`
//!   is that tool_use id (`"Base directory for this skill: <dir>\n\n<body>"`).
//!
//! Lines repeated with the same `uuid` are read once; tool_uses repeated with the same id
//! are read once. Subagent logs (`<session>/subagents/*.jsonl`) add tool calls and injected
//! skill bodies, never turn boundaries or steering loads.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::steering::cost::tokens;

/// `~/.claude/projects`, where Claude Code keeps session logs.
pub fn default_projects_dir() -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    let home = dirs::home_dir().context("could not determine the home directory")?;
    Ok(home.join(".claude").join("projects"))
}

/// Where a session came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The user's own Claude Code session in this repo (or one of its worktrees).
    User,
    /// A run aptitude made (ledger entry, or a matched aptitude temp workspace).
    Run,
    /// A session in another project that invoked one of this repo's skills (installed or
    /// symlinked); reduced to those invocations and the skill files they opened
    /// (`profile --installed`).
    Installed,
}

/// How a steering file entered context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoadHow {
    /// In the startup `instructions` attachment.
    Startup,
    /// In a lazy `nested_memory` attachment.
    Nested,
}

/// One steering file entering context.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadEvent {
    /// Absolute path as logged.
    pub path: String,
    /// `type` of the instructions entry (`Project`, `User`, `AutoMem`, ...), if given.
    pub mem_type: Option<String>,
    /// How it loaded.
    pub how: LoadHow,
    /// Estimated tokens of the loaded content.
    pub tokens: u32,
}

/// One tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// tool_use id.
    pub id: String,
    /// Timestamp (ISO 8601, sortable as a string).
    pub ts: String,
    /// Tool name.
    pub name: String,
    /// Tool input.
    pub input: Value,
    /// Made by a subagent.
    pub subagent: bool,
}

/// The facts of one session.
#[derive(Debug, Clone)]
pub struct Session {
    /// The main log file.
    pub path: PathBuf,
    /// Where it came from.
    pub origin: Origin,
    /// Repo-relative test path, for ledger runs.
    pub test_path: Option<PathBuf>,
    /// A ledger run whose steering was altered or that is not a plain test run
    /// (`without_context`, a variant, a trigger run): it does not count toward load-mode
    /// notes, which describe what the steering as written does.
    pub altered: bool,
    /// First `cwd` in the log.
    pub cwd: Option<String>,
    /// Steering loads, in log order.
    pub loads: Vec<LoadEvent>,
    /// Skill names in any `skill_listing` attachment.
    pub listed: BTreeSet<String>,
    /// Timestamps of genuine user prompts (turn starts), sorted.
    pub prompts: Vec<String>,
    /// Tool calls of the main session and its subagents, sorted by timestamp.
    pub calls: Vec<Call>,
    /// Estimated tokens of the injected skill body, by Skill tool_use id.
    pub injected: HashMap<String, u32>,
    /// The `Base directory for this skill:` value, by Skill tool_use id.
    pub base_dirs: HashMap<String, String>,
}

impl Session {
    /// The Skill invocations: `(index into calls, skill param)`.
    pub fn invocations(&self) -> Vec<(usize, String)> {
        self.calls
            .iter()
            .enumerate()
            .filter(|(_, c)| c.name == "Skill")
            .filter_map(|(i, c)| {
                c.input.get("skill").and_then(Value::as_str).map(|s| (i, s.trim_start_matches('/').to_string()))
            })
            .collect()
    }

    /// Indices of the calls in the turn of call `i`: after it, before the next user prompt.
    pub fn turn_after(&self, i: usize) -> std::ops::Range<usize> {
        let ts = &self.calls[i].ts;
        let end_ts = self.prompts.iter().find(|p| p.as_str() > ts.as_str());
        let end = match end_ts {
            Some(e) => self.calls.iter().position(|c| c.ts.as_str() >= e.as_str()).unwrap_or(self.calls.len()),
            None => self.calls.len(),
        };
        (i + 1)..end.max(i + 1)
    }
}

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

#[derive(Default)]
struct Acc {
    seen_uuid: HashSet<String>,
    seen_call: HashSet<String>,
}

fn scan_lines(text: &str, s: &mut Session, acc: &mut Acc, main: bool, cpt: f64) {
    for line in text.lines() {
        let Ok(o) = serde_json::from_str::<Value>(line) else { continue };
        if let Some(u) = o.get("uuid").and_then(Value::as_str) {
            if !acc.seen_uuid.insert(u.to_string()) {
                continue;
            }
        }
        if main && s.cwd.is_none() {
            s.cwd = o.get("cwd").and_then(Value::as_str).map(String::from);
        }
        let ts = o.get("timestamp").and_then(Value::as_str).unwrap_or("").to_string();
        match o.get("type").and_then(Value::as_str) {
            Some("attachment") => {
                let Some(a) = o.get("attachment") else { continue };
                match a.get("type").and_then(Value::as_str) {
                    Some("instructions") if main => {
                        for f in a.get("files").and_then(Value::as_array).into_iter().flatten() {
                            let Some(p) = f.get("path").and_then(Value::as_str) else { continue };
                            let content = f.get("content").and_then(Value::as_str).unwrap_or("");
                            s.loads.push(LoadEvent {
                                path: p.to_string(),
                                mem_type: f.get("type").and_then(Value::as_str).map(String::from),
                                how: LoadHow::Startup,
                                tokens: tokens(content, cpt),
                            });
                        }
                    }
                    Some("nested_memory") if main => {
                        let p = a
                            .get("path")
                            .or_else(|| a.pointer("/content/path"))
                            .and_then(Value::as_str);
                        let Some(p) = p else { continue };
                        let content = a
                            .pointer("/content/content")
                            .and_then(Value::as_str)
                            .or_else(|| a.get("content").and_then(Value::as_str))
                            .unwrap_or("");
                        s.loads.push(LoadEvent {
                            path: p.to_string(),
                            mem_type: a.pointer("/content/type").and_then(Value::as_str).map(String::from),
                            how: LoadHow::Nested,
                            tokens: tokens(content, cpt),
                        });
                    }
                    Some("skill_listing") => {
                        for n in a.get("names").and_then(Value::as_array).into_iter().flatten() {
                            if let Some(n) = n.as_str() {
                                s.listed.insert(n.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            Some("user") => {
                if let Some(src) = o.get("sourceToolUseID").and_then(Value::as_str) {
                    if o.get("isMeta").and_then(Value::as_bool) == Some(true) {
                        let t = o.pointer("/message/content").map(text_of).unwrap_or_default();
                        if let Some(rest) = t.strip_prefix("Base directory for this skill:") {
                            let dir = rest.lines().next().unwrap_or("").trim().to_string();
                            s.base_dirs.insert(src.to_string(), dir);
                        }
                        *s.injected.entry(src.to_string()).or_insert(0) += tokens(&t, cpt);
                        continue;
                    }
                }
                if main && is_prompt(&o) && !ts.is_empty() {
                    s.prompts.push(ts);
                }
            }
            Some("assistant") => {
                for part in o.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                    if part.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let id = part.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    if !id.is_empty() && !acc.seen_call.insert(id.clone()) {
                        continue;
                    }
                    s.calls.push(Call {
                        id,
                        ts: ts.clone(),
                        name: part.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                        input: part.get("input").cloned().unwrap_or(Value::Null),
                        subagent: !main,
                    });
                }
            }
            _ => {}
        }
    }
}

/// Parse a main session log text plus subagent log texts.
pub fn parse_texts(path: &Path, origin: Origin, main: &str, subagents: &[String], cpt: f64) -> Session {
    let mut s = Session {
        path: path.to_path_buf(),
        origin,
        test_path: None,
        cwd: None,
        loads: Vec::new(),
        listed: BTreeSet::new(),
        prompts: Vec::new(),
        calls: Vec::new(),
        injected: HashMap::new(),
        base_dirs: HashMap::new(),
        altered: false,
    };
    let mut acc = Acc::default();
    scan_lines(main, &mut s, &mut acc, true, cpt);
    for sub in subagents {
        scan_lines(sub, &mut s, &mut acc, false, cpt);
    }
    s.prompts.sort();
    // Stable: calls with equal timestamps keep log order (main before subagents).
    s.calls.sort_by(|a, b| a.ts.cmp(&b.ts));
    s
}

/// Read and parse a session log file and its `subagents/*.jsonl`.
pub fn parse_file(path: &Path, origin: Origin, cpt: f64) -> std::io::Result<Session> {
    let main = std::fs::read_to_string(path)?;
    let mut subs = Vec::new();
    let sub_dir = path.with_extension("").join("subagents");
    if let Ok(rd) = std::fs::read_dir(&sub_dir) {
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .collect();
        files.sort();
        for f in files {
            if let Ok(t) = std::fs::read_to_string(&f) {
                subs.push(t);
            }
        }
    }
    Ok(parse_texts(path, origin, &main, &subs, cpt))
}
