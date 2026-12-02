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
//! - a tool call's outcome: the joined `tool_result` (`is_error`, or a denial marked by
//!   `permissionDecision.decision == "reject"` / `toolDenialKind` on the result line, as in
//!   `crate::parser`); who decided it, from the same line's `permissionDecision.source` /
//!   `grantScope` ([`DecidedBy`]); for a failed call, the first line of the result text;
//! - API calls: assistant lines, one per `message.id` (one response spans several lines);
//! - compaction: a `system` line with `subtype == "compact_boundary"` (else, in older logs,
//!   an `isCompactSummary` user line).
//!
//! Lines repeated with the same `uuid` are read once; tool_uses repeated with the same id
//! are read once. Subagent logs (`<session>/subagents/*.jsonl`) add tool calls and injected
//! skill bodies, never turn boundaries or steering loads.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::parser::{DecidedBy, ToolOutcome};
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
    /// Timestamp of the attachment line.
    pub ts: String,
    /// [`text_hash`] of the loaded content (compared with the working tree's file).
    pub hash: u64,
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
    /// How it resolved, from the joined tool_result (`None`: no result in the log).
    pub outcome: Option<ToolOutcome>,
    /// Who allowed or refused it (`permissionDecision` on the result line).
    pub decided_by: Option<DecidedBy>,
    /// For a denied or errored call: the first line of the result text (Claude Code's
    /// denial message, or the error), at most 160 characters.
    pub reason: Option<String>,
    /// For a `Grep` with `output_mode: content`: the `(absolute path, 1-based line)` of each
    /// match line in the result (`path:line:` forms, or `line:` when `path` is one file).
    /// Paths and numbers only; the matched text is never kept.
    pub grep_hits: Vec<(String, u32)>,
    /// For a successful `Read` of a markdown file: `(first line, hash)` of the text it
    /// returned (in [`Session::texts`]), line-number prefixes stripped.
    pub read_text: Option<(u32, u64)>,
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
    /// [`text_hash`] of the injected SKILL.md body ([`injected_body`]), by Skill tool_use id.
    pub injected_hash: HashMap<String, u64>,
    /// Timestamps of the main session's API calls (assistant messages, deduplicated by
    /// `message.id`, first line's timestamp), sorted. Subagent API calls are not included.
    pub api_calls: Vec<String>,
    /// Timestamps of the main session's compactions, sorted.
    pub compactions: Vec<String>,
    /// The ledger arm, for ledger runs: `as_is` | `without_context` | `variant` | `trigger`.
    pub arm: Option<String>,
    /// The ledger model, for ledger runs.
    pub model: Option<String>,
    /// The ledger steering hash, for ledger runs.
    pub steering_hash: Option<String>,
    /// Steering text the session saw, by [`text_hash`]: the content of each load, each
    /// injected SKILL.md body, each markdown `Read` result. What maps its line numbers onto
    /// the working tree's ([`super::versions`]).
    pub texts: HashMap<u64, String>,
}

impl Session {
    /// The earliest timestamp in the log (loads, prompts, calls, API calls), if any.
    pub fn start(&self) -> Option<&str> {
        let firsts = [
            self.loads.iter().map(|l| l.ts.as_str()).filter(|t| !t.is_empty()).min(),
            self.prompts.first().map(String::as_str),
            self.calls.iter().map(|c| c.ts.as_str()).filter(|t| !t.is_empty()).min(),
            self.api_calls.first().map(String::as_str),
        ];
        firsts.into_iter().flatten().min()
    }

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

/// A SKILL.md file's body as Claude Code injects it: without the frontmatter, trimmed.
pub fn skill_body(file: &str) -> &str {
    let t = file.trim_start_matches('\u{feff}');
    if let Some(rest) = t.strip_prefix("---\n").or_else(|| t.strip_prefix("---\r\n")) {
        if let Some(end) = rest.find("\n---") {
            let after = &rest[end + 4..];
            return after.split_once('\n').map_or("", |(_, b)| b).trim();
        }
    }
    t.trim()
}

/// The body of an injected skill line (`Base directory for this skill: <dir>\n\n<body>`,
/// optionally followed by `\n\nARGUMENTS: <args>`), trimmed.
pub fn injected_body(text: &str) -> &str {
    let body = text.split_once('\n').map_or("", |(_, b)| b);
    let body = body.rfind("\n\nARGUMENTS: ").map_or(body, |i| &body[..i]);
    body.trim()
}

/// The first informative line of a failed call's result text: Claude Code's denial message,
/// or the first error line (an `Exit code N` line is skipped when more follows).
fn reason_of(text: &str) -> Option<String> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let line = if first.starts_with("Exit code ") { lines.next().unwrap_or(first) } else { first };
    let line = line.trim_start_matches("Error: ");
    Some(if line.chars().count() > 160 { format!("{}…", line.chars().take(159).collect::<String>()) } else { line.to_string() })
}

#[derive(Default)]
struct Acc {
    seen_uuid: HashSet<String>,
    seen_call: HashSet<String>,
    seen_msg: HashSet<String>,
    /// Grep calls in content mode: id → (search path, cwd of the log).
    grep: HashMap<String, (Option<String>, Option<String>)>,
    outcomes: HashMap<String, ToolOutcome>,
    decisions: HashMap<String, DecidedBy>,
    reasons: HashMap<String, String>,
    hits: HashMap<String, Vec<(String, u32)>>,
    summaries: Vec<String>,
    /// Read calls of markdown files: id → file_path.
    reads: HashMap<String, String>,
    /// Read results: id → (first line, text hash).
    read_texts: HashMap<String, (u32, u64)>,
}

/// Largest Read result kept as text.
const MAX_READ_TEXT: usize = 256 * 1024;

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

/// `(tool_use_id, outcome, result text)` for each tool_result on a user line. The denial
/// markers and the permission decision are line-level (see `crate::parser`).
fn tool_results(o: &Value) -> Vec<(String, ToolOutcome, String)> {
    let Some(blocks) = o.pointer("/message/content").and_then(Value::as_array) else { return Vec::new() };
    let denied = o.pointer("/permissionDecision/decision").and_then(Value::as_str) == Some("reject")
        || o.get("toolDenialKind").is_some_and(|v| !v.is_null());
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
            let text = b.get("content").map(text_of).unwrap_or_default();
            Some((id, outcome, text))
        })
        .collect()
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
            Some("system") if main => {
                if o.get("subtype").and_then(Value::as_str) == Some("compact_boundary") && !ts.is_empty() {
                    s.compactions.push(ts);
                }
            }
            Some("attachment") => {
                let Some(a) = o.get("attachment") else { continue };
                match a.get("type").and_then(Value::as_str) {
                    Some("instructions") if main => {
                        for f in a.get("files").and_then(Value::as_array).into_iter().flatten() {
                            let Some(p) = f.get("path").and_then(Value::as_str) else { continue };
                            let content = f.get("content").and_then(Value::as_str).unwrap_or("");
                            if !content.is_empty() {
                                s.texts.entry(text_hash(content)).or_insert_with(|| content.to_string());
                            }
                            s.loads.push(LoadEvent {
                                path: p.to_string(),
                                mem_type: f.get("type").and_then(Value::as_str).map(String::from),
                                how: LoadHow::Startup,
                                tokens: tokens(content, cpt),
                                ts: ts.clone(),
                                hash: text_hash(content),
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
                        if !content.is_empty() {
                            s.texts.entry(text_hash(content)).or_insert_with(|| content.to_string());
                        }
                        s.loads.push(LoadEvent {
                            path: p.to_string(),
                            mem_type: a.pointer("/content/type").and_then(Value::as_str).map(String::from),
                            how: LoadHow::Nested,
                            tokens: tokens(content, cpt),
                            ts: ts.clone(),
                            hash: text_hash(content),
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
                let decided = DecidedBy::of_line(&o);
                for (id, outcome, text) in tool_results(&o) {
                    acc.outcomes.entry(id.clone()).or_insert(outcome);
                    if let Some(d) = decided {
                        acc.decisions.entry(id.clone()).or_insert(d);
                    }
                    if outcome != ToolOutcome::Success && !acc.reasons.contains_key(&id) {
                        if let Some(r) = reason_of(&text) {
                            acc.reasons.insert(id.clone(), r);
                        }
                    }
                    if let Some(path) = acc.reads.get(&id) {
                        if outcome == ToolOutcome::Success && !acc.read_texts.contains_key(&id) && text.len() <= MAX_READ_TEXT {
                            if let Some((start, t)) = read_result(&o, &text, path) {
                                let h = text_hash(&t);
                                s.texts.entry(h).or_insert(t);
                                acc.read_texts.insert(id.clone(), (start, h));
                            }
                        }
                    }
                    if let Some((path, cwd)) = acc.grep.get(&id) {
                        if outcome == ToolOutcome::Success && !acc.hits.contains_key(&id) {
                            let h = grep_hits(&text, path.as_deref(), cwd.as_deref());
                            acc.hits.insert(id, h);
                        }
                    }
                }
                if main && o.get("isCompactSummary").and_then(Value::as_bool) == Some(true) && !ts.is_empty() {
                    acc.summaries.push(ts.clone());
                }
                if let Some(src) = o.get("sourceToolUseID").and_then(Value::as_str) {
                    if o.get("isMeta").and_then(Value::as_bool) == Some(true) {
                        let t = o.pointer("/message/content").map(text_of).unwrap_or_default();
                        if let Some(rest) = t.strip_prefix("Base directory for this skill:") {
                            let dir = rest.lines().next().unwrap_or("").trim().to_string();
                            s.base_dirs.insert(src.to_string(), dir);
                            let body = injected_body(&t);
                            let h = text_hash(body);
                            s.injected_hash.insert(src.to_string(), h);
                            s.texts.entry(h).or_insert_with(|| body.to_string());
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
                if main {
                    if let Some(mid) = o.pointer("/message/id").and_then(Value::as_str) {
                        if acc.seen_msg.insert(mid.to_string()) && !ts.is_empty() {
                            s.api_calls.push(ts.clone());
                        }
                    }
                }
                let line_cwd = o.get("cwd").and_then(Value::as_str).map(String::from).or_else(|| s.cwd.clone());
                for part in o.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                    if part.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let id = part.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    if !id.is_empty() && !acc.seen_call.insert(id.clone()) {
                        continue;
                    }
                    let name = part.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let input = part.get("input").cloned().unwrap_or(Value::Null);
                    if name == "Grep" && input.get("output_mode").and_then(Value::as_str) == Some("content") {
                        let path = input.get("path").and_then(Value::as_str).map(String::from);
                        acc.grep.insert(id.clone(), (path, line_cwd.clone()));
                    }
                    if name == "Read" {
                        if let Some(p) = input.get("file_path").and_then(Value::as_str).filter(|p| p.to_ascii_lowercase().ends_with(".md")) {
                            acc.reads.insert(id.clone(), join_path(line_cwd.as_deref(), p));
                        }
                    }
                    s.calls.push(Call {
                        id,
                        ts: ts.clone(),
                        name,
                        input,
                        subagent: !main,
                        outcome: None,
                        decided_by: None,
                        reason: None,
                        grep_hits: Vec::new(),
                        read_text: None,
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
        injected_hash: HashMap::new(),
        altered: false,
        api_calls: Vec::new(),
        compactions: Vec::new(),
        arm: None,
        model: None,
        steering_hash: None,
        texts: HashMap::new(),
    };
    let mut acc = Acc::default();
    scan_lines(main, &mut s, &mut acc, true, cpt);
    for sub in subagents {
        scan_lines(sub, &mut s, &mut acc, false, cpt);
    }
    s.prompts.sort();
    for c in &mut s.calls {
        c.outcome = acc.outcomes.get(&c.id).copied();
        c.decided_by = acc.decisions.get(&c.id).copied();
        c.reason = acc.reasons.remove(&c.id);
        if let Some(h) = acc.hits.remove(&c.id) {
            c.grep_hits = h;
        }
        c.read_text = acc.read_texts.remove(&c.id);
    }
    if s.compactions.is_empty() {
        s.compactions = std::mem::take(&mut acc.summaries);
    }
    s.compactions.sort();
    s.api_calls.sort();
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn read_results_give_the_file_text_and_its_first_line() {
        let none = json!({});
        assert_eq!(read_result(&none, "     1→# A\n     2→\n     3→b", "/a.md"), Some((1, "# A\n\nb".into())));
        // Tab form, a ranged read, a trailing reminder dropped.
        let t = "12\tx\n13\ty\n\n<system-reminder>z</system-reminder>";
        assert_eq!(read_result(&none, t, "/a.md"), Some((12, "x\ny".into())));
        assert_eq!(read_result(&none, "File unchanged since last read.", "/a.md"), None);
        // The structured result wins when it is for this file.
        let o = json!({"toolUseResult":{"file":{"filePath":"/a.md","content":"p\nq","startLine":5}}});
        assert_eq!(read_result(&o, "ignored", "/a.md"), Some((5, "p\nq".into())));
        assert_eq!(read_result(&o, "1\tr", "/b.md"), Some((1, "r".into())));
    }
}
