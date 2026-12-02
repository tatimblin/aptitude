//! The ledger as `run --without` uses it: which runs of a test's steering it already has
//! ([`Steering`] matches records to what a run would see), and the [`Store`] that reuses
//! them and records new ones.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::agents::AgentOptions;
use crate::config::{Config, RunSettings};
use crate::ledger::{self, Arm, RunRecord};
use crate::stats::LogEval;
use crate::yaml::{Test, TestOptions};

/// What a test's runs see, for matching ledger records: the resolved settings, the resolved
/// model (`None` = nothing set anywhere), the hashed steering content (the older
/// `steering_hash`, which covers the whole test file) and the [`ledger::Inputs`] parts that
/// do not depend on the model.
#[derive(Debug, Clone)]
pub struct Steering {
    settings: AgentOptions,
    content: Vec<u8>,
    /// `prompt`, `fixture`, `context` of [`ledger::Inputs`].
    parts: [String; 3],
    /// Agent, `git:`, `template:` (hashed into `settings` with the resolved settings).
    extra: String,
}

impl Steering {
    /// The steering of `test` (at `test_path`) run with `settings`.
    pub fn new(test: &Test, test_path: &Path, test_opts: &TestOptions, settings: AgentOptions) -> Self {
        let (fixture, context) = ledger::input_parts(test_path, test_opts);
        let extra = format!("agent:{:?} git:{:?} template:{:?}", test.agent, test_opts.git, test_opts.template);
        Steering {
            content: ledger::steering_content(test_path, test_opts),
            settings,
            parts: [ledger::content_hash(&["prompt", &test.prompt], &[]), fixture, context],
            extra,
        }
    }

    /// The resolved model.
    pub fn model(&self) -> Option<&str> {
        self.settings.model.as_deref()
    }

    fn settings_for(&self, model: Option<&str>) -> AgentOptions {
        let mut s = self.settings.clone();
        s.model = model.map(str::to_string);
        s
    }

    /// 8 hex chars of [`ledger::steering_hash`] for a run with `model`.
    pub fn hash(&self, model: Option<&str>) -> String {
        format!("{:08x}", ledger::hash_with(&self.settings_for(model), &self.content))
    }

    /// What a run with `model` sees, in parts.
    pub fn inputs(&self, model: Option<&str>) -> ledger::Inputs {
        let settings = format!("settings:{:?} {}", self.settings_for(model), self.extra);
        ledger::Inputs {
            prompt: self.parts[0].clone(),
            fixture: self.parts[1].clone(),
            context: self.parts[2].clone(),
            settings: ledger::content_hash(&[&settings], &[]),
        }
    }

    /// Whether `r` ran this steering version (`input_hash` for v3 records, `steering_hash`
    /// for older ones), whatever its model.
    pub fn same_version(&self, r: &RunRecord) -> bool {
        match &r.input_hash {
            Some(i) => *i == self.inputs(r.model.as_deref()).hash(),
            None => r.steering_hash == self.hash(r.model.as_deref()),
        }
    }

    /// Whether ledger record `r` is a run of this steering: same model and hash when a model
    /// is resolved; any model, with the hash that model gives, when none is. A v3 record
    /// matches on `input_hash` (what the agent saw), provided its session log is still
    /// there to evaluate the current assertions on, or its stored results are for the
    /// current test file (same `steering_hash`). Older records match on `steering_hash`.
    fn matches(&self, r: &RunRecord, memo: &mut HashMap<Option<String>, (String, String)>) -> bool {
        if let Some(m) = self.model() {
            if r.model.as_deref() != Some(m) {
                return false;
            }
        }
        let (h, input) = memo
            .entry(r.model.clone())
            .or_insert_with(|| (self.hash(r.model.as_deref()), self.inputs(r.model.as_deref()).hash()));
        match &r.input_hash {
            Some(i) => i == input && (&r.steering_hash == h || r.session_log.as_deref().is_some_and(Path::is_file)),
            None => &r.steering_hash == h,
        }
    }
}

/// A reused ledger run with the command and model that made it.
#[derive(Debug, Clone, PartialEq)]
pub struct Reused {
    /// The ledger record, its results replaced by the current assertions' on its log
    /// unless `stored`.
    pub record: RunRecord,
    pub source: String,
    pub model: Option<String>,
    /// The results are the stored ones (no test to evaluate, or the session log is gone);
    /// otherwise the current assertions were evaluated on the session log.
    pub stored: bool,
}

/// The ledger runs available for reuse. `persist: false` (config `ledger: false`) keeps
/// everything in memory: nothing is read or written.
pub struct Store {
    pub(super) root: PathBuf,
    pub(super) persist: bool,
    pub(super) records: Vec<RunRecord>,
}

impl Store {
    /// Open the ledger under `root`.
    pub fn open(root: &Path, persist: bool) -> Self {
        Store { root: root.to_path_buf(), persist, records: if persist { ledger::read(root) } else { Vec::new() } }
    }

    /// The most recent `n` runs of `arm` of `test_path` with `steering`. With `eval`, a run
    /// whose session log still exists gets the results of the test's current assertions
    /// evaluated on that log; otherwise its stored results.
    pub fn runs(&self, test_path: &Path, arm: &Arm, steering: &Steering, n: usize, eval: Option<&LogEval>) -> Vec<Reused> {
        let mut memo = HashMap::new();
        let matching: Vec<&RunRecord> = self
            .records
            .iter()
            .filter(|r| r.test_path == test_path && &r.arm == arm)
            .filter(|r| steering.matches(r, &mut memo))
            .collect();
        let skip = matching.len().saturating_sub(n);
        matching[skip..]
            .iter()
            .map(|r| {
                let mut record = (*r).clone();
                let fresh = eval.zip(r.session_log.as_deref()).and_then(|(e, log)| e.on_log(log, &r.assertions));
                let stored = fresh.is_none();
                if let Some(a) = fresh {
                    record.passed = a.iter().all(|a| a.passed);
                    record.assertions = a;
                }
                Reused { record, source: r.source.clone(), model: r.model.clone(), stored }
            })
            .collect()
    }

    /// Record one run (appended to the ledger when persistent).
    pub(super) fn add(&mut self, rec: RunRecord) -> Result<()> {
        if self.persist {
            ledger::append(&self.root, &rec)?;
        }
        self.records.push(rec);
        Ok(())
    }
}

/// The run settings a test's runs get, resolved exactly as a plain run does: config
/// `defaults:` < the test file < the CLI.
pub fn resolved_settings(config: &Config, test_opts: &TestOptions, cli: &RunSettings) -> AgentOptions {
    RunSettings::resolve(&config.defaults, &test_opts.run_settings(), cli)
}

/// What a run of `test` with `settings` sees, in parts (the ledger's `inputs`).
pub fn inputs(test: &Test, test_path: &Path, test_opts: &TestOptions, settings: &AgentOptions) -> ledger::Inputs {
    Steering::new(test, test_path, test_opts, settings.clone()).inputs(settings.model.as_deref())
}
