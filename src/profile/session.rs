//! One Claude Code session as the profile measures it: a view of its
//! [`crate::trace::Trace`] (decoded by [`crate::trace::decode_claude`], which documents what
//! is read from which line), with token estimates and the profile's own provenance (origin,
//! ledger arm, ...).
//!
//! Repeated lines and tool_uses (see [`crate::trace::Call::repeat`]) are read once. Subagent
//! logs (`<session>/subagents/*.jsonl`) add tool calls and injected skill bodies, never turn
//! boundaries or steering loads.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::parser::{DecidedBy, ToolOutcome};
use crate::steering::cost::tokens;
use crate::trace::{Event, Spend, Trace};

pub use crate::trace::{text_hash, LoadHow};

/// `~/.claude/projects`, where Claude Code keeps session logs.
pub fn default_projects_dir() -> anyhow::Result<PathBuf> {
    use anyhow::Context;
    let home = std::env::home_dir().context("could not determine the home directory")?;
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
    /// For a `Bash` call with a result that was not a denial: the keys of the result's
    /// distinctive lines ([`crate::attribute::shown::output_keys`]), to recognize the skill
    /// files it printed. Hashes only; the text is never kept.
    pub shown: Vec<u64>,
}

/// One main-log `Agent`/`Task` call: a subagent dispatch, with what it asked for and what
/// its subagent spent.
#[derive(Debug, Clone, PartialEq)]
pub struct Dispatch {
    /// tool_use id.
    pub id: String,
    /// Timestamp of the call.
    pub ts: String,
    /// The `model` input (`sonnet`, `claude-haiku-5-5`); `None`: inherits the session's.
    pub model: Option<String>,
    /// The `subagent_type` input.
    pub subagent_type: Option<String>,
    /// The `description` input.
    pub description: Option<String>,
    /// What its subagent spent ([`crate::trace::Trace::dispatch_spend`]); `None`: no
    /// subagent log is tied to the call.
    pub spend: Option<Spend>,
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
    /// The main log's `Agent`/`Task` calls (subagent dispatches), in log order. Subagents'
    /// own dispatches roll into these ([`Dispatch::spend`]).
    pub dispatches: Vec<Dispatch>,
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
    /// the working tree's ([`crate::attribute::versions`]).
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

/// The first informative line of a failed call's result text: Claude Code's denial message,
/// or the first error line (an `Exit code N` line is skipped when more follows).
fn reason_of(text: &str) -> Option<String> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let line = if first.starts_with("Exit code ") { lines.next().unwrap_or(first) } else { first };
    let line = line.trim_start_matches("Error: ");
    Some(if line.chars().count() > 160 { format!("{}…", line.chars().take(159).collect::<String>()) } else { line.to_string() })
}

impl Session {
    /// The profile's view of a decoded session; `cpt` is the characters per token of the
    /// token estimates.
    pub fn from_trace(trace: &Trace, path: &Path, origin: Origin, cpt: f64) -> Session {
        let mut s = Session {
            path: path.to_path_buf(),
            origin,
            test_path: None,
            cwd: trace.meta.cwd.clone(),
            loads: Vec::new(),
            listed: BTreeSet::new(),
            prompts: Vec::new(),
            calls: Vec::new(),
            injected: HashMap::new(),
            base_dirs: HashMap::new(),
            injected_hash: HashMap::new(),
            dispatches: Vec::new(),
            altered: false,
            api_calls: Vec::new(),
            compactions: Vec::new(),
            arm: None,
            model: None,
            steering_hash: None,
            texts: trace.texts.clone(),
        };
        let mut summaries = Vec::new();
        let mut spend = trace.dispatch_spend();
        for e in &trace.events {
            match e {
                Event::Call(c) if !c.repeat => {
                    if c.file == 0 && !c.sidechain && matches!(c.tool.as_str(), "Agent" | "Task") {
                        let str_of = |k: &str| c.input.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(String::from);
                        s.dispatches.push(Dispatch {
                            id: c.id.clone(),
                            ts: c.ts.clone(),
                            model: str_of("model"),
                            subagent_type: str_of("subagent_type"),
                            description: str_of("description"),
                            spend: spend.remove(&c.id),
                        });
                    }
                    let o = c.outcome.as_ref();
                    s.calls.push(Call {
                        id: c.id.clone(),
                        ts: c.ts.clone(),
                        name: c.tool.clone(),
                        input: c.input.clone(),
                        subagent: c.in_subagent_log(),
                        outcome: o.map(|o| o.status),
                        decided_by: o.and_then(|o| o.decided_by),
                        reason: o.filter(|o| o.status != ToolOutcome::Success).and_then(|o| reason_of(&o.text)),
                        grep_hits: c.grep_hits.clone(),
                        read_text: c.read_text,
                        shown: match o {
                            Some(o) if c.tool == "Bash" && o.status != ToolOutcome::Denied => {
                                crate::attribute::shown::output_keys(&o.text)
                            }
                            _ => Vec::new(),
                        },
                    });
                }
                Event::Call(_) | Event::MaxTurns { .. } => {}
                Event::Load(l) => s.loads.push(LoadEvent {
                    path: l.path.clone(),
                    mem_type: l.mem_type.clone(),
                    how: l.how,
                    tokens: tokens(&l.text, cpt),
                    ts: l.ts.clone(),
                    hash: text_hash(&l.text),
                }),
                Event::Listing { names, .. } => s.listed.extend(names.iter().cloned()),
                Event::Api(a) => {
                    if a.file == 0 && a.msg_id.is_some() && !a.ts.is_empty() {
                        s.api_calls.push(a.ts.clone());
                    }
                }
                Event::Prompt { ts } => s.prompts.push(ts.clone()),
                Event::Compaction { ts, summary: false } => s.compactions.push(ts.clone()),
                Event::Compaction { ts, summary: true } => summaries.push(ts.clone()),
                Event::Injected { source, text, .. } => {
                    if let Some(rest) = text.strip_prefix("Base directory for this skill:") {
                        let dir = rest.lines().next().unwrap_or("").trim().to_string();
                        s.base_dirs.insert(source.clone(), dir);
                        s.injected_hash.insert(source.clone(), text_hash(crate::trace::injected_body(text)));
                    }
                    *s.injected.entry(source.clone()).or_insert(0) += tokens(text, cpt);
                }
            }
        }
        s.prompts.sort();
        if s.compactions.is_empty() {
            s.compactions = summaries;
        }
        s.compactions.sort();
        s.api_calls.sort();
        // Stable: calls with equal timestamps keep log order (main before subagents).
        s.calls.sort_by(|a, b| a.ts.cmp(&b.ts));
        s
    }
}

/// Read and parse a session log file and its `subagents/agent-*.jsonl`.
pub fn parse_file(path: &Path, origin: Origin, cpt: f64) -> std::io::Result<Session> {
    let trace = crate::trace::read_claude(path, std::time::Duration::ZERO).map_err(|e| std::io::Error::other(format!("{e:#}")))?;
    Ok(Session::from_trace(&trace, path, origin, cpt))
}
