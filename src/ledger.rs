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
//! Claude Code version and model id). Older lines read with these empty; [`RunFacts::of`]
//! derives the facts from a session log that still exists, and readers do that lazily: the
//! ledger file is never rewritten. [`migrate`] reads every line shape ever written.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fmt::thousands;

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
    /// Raw total tokens of v1/v2 lines: read, never written. [`RunRecord::usage`] has the
    /// split; [`RunRecord::raw_tokens`] reads either.
    #[serde(default, skip_serializing)]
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
    /// Facts from the session log (v3; derive them for older lines with [`RunFacts::of`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<RunFacts>,
}

impl RunRecord {
    /// A record of a run that finished now, at [`VERSION`]: which command made it
    /// (`source`), what ran (`test_path`, `test_name`, `arm`, `steering_hash`, `model`).
    /// The caller fills in the results, the session (log, usage, [`RunFacts::of`]) and the
    /// inputs.
    pub fn new(source: &str, test_path: PathBuf, test_name: String, arm: Arm, steering_hash: String, model: Option<String>) -> Self {
        RunRecord {
            v: VERSION,
            ts: crate::template::now_secs(),
            source: source.to_string(),
            test_path,
            test_name,
            arm,
            steering_hash,
            model,
            session_log: None,
            passed: false,
            assertions: Vec::new(),
            skill_invoked: None,
            skills_invoked: Vec::new(),
            tokens: None,
            usage: None,
            input_hash: None,
            inputs: None,
            facts: None,
        }
    }

    /// Whether assertion `id` passed in this run (a run without it counts as a failure).
    pub fn assertion_passed(&self, id: &str) -> bool {
        self.assertions.iter().any(|a| a.id == id && a.passed)
    }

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

    /// Raw total tokens: the recorded `tokens` of older lines, else [`Usage::total`].
    pub fn raw_tokens(&self) -> Option<u64> {
        self.tokens.or_else(|| self.usage.map(|u| u.total()))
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
    /// Facts of a session's `trace`, whose calls (with outcomes) are `calls`
    /// ([`crate::trace::Trace::tool_calls`]).
    pub fn from_trace(trace: &crate::trace::Trace, calls: &[crate::parser::ToolCall]) -> RunFacts {
        use crate::parser::ToolOutcome;
        let mut f = RunFacts {
            api_calls: trace.api_calls() as u32,
            claude_version: trace.meta.agent_version.clone(),
            model_id: trace.first_model_id().map(str::to_string),
            ..Default::default()
        };
        for c in calls {
            f.calls.total += 1;
            match c.outcome {
                Some(ToolOutcome::Denied) => {
                    f.calls.denied += 1;
                    f.denials.push(DenialFact {
                        tool: c.name.clone(),
                        shape: call_shape(c),
                        reason_code: c.id.as_deref().and_then(|i| trace.outcome(i)?.reason_code.clone()),
                    });
                }
                Some(ToolOutcome::Error) => f.calls.errored += 1,
                _ => {}
            }
        }
        f
    }

    /// Facts of a decoded session (subagent logs included); `None` when its calls cannot
    /// all be read ([`crate::trace::Trace::tool_calls`]).
    pub fn of(trace: &crate::trace::Trace) -> Option<RunFacts> {
        Some(RunFacts::from_trace(trace, &trace.tool_calls().ok()?))
    }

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
    fn parts(&self) -> [u64; 5] {
        [self.input, self.cache_read, self.cache_write_5m, self.cache_write_1h, self.output]
    }

    /// Weighted tokens (input-token equivalents) for `model_id`: each kind times its
    /// [`PRICES`] weight at that model, rounded. The one weighting every token number uses:
    /// per-run lines, trigger reports, plan estimates, `--stats`.
    pub fn weighted(&self, model_id: Option<&str>) -> u64 {
        let w = PRICES.weights(model_id);
        self.parts().iter().zip(w).map(|(n, w)| *n as f64 * w).sum::<f64>().round() as u64
    }

    /// Raw sum of every kind (the v1 `tokens` value).
    pub fn total(&self) -> u64 {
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

    /// Usage of session JSONL text ([`crate::trace::Trace::usage`]): every `assistant`
    /// line's `message.usage`, once per `message.id`.
    pub fn from_log(log: &str) -> Usage {
        crate::trace::decode_claude(log, Some(&[])).usage()
    }

    /// Usage of the main log of a decoded session (its subagent logs left out).
    pub fn of_main_log(trace: &crate::trace::Trace) -> Usage {
        let events = trace.events.iter().filter(|e| matches!(e, crate::trace::Event::Api(a) if a.file == 0)).cloned().collect();
        crate::trace::Trace { events, ..Default::default() }.usage()
    }

    /// Usage of a session log plus its `<session>/subagents/*.jsonl`; `None` when the log
    /// cannot be read.
    pub fn from_session(log: &Path) -> Option<Usage> {
        Some(crate::trace::read_claude(log, std::time::Duration::ZERO).ok()?.usage())
    }
}

/// Token prices relative to one uncached input token. Only the cache-read price differs by
/// model; [`PRICES`] is the one table.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PriceTable {
    /// Uncached input.
    pub input: f64,
    /// Cache write with the 5-minute TTL.
    pub cache_write_5m: f64,
    /// Cache write with the 1-hour TTL.
    pub cache_write_1h: f64,
    /// Output (thinking included).
    pub output: f64,
    /// Cache read for models not in `cache_read` (and an unknown model).
    pub cache_read_default: f64,
    /// Cache read by model id substring, first match wins.
    pub cache_read: &'static [(&'static str, f64)],
}

/// Anthropic pricing, checked 2026-12-01. Cache writes (1.25x 5m, 2x 1h) and output (5x)
/// are the same for every listed model. Haiku 5.5 is not listed: its cache-read price was
/// not known, so it gets the default 0.1.
pub const PRICES: PriceTable = PriceTable {
    input: 1.0,
    cache_write_5m: 1.25,
    cache_write_1h: 2.0,
    output: 5.0,
    cache_read_default: 0.1,
    cache_read: &[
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
    ],
};

impl PriceTable {
    /// The cache-read weight of `model_id` and whether the model is listed.
    pub fn cache_read_weight(&self, model_id: Option<&str>) -> (f64, bool) {
        model_id
            .and_then(|m| self.cache_read.iter().find(|(p, _)| m.contains(p)))
            .map_or((self.cache_read_default, false), |(_, w)| (*w, true))
    }

    /// Weights in [`Usage`] field order: input, cache read, 5m write, 1h write, output.
    pub fn weights(&self, model_id: Option<&str>) -> [f64; 5] {
        [self.input, self.cache_read_weight(model_id).0, self.cache_write_5m, self.cache_write_1h, self.output]
    }
}

/// [`PriceTable::cache_read_weight`] of [`PRICES`]; unknown models (and `None`) get 0.1.
pub fn cache_read_weight(model_id: Option<&str>) -> (f64, bool) {
    PRICES.cache_read_weight(model_id)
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
    crate::trace::decode_claude(text, Some(&[])).meta.model_id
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

/// One ledger line as a [`RunRecord`], whichever version wrote it; `None` for a line that
/// is not a record (readers skip it). The shapes:
///
/// - v1: no `usage`; the raw total is `tokens` ([`RunRecord::raw_tokens`] reads it).
/// - v2: `usage` added; `tokens` still written.
/// - v3: `input_hash`, `inputs`, `facts`; `tokens` no longer written; early v3 lines
///   carry `truncated` (always false, never read), which is dropped.
/// - every version: `steering_hash` (the version of v1/v2 lines, see
///   [`RunRecord::version`]) and `source` as written, older commands' `check` and `prune`
///   included (`run --without` shows it in its reuse line).
pub fn migrate(mut line: serde_json::Value) -> Option<RunRecord> {
    line.as_object_mut()?.remove("truncated");
    serde_json::from_value(line).ok()
}

/// All parseable records ([`migrate`]), oldest first. A missing ledger is an empty list.
pub fn read(root: &Path) -> Vec<RunRecord> {
    let Ok(text) = std::fs::read_to_string(path(root)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| migrate(serde_json::from_str(l).ok()?))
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
    fn prices_by_model_family() {
        let u = Usage { input: 100, cache_read: 10_000, cache_write_5m: 40, cache_write_1h: 10, output: 10 };
        // input 100 + writes 50 + 20 + output 50 = 220, plus cache reads at the family's weight.
        let at = |m: Option<&str>| u.weighted(m);
        // Sonnet / Opus 5.5: 0.05.
        for m in ["claude-sonnet-5-5", "claude-opus-5-5-20261101"] {
            assert_eq!(cache_read_weight(Some(m)), (0.05, true), "{m}");
            assert_eq!(at(Some(m)), 220 + 500, "{m}");
        }
        // Fable / Mythos 5.1 and 5.2: 0.025.
        for m in ["claude-fable-5-1", "claude-fable-5-2", "claude-mythos-5-1", "claude-mythos-5-2"] {
            assert_eq!(cache_read_weight(Some(m)), (0.025, true), "{m}");
            assert_eq!(at(Some(m)), 220 + 250, "{m}");
        }
        // Older listed models: 0.1.
        for m in ["claude-sonnet-5", "claude-opus-5", "claude-sonnet-4-5", "claude-opus-4-1", "claude-haiku-4-5"] {
            assert_eq!(cache_read_weight(Some(m)), (0.1, true), "{m}");
            assert_eq!(at(Some(m)), 220 + 1000, "{m}");
        }
        // Unknown models and Haiku 5.5 (price not known): the default 0.1, unlisted.
        for m in [Some("claude-haiku-5-5"), Some("gpt-x"), None] {
            assert_eq!(cache_read_weight(m), (0.1, false), "{m:?}");
            assert_eq!(at(m), 220 + 1000, "{m:?}");
        }
        assert_eq!(PRICES.weights(None), [1.0, 0.1, 1.25, 2.0, 5.0]);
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
        let f = RunFacts::of(&crate::trace::read_claude(&log, std::time::Duration::ZERO).unwrap()).unwrap();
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
    }

    fn line(json: &str) -> Option<RunRecord> {
        migrate(serde_json::from_str(json).unwrap())
    }

    #[test]
    fn migrate_reads_v1_lines() {
        let r = line(r#"{"v":1,"ts":1,"source":"check","test_path":"t","test_name":"t","arm":{"kind":"as_is"},"steering_hash":"x","model":null,"session_log":null,"passed":true,"assertions":[],"skill_invoked":null,"skills_invoked":[],"tokens":5}"#).unwrap();
        assert_eq!((r.v, r.tokens, r.usage, r.raw_tokens()), (1, Some(5), None, Some(5)));
        assert_eq!((r.source.as_str(), r.version()), ("check", "x"));
        assert_eq!((r.input_hash.as_ref(), r.facts.as_ref()), (None, None));
    }

    #[test]
    fn migrate_reads_v2_lines() {
        let r = line(r#"{"v":2,"ts":1,"source":"prune","test_path":"t","test_name":"t","arm":{"kind":"variant","item_id":"i"},"steering_hash":"abcd1234","model":"sonnet","session_log":null,"passed":true,"assertions":[{"id":"a","passed":true}],"skill_invoked":null,"skills_invoked":[],"tokens":5,"usage":{"input":1,"cache_read":0,"cache_write_5m":0,"cache_write_1h":0,"output":0}}"#).unwrap();
        assert_eq!((r.tokens, r.raw_tokens()), (Some(5), Some(5)));
        assert_eq!(r.usage, Some(Usage { input: 1, ..Default::default() }));
        assert_eq!((r.source.as_str(), r.version()), ("prune", "abcd1234"));
        assert_eq!((r.input_hash.as_deref(), r.facts.as_ref()), (None, None));
        assert_eq!(r.arm, Arm::Variant { item_id: "i".into() });
    }

    #[test]
    fn migrate_reads_v3_lines_with_and_without_truncated() {
        let inputs = Inputs { prompt: "1".into(), fixture: "2".into(), context: "3".into(), settings: "4".into() };
        let early = format!(
            r#"{{"v":3,"ts":1,"source":"run","test_path":"t","test_name":"t","arm":{{"kind":"without_context"}},"steering_hash":"abcd1234","model":null,"session_log":null,"passed":false,"assertions":[],"skill_invoked":null,"skills_invoked":[],"usage":{{"input":2,"cache_read":0,"cache_write_5m":0,"cache_write_1h":0,"output":0}},"input_hash":"{}","inputs":{},"facts":{{"calls":{{"total":1,"denied":0,"errored":0}},"api_calls":2,"denials":[]}},"truncated":false}}"#,
            inputs.hash(),
            serde_json::to_string(&inputs).unwrap()
        );
        let r = line(&early).unwrap();
        assert_eq!((r.version(), r.inputs.as_ref()), (inputs.hash().as_str(), Some(&inputs)));
        assert_eq!((r.tokens, r.raw_tokens()), (None, Some(2)));
        assert_eq!(r.facts.as_ref().map(|f| f.api_calls), Some(2));
        // What this build writes reads back the same, without `truncated` or `tokens`.
        let written = serde_json::to_string(&r).unwrap();
        assert!(!written.contains("truncated") && !written.contains("\"tokens\""), "{written}");
        assert_eq!(line(&written).unwrap(), r);
        let other = Inputs { context: "9".into(), settings: "8".into(), ..inputs.clone() };
        assert_eq!(other.changed(&inputs), ["context", "settings"]);
        assert_ne!(other.hash(), inputs.hash());
    }

    #[test]
    fn migrate_skips_lines_that_are_not_records() {
        assert!(line("[1]").is_none());
        assert!(line(r#"{"v":3}"#).is_none());
        // A record without `steering_hash` was never written; it is not read either.
        assert!(line(r#"{"v":1,"ts":1,"source":"run","test_path":"t","test_name":"t","arm":{"kind":"as_is"},"model":null,"session_log":null,"passed":true,"assertions":[],"skill_invoked":null,"skills_invoked":[]}"#).is_none());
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
            ts: 1,
            passed,
            assertions: vec![AssertionResult { id: "a".into(), passed }],
            skill_invoked: Some(passed),
            ..RunRecord::new("run", "tests/x/t.aptitude.yaml".into(), "t".into(), arm, "0000abcd".into(), Some("sonnet".into()))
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
        assert_eq!(u.total(), 21532);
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
