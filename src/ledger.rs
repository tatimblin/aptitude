//! The run ledger: one JSON line per agent run that aptitude makes (`run`, `trigger`),
//! appended to `<repo>/.aptitude/runs.jsonl`. Also the content hashes its records carry
//! (`content_hash`, `steering_hash`, the `inputs` parts).
//!
//! Every measurement that needs more than one run reads it: assertion discrimination (as-is
//! vs without-context), `run --without` reusing earlier results, the runtime profile (which skill files
//! the agent opened, which skill fired). Entries hold names, ids, hashes and results — never
//! prompt or file content; the session log path points back to the full record while Claude
//! Code keeps it (~5 weeks).
//!
//! The format is versioned (`v`). Readers skip lines they cannot parse. v2 added `usage`;
//! v1 lines read with `usage: None`. v3 added `input_hash` / `inputs` (what the agent saw,
//! split into prompt, fixture, context and settings; assertions and the test name are not
//! part of it), `facts` (tool calls by outcome, API calls, denials by command shape, the
//! Claude Code version and model id) and `truncated`. Older lines read with these empty;
//! [`RunFacts::from_session`] derives the facts from a session log that still exists, and
//! readers do that lazily: the ledger file is never rewritten.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Ledger format version written by this build.
pub const VERSION: u32 = 3;

/// File name under `<repo>/.aptitude/`.
pub const FILE: &str = "runs.jsonl";

/// Which variant of the steering a run used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Arm {
    /// The test as written (steering present).
    AsIs,
    /// `--without-context`: the test's `context:` steering removed.
    WithoutContext,
    /// Prune variant: one steering item removed.
    Variant {
        /// The removed item's id.
        item_id: String,
    },
    /// A trigger run for one prompt.
    Trigger {
        /// The skill under test.
        skill: String,
        /// `should` or `should_not`.
        expect: String,
    },
}

/// Pass/fail of one assertion in one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResult {
    /// The assertion's stable id.
    pub id: String,
    /// Whether it passed.
    pub passed: bool,
}

/// One agent run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Ledger format version.
    pub v: u32,
    /// Unix seconds when the run finished.
    pub ts: i64,
    /// Which command made the run: `run` or `trigger` (older ledgers: `check`, `prune`).
    /// Shown in `run --without`'s reuse line.
    pub source: String,
    /// Repo-relative path of the test file (trigger runs: the prompts file).
    pub test_path: PathBuf,
    /// Test name (trigger runs: the skill name).
    pub test_name: String,
    /// Which steering variant ran.
    pub arm: Arm,
    /// Hash (8 hex) of the steering the run saw: the test file, fixture, `context:` sources
    /// and resolved run settings (see `run::variant`). Runs with equal
    /// `(test_path, arm, steering_hash, model)` are repeats of the same experiment.
    pub steering_hash: String,
    /// Model passed to the agent, if any.
    pub model: Option<String>,
    /// Agent session log, if one was found.
    pub session_log: Option<PathBuf>,
    /// Whether the whole run passed (trigger runs: whether the outcome matched `expect`).
    pub passed: bool,
    /// Per-assertion results (empty for trigger runs).
    pub assertions: Vec<AssertionResult>,
    /// For tests whose `context:` installs skills: whether any of them was invoked via the
    /// Skill tool. Trigger runs: whether the skill under test fired. `None` = not applicable.
    pub skill_invoked: Option<bool>,
    /// Skills invoked during the run (Skill tool `skill` values), in order.
    pub skills_invoked: Vec<String>,
    /// Total tokens (input + cache + output), deduplicated by message id. Kept for v1
    /// readers; [`RunRecord::usage`] has the split.
    pub tokens: Option<u64>,
    /// Token usage by kind, from the session log (v2; `None` in v1 lines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Hash (8 hex) of what the agent saw: [`Inputs::hash`] (v3). Ledger reuse keys on it;
    /// older lines have only `steering_hash`, which also covers the assertions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hash: Option<String>,
    /// The parts of `input_hash` (v3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Inputs>,
    /// Facts from the session log (v3; derive them for older lines with
    /// [`RunFacts::from_session`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<RunFacts>,
    /// The run was stopped early (reserved; always false so far).
    #[serde(default)]
    pub truncated: bool,
}

impl RunRecord {
    /// The steering version of the run: `input_hash` when recorded (v3), else the older
    /// `steering_hash`.
    pub fn version(&self) -> &str {
        self.input_hash.as_deref().unwrap_or(&self.steering_hash)
    }

    /// The model id the run used: `facts.model_id` (v3), else read from the session log
    /// while it exists.
    pub fn model_id(&self) -> Option<String> {
        if let Some(m) = self.facts.as_ref().and_then(|f| f.model_id.clone()) {
            return Some(m);
        }
        let log = std::fs::read_to_string(self.session_log.as_deref()?).ok()?;
        model_of_log(&log)
    }

    /// [`Usage::weighted`] of the run at its [`RunRecord::model_id`]: the recorded usage, or
    /// (v1 records) the usage read from the session log while it exists. `--stats` and the
    /// plan estimates both use this number.
    pub fn weighted(&self) -> Option<u64> {
        let u = self.usage.or_else(|| Usage::from_session(self.session_log.as_deref()?))?;
        Some(u.weighted(self.model_id().as_deref()))
    }
}

/// The parts of what a test's agent run sees, each an 8-hex hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inputs {
    /// The test's `prompt:` as written (before `template:` rendering).
    pub prompt: String,
    /// The fixture tree, minus the paths `context:` puts there.
    pub fixture: String,
    /// The `context:` sources.
    pub context: String,
    /// Agent, resolved run settings (model, permissions, tools, args), `git:`, `mcp:`,
    /// `template:`.
    pub settings: String,
}

impl Inputs {
    /// Hash of the four parts: the run's `input_hash`.
    pub fn hash(&self) -> String {
        content_hash(&[&self.prompt, &self.fixture, &self.context, &self.settings], &[])
    }

    /// Names of the parts that differ from `prev`: context, fixture, prompt, settings.
    pub fn changed(&self, prev: &Inputs) -> Vec<&'static str> {
        [
            ("context", &self.context, &prev.context),
            ("fixture", &self.fixture, &prev.fixture),
            ("prompt", &self.prompt, &prev.prompt),
            ("settings", &self.settings, &prev.settings),
        ]
        .into_iter()
        .filter(|(_, a, b)| a != b)
        .map(|(n, _, _)| n)
        .collect()
    }
}

/// Tool calls of one run by outcome (main session and subagents).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calls {
    pub total: u32,
    pub denied: u32,
    pub errored: u32,
}

/// One denied call, without its arguments.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DenialFact {
    pub tool: String,
    /// [`call_shape`]: script + subcommand or first command word (Bash), file name
    /// otherwise. Never the full command.
    pub shape: String,
    /// `permissionDecision.reasonCode`, when the log has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

/// Facts about one run from its session log.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFacts {
    pub calls: Calls,
    /// API calls: distinct assistant message ids.
    pub api_calls: u32,
    pub denials: Vec<DenialFact>,
    /// The log's `version` field (Claude Code's version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_version: Option<String>,
    /// The first assistant `message.model` (the ledger's `model` may be an alias).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

impl RunFacts {
    /// Facts of `calls` (parsed with outcomes) and the session JSONL `texts` (main log first,
    /// then subagent logs).
    pub fn from_parts(calls: &[crate::parser::ToolCall], texts: &[String]) -> RunFacts {
        use crate::parser::ToolOutcome;
        let mut f = RunFacts::default();
        let mut ids = std::collections::HashSet::new();
        let mut codes: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for line in texts.iter().flat_map(|t| t.lines()) {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if f.claude_version.is_none() {
                f.claude_version = v.get("version").and_then(|x| x.as_str()).map(str::to_string);
            }
            match v.get("type").and_then(|t| t.as_str()) {
                Some("assistant") => {
                    let msg = &v["message"];
                    if let Some(id) = msg.get("id").and_then(|i| i.as_str()) {
                        ids.insert(id.to_string());
                    }
                    if f.model_id.is_none() {
                        f.model_id =
                            msg.get("model").and_then(|m| m.as_str()).filter(|m| !m.starts_with('<')).map(str::to_string);
                    }
                }
                Some("user") => {
                    let Some(code) = v.pointer("/permissionDecision/reasonCode").and_then(|c| c.as_str()) else {
                        continue;
                    };
                    for b in v.pointer("/message/content").and_then(|c| c.as_array()).into_iter().flatten() {
                        if let Some(id) = b.get("tool_use_id").and_then(|i| i.as_str()) {
                            let text = match b.get("content") {
                                Some(serde_json::Value::String(s)) => s.clone(),
                                Some(c) => c.to_string(),
                                None => String::new(),
                            };
                            if let Some(code) = crate::reasons::code(Some(code), &text) {
                                codes.insert(id.to_string(), code);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        f.api_calls = ids.len() as u32;
        for c in calls {
            f.calls.total += 1;
            match c.outcome {
                Some(ToolOutcome::Denied) => {
                    f.calls.denied += 1;
                    f.denials.push(DenialFact {
                        tool: c.name.clone(),
                        shape: call_shape(c),
                        reason_code: c.id.as_ref().and_then(|i| codes.get(i)).cloned(),
                    });
                }
                Some(ToolOutcome::Error) => f.calls.errored += 1,
                _ => {}
            }
        }
        f
    }

    /// Facts of a Claude Code session log (subagent logs included); `None` when it cannot be
    /// read or parsed.
    pub fn from_session(log: &Path) -> Option<RunFacts> {
        let texts = session_texts(log)?;
        let calls = crate::agents::AgentHarness::new()
            .parse_session_file(Some(crate::agents::AgentType::Claude), log)
            .ok()?;
        Some(RunFacts::from_parts(&calls, &texts))
    }
}

/// The text of a session log, then of each `<session>/subagents/*.jsonl` (sorted); `None`
/// when the log cannot be read.
pub fn session_texts(log: &Path) -> Option<Vec<String>> {
    let mut out = vec![std::fs::read_to_string(log).ok()?];
    if let Ok(rd) = std::fs::read_dir(log.with_extension("").join("subagents")) {
        let mut files: Vec<PathBuf> = rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
            .collect();
        files.sort();
        out.extend(files.iter().filter_map(|f| std::fs::read_to_string(f).ok()));
    }
    Some(out)
}

/// The shape of a call, for grouping denials: [`command_shape`] for Bash, the file name of
/// the target path otherwise (empty when it has none).
pub fn call_shape(call: &crate::parser::ToolCall) -> String {
    if call.name == "Bash" {
        return call.params.get("command").and_then(|c| c.as_str()).map(command_shape).unwrap_or_default();
    }
    let t = call.target();
    t.rsplit('/').next().unwrap_or(t).chars().take(60).collect()
}

const SCRIPT_EXTS: [&str; 8] = [".py", ".sh", ".js", ".mjs", ".ts", ".rb", ".pl", ".bash"];

/// The shape of a shell command, never its arguments: the first script it runs (by file
/// name) plus its subcommand when the next word is one (`local_routine.py add`), else the
/// first command word (`grep`). `, variable set` is appended when a statement assigns a
/// shell variable.
pub fn command_shape(cmd: &str) -> String {
    fn unquote(t: &str) -> String {
        t.chars().filter(|c| !matches!(c, '"' | '\'' | '(' | ')' | '`')).collect()
    }
    fn is_assign(t: &str) -> bool {
        let Some((name, _)) = t.split_once('=') else { return false };
        name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    }
    fn base(w: &str) -> String {
        w.rsplit('/').next().unwrap_or(w).to_string()
    }
    let statements: Vec<Vec<String>> = cmd
        .split(['\n', ';', '|', '&'])
        .map(|seg| seg.split_whitespace().map(unquote).filter(|w| !w.is_empty()).collect::<Vec<_>>())
        .filter(|w| !w.is_empty())
        .collect();
    let assigns = statements.iter().any(|w| {
        let first = if w[0] == "export" { w.get(1).map(String::as_str).unwrap_or("") } else { w[0].as_str() };
        is_assign(first)
    });
    let script = statements.iter().find_map(|words| {
        words.iter().enumerate().find_map(|(i, w)| {
            let b = base(w);
            if is_assign(w) || !SCRIPT_EXTS.iter().any(|e| b.ends_with(e)) {
                return None;
            }
            let sub = words.get(i + 1).filter(|n| {
                n.starts_with(|c: char| c.is_ascii_lowercase())
                    && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            });
            Some(match sub {
                Some(s) => format!("{b} {s}"),
                None => b,
            })
        })
    });
    let mut shape = script.unwrap_or_else(|| {
        statements
            .iter()
            .flatten()
            .find(|w| !is_assign(w) && w.as_str() != "export")
            .map(|w| base(w))
            .unwrap_or_default()
    });
    if assigns {
        shape.push_str(", variable set");
    }
    shape
}

/// Token usage of one run, by kind, summed over API calls (deduplicated by message id),
/// main session and subagents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Uncached input tokens.
    pub input: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read: u64,
    /// Input tokens written to the cache with the 5-minute TTL.
    pub cache_write_5m: u64,
    /// Input tokens written to the cache with the 1-hour TTL.
    pub cache_write_1h: u64,
    /// Output tokens (thinking included).
    pub output: u64,
}

impl Usage {
    /// Weights relative to one uncached input token, in field order: input 1, cache read
    /// (the default; [`cache_read_weight`] has the price by model), 5m cache write 1.25, 1h
    /// cache write 2, output 5.
    pub const WEIGHTS: [f64; 5] = [1.0, 0.1, 1.25, 2.0, 5.0];

    fn parts(&self) -> [u64; 5] {
        [self.input, self.cache_read, self.cache_write_5m, self.cache_write_1h, self.output]
    }

    /// Weighted tokens (input-token equivalents) for `model_id`: each kind times its
    /// [`Usage::WEIGHTS`] entry, with the cache-read weight of the model from
    /// [`cache_read_weight`], rounded. The one weighting every token number uses: per-run
    /// lines, trigger reports, plan estimates, `--stats`.
    pub fn weighted(&self, model_id: Option<&str>) -> u64 {
        let mut w = Self::WEIGHTS;
        w[1] = cache_read_weight(model_id).0;
        self.parts().iter().zip(w).map(|(n, w)| *n as f64 * w).sum::<f64>().round() as u64
    }

    /// Raw sum of every kind (the v1 `tokens` value).
    pub fn raw(&self) -> u64 {
        self.parts().iter().sum()
    }

    /// Add another run's usage.
    pub fn add(&mut self, o: &Usage) {
        self.input += o.input;
        self.cache_read += o.cache_read;
        self.cache_write_5m += o.cache_write_5m;
        self.cache_write_1h += o.cache_write_1h;
        self.output += o.output;
    }

    /// `5,112 weighted at claude-sonnet-5-5 (input 12, cache read 20,000 ×0.05, cache write
    /// 400 5m + 1,000 1h, output 120)`: [`Usage::weighted`] for `model_id`, the model the
    /// cache reads were priced at (`unknown model` without one; `, not in the price table`
    /// when it is not listed), and the split.
    pub fn describe(&self, model_id: Option<&str>) -> String {
        format!(
            "{} weighted at {} (input {}, cache read {} ×{}, cache write {} 5m + {} 1h, output {})",
            thousands(self.weighted(model_id)),
            price_label(model_id),
            thousands(self.input),
            thousands(self.cache_read),
            cache_read_weight(model_id).0,
            thousands(self.cache_write_5m),
            thousands(self.cache_write_1h),
            thousands(self.output)
        )
    }

    /// Usage of session JSONL text: every `assistant` line's `message.usage`, once per
    /// `message.id`. Cache writes are split by
    /// `usage.cache_creation.ephemeral_{5m,1h}_input_tokens`; writes not covered by that
    /// split count as 5m writes.
    pub fn from_log(log: &str) -> Usage {
        let mut out = Usage::default();
        let mut seen = std::collections::HashSet::new();
        for line in log.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if v.get("type").and_then(|t| t.as_str()) != Some("assistant") {
                continue;
            }
            let msg = &v["message"];
            let Some(u) = msg.get("usage") else { continue };
            if let Some(id) = msg.get("id").and_then(|i| i.as_str()) {
                if !seen.insert(id.to_string()) {
                    continue;
                }
            }
            let n = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
            out.input += n(u, "input_tokens");
            out.cache_read += n(u, "cache_read_input_tokens");
            out.output += n(u, "output_tokens");
            let write = n(u, "cache_creation_input_tokens");
            let cc = &u["cache_creation"];
            let (m5, h1) = (n(cc, "ephemeral_5m_input_tokens"), n(cc, "ephemeral_1h_input_tokens"));
            out.cache_write_5m += m5 + write.saturating_sub(m5 + h1);
            out.cache_write_1h += h1;
        }
        out
    }

    /// Usage of a session log plus its `<session>/subagents/*.jsonl`; `None` when the log
    /// cannot be read.
    pub fn from_session(log: &Path) -> Option<Usage> {
        let mut out = Usage::from_log(&std::fs::read_to_string(log).ok()?);
        let sub = log.with_extension("").join("subagents");
        if let Ok(rd) = std::fs::read_dir(&sub) {
            let mut files: Vec<PathBuf> = rd
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .collect();
            files.sort();
            for f in files {
                if let Ok(t) = std::fs::read_to_string(&f) {
                    out.add(&Usage::from_log(&t));
                }
            }
        }
        Some(out)
    }
}

/// Cache-read price relative to uncached input, by model id (matched by substring, first
/// match wins). Anthropic pricing, checked 2026-12-01. Cache writes (1.25x 5m, 2x 1h) and
/// output (5x) are the same for all of these. Haiku 5.5 is not listed: its cache-read price
/// was not known, so it gets the default 0.1.
pub const CACHE_READ_WEIGHTS: &[(&str, f64)] = &[
    ("fable-5-1", 0.025),
    ("fable-5-2", 0.025),
    ("mythos-5-1", 0.025),
    ("mythos-5-2", 0.025),
    ("sonnet-5-5", 0.05),
    ("opus-5-5", 0.05),
    ("sonnet-5", 0.1),
    ("opus-5", 0.1),
    ("sonnet-4", 0.1),
    ("opus-4", 0.1),
    ("haiku-4-5", 0.1),
];

/// The cache-read weight of `model_id` and whether it is listed in [`CACHE_READ_WEIGHTS`];
/// unknown models (and `None`) get 0.1.
pub fn cache_read_weight(model_id: Option<&str>) -> (f64, bool) {
    model_id
        .and_then(|m| CACHE_READ_WEIGHTS.iter().find(|(p, _)| m.contains(p)))
        .map_or((Usage::WEIGHTS[1], false), |(_, w)| (*w, true))
}

/// The model a weighting was priced at: its id, `<id>, not in the price table` (priced at
/// the default 0.1), or `unknown model`.
pub fn price_label(model_id: Option<&str>) -> String {
    match model_id {
        None => "unknown model".into(),
        Some(m) if !cache_read_weight(Some(m)).1 => format!("{m}, not in the price table"),
        Some(m) => m.to_string(),
    }
}

/// The model id of a session JSONL text: the first assistant `message.model` that is not a
/// placeholder (`<synthetic>`).
pub fn model_of_log(text: &str) -> Option<String> {
    text.lines().filter(|l| l.contains("\"assistant\"")).find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        if v.get("type")?.as_str()? != "assistant" {
            return None;
        }
        v.pointer("/message/model")?.as_str().filter(|m| !m.starts_with('<')).map(str::to_string)
    })
}

/// Group digits: 1234567 -> "1,234,567".
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `<root>/.aptitude/runs.jsonl`.
pub fn path(root: &Path) -> PathBuf {
    root.join(".aptitude").join(FILE)
}

/// Create `<root>/.aptitude/` if it does not exist. When aptitude creates it, it also writes
/// `.aptitude/.gitignore` containing `*`, so the ledger is never committed. An existing
/// directory (e.g. one holding committed `rules/`) is left as it is.
pub fn ensure_dir(root: &Path) -> std::io::Result<PathBuf> {
    let dir = root.join(".aptitude");
    if !dir.is_dir() {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(".gitignore"), "*\n")?;
    }
    Ok(dir)
}

/// Append one record. Creates the directory and file as needed.
pub fn append(root: &Path, record: &RunRecord) -> anyhow::Result<()> {
    ensure_dir(root)?;
    let p = path(root);
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&p)?;
    f.write_all(line.as_bytes())?;
    Ok(())
}

/// All parseable records, oldest first. A missing ledger is an empty list.
pub fn read(root: &Path) -> Vec<RunRecord> {
    let Ok(text) = std::fs::read_to_string(path(root)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str::<RunRecord>(l).ok())
        .collect()
}

/// Where and as what a run is recorded in the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerTarget {
    /// Project root (`<root>/.aptitude/runs.jsonl`).
    pub root: PathBuf,
    /// `run` or `trigger`.
    pub source: String,
}

/// Whether the ledger is on for `root`: `ledger: false` in `.aptitude.yaml` turns it off. A
/// config that fails to parse leaves it on (the run reports the config error elsewhere).
pub fn enabled(root: &Path) -> bool {
    crate::config::Config::discover(root).is_none_or(|(c, _)| c.ledger)
}

/// Append `record` unless the ledger is off; on failure return a warning instead of failing
/// the run.
pub fn append_record(root: &Path, record: &RunRecord) -> Option<String> {
    if !enabled(root) {
        return None;
    }
    append(root, record).err().map(|e| format!("could not write the run ledger {}: {e:#}", path(root).display()))
}

/// FNV-1a (32-bit) over `labels` and the contents of `paths` (files, or every file under a
/// directory in path order; symlinks followed), as 8 hex digits.
pub fn content_hash(labels: &[&str], paths: &[&Path]) -> String {
    let mut h: u32 = 0x811c_9dc5;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            h ^= *b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0193);
    };
    for l in labels {
        feed(l.as_bytes());
    }
    for p in paths {
        let mut files: Vec<PathBuf> = if p.is_dir() {
            walkdir::WalkDir::new(p)
                .follow_links(true)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_file())
                .map(|e| e.into_path())
                .collect()
        } else {
            vec![p.to_path_buf()]
        };
        files.sort();
        for f in files {
            feed(f.strip_prefix(p).unwrap_or(&f).to_string_lossy().as_bytes());
            feed(&std::fs::read(&f).unwrap_or_default());
        }
    }
    format!("{h:08x}")
}

/// Hash of everything that decides what a test's runs see: the test file itself, the whole
/// fixture tree, the contents of every `context:` source (`from:` files or directories,
/// fixture paths, and `without:` replacements), and the resolved run `settings`. Symlinks
/// are followed, as the workspace copy does; missing paths hash as absent.
#[cfg(feature = "yaml")]
pub fn steering_hash(test_path: &Path, test_opts: &crate::yaml::TestOptions, settings: &crate::agents::AgentOptions) -> u32 {
    hash_with(settings, &steering_content(test_path, test_opts))
}

#[cfg(feature = "yaml")]
pub(crate) fn hash_with(settings: &crate::agents::AgentOptions, content: &[u8]) -> u32 {
    let mut buf = format!("settings:{settings:?}").into_bytes();
    buf.push(0);
    buf.extend_from_slice(content);
    crate::steering::fnv1a32(&buf)
}

/// The file-content part of [`steering_hash`].
#[cfg(feature = "yaml")]
pub(crate) fn steering_content(test_path: &Path, test_opts: &crate::yaml::TestOptions) -> Vec<u8> {
    let test_dir = test_path.parent().unwrap_or(Path::new("/"));
    let mut buf: Vec<u8> = Vec::new();
    let mut add = |label: &str, p: &Path| {
        buf.extend_from_slice(label.as_bytes());
        buf.push(0);
        hash_path_into(p, &mut buf);
    };
    add("test", test_path);
    let fixture = test_opts.fixture.as_ref().map(|f| test_dir.join(f));
    if let Some(fx) = &fixture {
        add("fixture", fx);
    }
    for entry in &test_opts.context {
        match entry {
            crate::yaml::ContextEntry::From { path, from } => add(&format!("from:{}", path.display()), &test_dir.join(from)),
            crate::yaml::ContextEntry::Path(p) => {
                if let Some(fx) = &fixture {
                    add(&format!("path:{}", p.display()), &fx.join(p));
                }
            }
            crate::yaml::ContextEntry::Replace { path, without } => {
                if let Some(fx) = &fixture {
                    add(&format!("path:{}", path.display()), &fx.join(path));
                }
                add("without", &test_dir.join(without));
            }
        }
    }
    buf
}

/// The `fixture` and `context` parts of [`Inputs`]: the fixture tree without the
/// paths `context:` puts there (and without the test file), and the `context:` sources
/// (`from:` sources, fixture paths, `without:` replacements).
#[cfg(feature = "yaml")]
pub(crate) fn input_parts(test_path: &Path, test_opts: &crate::yaml::TestOptions) -> (String, String) {
    let test_dir = test_path.parent().unwrap_or(Path::new("/"));
    let fixture = test_opts.fixture.as_ref().map(|f| test_dir.join(f));
    let mut context: Vec<u8> = Vec::new();
    let mut add = |label: &str, p: &Path| {
        context.extend_from_slice(label.as_bytes());
        context.push(0);
        hash_path_into(p, &mut context);
    };
    let mut placed: Vec<PathBuf> = Vec::new();
    for entry in &test_opts.context {
        match entry {
            crate::yaml::ContextEntry::From { path, from } => {
                add(&format!("from:{}", path.display()), &test_dir.join(from));
                placed.push(path.clone());
            }
            crate::yaml::ContextEntry::Path(p) => {
                if let Some(fx) = &fixture {
                    add(&format!("path:{}", p.display()), &fx.join(p));
                }
                placed.push(p.clone());
            }
            crate::yaml::ContextEntry::Replace { path, without } => {
                if let Some(fx) = &fixture {
                    add(&format!("path:{}", path.display()), &fx.join(path));
                }
                add("without", &test_dir.join(without));
                placed.push(path.clone());
            }
        }
    }
    let mut fx_buf: Vec<u8> = Vec::new();
    if let Some(fx) = &fixture {
        let mut files: Vec<PathBuf> = walkdir::WalkDir::new(fx)
            .follow_links(true)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .filter(|f| f.as_path() != test_path)
            .filter(|f| {
                let rel = f.strip_prefix(fx).unwrap_or(f);
                !placed.iter().any(|p| rel.starts_with(p))
            })
            .collect();
        files.sort();
        for f in files {
            fx_buf.extend_from_slice(f.strip_prefix(fx).unwrap_or(&f).to_string_lossy().as_bytes());
            fx_buf.push(0);
            fx_buf.extend_from_slice(&std::fs::read(&f).unwrap_or_default());
            fx_buf.push(0);
        }
    } else {
        fx_buf.extend_from_slice(b"<no fixture>");
    }
    (format!("{:08x}", crate::steering::fnv1a32(&fx_buf)), format!("{:08x}", crate::steering::fnv1a32(&context)))
}

#[cfg(feature = "yaml")]
fn hash_path_into(p: &Path, buf: &mut Vec<u8>) {
    if p.is_file() {
        buf.extend_from_slice(&std::fs::read(p).unwrap_or_default());
    } else if p.is_dir() {
        let mut files: Vec<PathBuf> = walkdir::WalkDir::new(p)
            .follow_links(true)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect();
        files.sort();
        for f in files {
            buf.extend_from_slice(f.strip_prefix(p).unwrap_or(&f).to_string_lossy().as_bytes());
            buf.push(0);
            buf.extend_from_slice(&std::fs::read(&f).unwrap_or_default());
            buf.push(0);
        }
    } else {
        buf.extend_from_slice(b"<absent>");
    }
    buf.push(0);
}

/// Synthetic Claude Code session logs for tests.
#[cfg(test)]
pub(crate) mod test_log {
    use serde_json::json;
    use std::path::Path;

    /// Write a session log at `path` with `cwd`, one assistant message (own id, usage
    /// 100 input + 1000 cache read + 10 output) per call, each answered by a result:
    /// `outcome` is `ok`, `error` or `denied:<reasonCode>`. Calls are `(tool, input)`.
    pub fn write(path: &Path, cwd: &str, calls: &[(&str, serde_json::Value, &str)]) {
        let mut lines = vec![json!({"type":"user","version":"2.1.334","cwd":cwd,"message":{"role":"user","content":"the prompt"}})];
        for (i, (tool, input, outcome)) in calls.iter().enumerate() {
            let id = format!("toolu_{i}");
            lines.push(json!({"type":"assistant","version":"2.1.334","cwd":cwd,"timestamp":format!("2026-12-01T00:00:{i:02}Z"),
                "message":{"id":format!("msg_{i}"),"model":"claude-sonnet-5-5","role":"assistant",
                    "content":[{"type":"tool_use","id":id,"name":tool,"input":input}],
                    "usage":{"input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":10}}}));
            let result = json!([{"type":"tool_result","tool_use_id":id,"is_error":*outcome != "ok","content":"r"}]);
            lines.push(match outcome.strip_prefix("denied:") {
                Some(code) => json!({"type":"user","cwd":cwd,"permissionDecision":{"decision":"reject","reasonCode":code},
                    "toolDenialKind":"user-rejected","message":{"role":"user","content":result}}),
                None => json!({"type":"user","cwd":cwd,"message":{"role":"user","content":result}}),
            });
        }
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).unwrap();
        }
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        std::fs::write(path, text.join("\n") + "\n").unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_shapes_never_keep_arguments() {
        assert_eq!(command_shape("python3 /tmp/w/.claude/skills/x/scripts/local_routine.py add --at \"2027-03-01 09:00\" 'Renegotiate'"), "local_routine.py add");
        assert_eq!(
            command_shape("SKILL_DIR=/a/b/local-routine; python3 \"$SKILL_DIR\"/scripts/local_routine.py status"),
            "local_routine.py status, variable set"
        );
        assert_eq!(command_shape("grep -A5 '\"SessionStart\"' ~/.claude/settings.json"), "grep");
        assert_eq!(command_shape("claude plugin details local-routine 2>&1 | head -20"), "claude");
        assert_eq!(command_shape("bash scripts/run.sh --flag"), "run.sh");
        assert_eq!(command_shape("export X=1 && ls -la"), "ls, variable set");
        assert_eq!(command_shape(""), "");
    }

    #[test]
    fn cache_read_weight_by_model() {
        assert_eq!(cache_read_weight(Some("claude-sonnet-5-5")), (0.05, true));
        assert_eq!(cache_read_weight(Some("claude-opus-5-5-20261101")), (0.05, true));
        assert_eq!(cache_read_weight(Some("claude-fable-5-2")), (0.025, true));
        assert_eq!(cache_read_weight(Some("claude-sonnet-5")), (0.1, true));
        assert_eq!(cache_read_weight(Some("claude-haiku-4-5")), (0.1, true));
        assert_eq!(cache_read_weight(Some("claude-haiku-5-5")), (0.1, false));
        assert_eq!(cache_read_weight(None), (0.1, false));
        let u = Usage { input: 100, cache_read: 10_000, output: 10, ..Default::default() };
        assert_eq!(u.weighted(None), 100 + 1000 + 50);
        assert_eq!(u.weighted(Some("claude-sonnet-5-5")), 100 + 500 + 50);
        assert_eq!(price_label(Some("claude-haiku-5-5")), "claude-haiku-5-5, not in the price table");
        assert_eq!(price_label(None), "unknown model");
    }

    #[test]
    fn facts_from_a_session_log() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("s.jsonl");
        test_log::write(
            &log,
            "/w",
            &[
                ("Bash", serde_json::json!({"command": "SKILL_DIR=/w/s; python3 $SKILL_DIR/scripts/r.py status"}), "denied:bashMiss:assigned-variable"),
                ("Bash", serde_json::json!({"command": "false"}), "error"),
                ("Read", serde_json::json!({"file_path": "/w/notes/a.md"}), "ok"),
            ],
        );
        let f = RunFacts::from_session(&log).unwrap();
        assert_eq!(f.calls, Calls { total: 3, denied: 1, errored: 1 });
        assert_eq!(f.api_calls, 3);
        assert_eq!(
            f.denials,
            [DenialFact {
                tool: "Bash".into(),
                shape: "r.py status, variable set".into(),
                reason_code: Some("bashMiss:assigned-variable".into())
            }]
        );
        assert_eq!((f.claude_version.as_deref(), f.model_id.as_deref()), (Some("2.1.334"), Some("claude-sonnet-5-5")));
        assert!(RunFacts::from_session(&d.path().join("gone.jsonl")).is_none());
    }

    #[test]
    fn v2_lines_read_without_v3_fields_and_v3_round_trips() {
        let line = r#"{"v":2,"ts":1,"source":"run","test_path":"t","test_name":"t","arm":{"kind":"as_is"},"steering_hash":"abcd1234","model":null,"session_log":null,"passed":true,"assertions":[],"skill_invoked":null,"skills_invoked":[],"tokens":5,"usage":{"input":1,"cache_read":0,"cache_write_5m":0,"cache_write_1h":0,"output":0}}"#;
        let r: RunRecord = serde_json::from_str(line).unwrap();
        assert_eq!((r.input_hash.as_deref(), r.facts.as_ref(), r.truncated), (None, None, false));
        assert_eq!(r.version(), "abcd1234");
        let inputs = Inputs { prompt: "1".into(), fixture: "2".into(), context: "3".into(), settings: "4".into() };
        let mut r3 = r.clone();
        r3.v = VERSION;
        r3.input_hash = Some(inputs.hash());
        r3.inputs = Some(inputs.clone());
        r3.facts = Some(RunFacts { api_calls: 2, ..Default::default() });
        let back: RunRecord = serde_json::from_str(&serde_json::to_string(&r3).unwrap()).unwrap();
        assert_eq!(back, r3);
        assert_eq!(back.version(), inputs.hash());
        let other = Inputs { context: "9".into(), settings: "8".into(), ..inputs.clone() };
        assert_eq!(other.changed(&inputs), ["context", "settings"]);
        assert_ne!(other.hash(), inputs.hash());
    }

    #[test]
    fn ledger_errors_become_warnings() {
        let d = tempfile::tempdir().unwrap();
        // `.aptitude` is a file, so the ledger directory cannot be created.
        std::fs::write(d.path().join(".aptitude"), "").unwrap();
        let r = rec(Arm::AsIs, true);
        let w = append_record(d.path(), &r).unwrap();
        assert!(w.contains("could not write the run ledger"), "{w}");
        let ok = tempfile::tempdir().unwrap();
        assert!(append_record(ok.path(), &r).is_none());
        assert_eq!(read(ok.path()).len(), 1);
    }

    #[test]
    fn ledger_false_turns_it_off() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(".aptitude.yaml"), "ledger: false\n").unwrap();
        assert!(!enabled(d.path()));
        assert!(append_record(d.path(), &rec(Arm::AsIs, true)).is_none());
        assert!(!path(d.path()).exists());
        std::fs::write(d.path().join(".aptitude.yaml"), "ledger: true\n").unwrap();
        assert!(enabled(d.path()));
    }

    #[test]
    fn content_hash_changes_with_content() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("f"), "1").unwrap();
        let a = content_hash(&["x"], &[d.path()]);
        assert_eq!(a.len(), 8);
        assert_eq!(a, content_hash(&["x"], &[d.path()]));
        assert_ne!(a, content_hash(&["y"], &[d.path()]));
        std::fs::write(d.path().join("f"), "2").unwrap();
        assert_ne!(a, content_hash(&["x"], &[d.path()]));
    }

    fn rec(arm: Arm, passed: bool) -> RunRecord {
        RunRecord {
            v: VERSION,
            ts: 1,
            source: "run".into(),
            test_path: "tests/x/t.aptitude.yaml".into(),
            test_name: "t".into(),
            arm,
            steering_hash: "0000abcd".into(),
            model: Some("sonnet".into()),
            session_log: None,
            passed,
            assertions: vec![AssertionResult { id: "a".into(), passed }],
            skill_invoked: Some(passed),
            skills_invoked: vec![],
            tokens: Some(10),
            usage: None,
            input_hash: None,
            inputs: None,
            facts: None,
            truncated: false,
        }
    }

    #[test]
    fn usage_splits_cache_writes_and_weights() {
        let log = [
            r#"{"type":"assistant","message":{"id":"a","usage":{"input_tokens":10,"cache_creation_input_tokens":1000,"cache_read_input_tokens":20000,"output_tokens":100,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":1000}}}}"#,
            r#"{"type":"assistant","message":{"id":"a","usage":{"input_tokens":10,"cache_creation_input_tokens":1000,"cache_read_input_tokens":20000,"output_tokens":100}}}"#,
            r#"{"type":"assistant","message":{"id":"b","usage":{"input_tokens":2,"cache_creation_input_tokens":400,"output_tokens":20}}}"#,
            "not json",
            r#"{"type":"user","message":{"usage":{"input_tokens":99}}}"#,
        ]
        .join("\n");
        let u = Usage::from_log(&log);
        assert_eq!(u, Usage { input: 12, cache_read: 20000, cache_write_5m: 400, cache_write_1h: 1000, output: 120 });
        assert_eq!(u.raw(), 21532);
        // 12 + 2000 + 500 + 2000 + 600
        assert_eq!(u.weighted(None), 5112);
        assert_eq!(
            u.describe(None),
            "5,112 weighted at unknown model (input 12, cache read 20,000 ×0.1, cache write 400 5m + 1,000 1h, output 120)"
        );
        // Sonnet 5.5 reads cache at 0.05: 12 + 1000 + 500 + 2000 + 600.
        assert_eq!(
            u.describe(Some("claude-sonnet-5-5")),
            "4,112 weighted at claude-sonnet-5-5 (input 12, cache read 20,000 ×0.05, cache write 400 5m + 1,000 1h, output 120)"
        );
    }

    #[test]
    fn v1_lines_read_without_usage() {
        let line = r#"{"v":1,"ts":1,"source":"run","test_path":"t","test_name":"t","arm":{"kind":"as_is"},"steering_hash":"x","model":null,"session_log":null,"passed":true,"assertions":[],"skill_invoked":null,"skills_invoked":[],"tokens":5}"#;
        let r: RunRecord = serde_json::from_str(line).unwrap();
        assert_eq!((r.tokens, r.usage), (Some(5), None));
        let mut r2 = r.clone();
        r2.usage = Some(Usage { input: 1, ..Default::default() });
        let back: RunRecord = serde_json::from_str(&serde_json::to_string(&r2).unwrap()).unwrap();
        assert_eq!(back, r2);
    }

    #[test]
    fn append_and_read_round_trip_and_skip_garbage() {
        let d = tempfile::tempdir().unwrap();
        append(d.path(), &rec(Arm::AsIs, true)).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(path(d.path()))
            .unwrap()
            .write_all(b"not json\n")
            .unwrap();
        append(d.path(), &rec(Arm::Variant { item_id: "i".into() }, false)).unwrap();
        let all = read(d.path());
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].arm, Arm::Variant { item_id: "i".into() });
    }

    #[test]
    fn created_dir_is_gitignored_existing_one_is_not_touched() {
        let d = tempfile::tempdir().unwrap();
        append(d.path(), &rec(Arm::AsIs, true)).unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join(".aptitude/.gitignore")).unwrap(), "*\n");
        let e = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(e.path().join(".aptitude/rules")).unwrap();
        append(e.path(), &rec(Arm::AsIs, true)).unwrap();
        assert!(!e.path().join(".aptitude/.gitignore").exists());
    }

    #[test]
    fn missing_ledger_is_empty() {
        let d = tempfile::tempdir().unwrap();
        assert!(read(d.path()).is_empty());
    }
}
