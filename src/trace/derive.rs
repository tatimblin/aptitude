//! What the readers of a session derive from its [`Trace`].

use serde_json::Value;

use super::{decode_claude::SKILL_BASE, Event, Trace};
use crate::ledger::Usage;

impl Trace {
    /// The API calls' token usage, once per message and log file. Cache writes are split by
    /// `cache_creation.ephemeral_{5m,1h}_input_tokens`; writes not covered by that split
    /// count as 5m writes.
    pub fn usage(&self) -> Usage {
        let mut out = Usage::default();
        for u in self.api_usage() {
            out.input += u.input;
            out.cache_read += u.cache_read;
            out.output += u.output;
            out.cache_write_5m += u.cache_write_5m + u.cache_write.saturating_sub(u.cache_write_5m + u.cache_write_1h);
            out.cache_write_1h += u.cache_write_1h;
        }
        out
    }

    /// Input (cached or not), cache-write and output tokens of the API calls, once per
    /// message (in the first log file that has its usage).
    pub fn total_tokens(&self) -> u64 {
        let mut seen = std::collections::HashSet::new();
        self.events
            .iter()
            .filter_map(|e| match e {
                Event::Api(a) => a.usage.as_ref().filter(|_| a.msg_id.as_ref().is_none_or(|id| seen.insert(id))),
                _ => None,
            })
            .map(|u| u.input + u.cache_write + u.cache_read + u.output)
            .sum()
    }

    fn api_usage(&self) -> impl Iterator<Item = &super::TokenCounts> {
        self.events.iter().filter_map(|e| match e {
            Event::Api(a) => a.usage.as_ref(),
            _ => None,
        })
    }

    /// Distinct assistant message ids (main session and subagents).
    pub fn api_calls(&self) -> usize {
        let ids: std::collections::HashSet<&str> = self
            .events
            .iter()
            .filter_map(|e| match e {
                Event::Api(a) => a.msg_id.as_deref(),
                _ => None,
            })
            .collect();
        ids.len()
    }

    /// The main session's model id ([`super::TraceMeta::model_id`]).
    pub fn model_id(&self) -> Option<&str> {
        self.meta.model_id.as_deref()
    }

    /// The first model id of any API call (main session or subagent) that is not a
    /// placeholder (`<synthetic>`).
    pub fn first_model_id(&self) -> Option<&str> {
        self.events.iter().find_map(|e| match e {
            Event::Api(a) => a.model.as_deref().filter(|m| !m.starts_with('<')),
            _ => None,
        })
    }

    /// The main session's first `cwd`.
    pub fn cwd(&self) -> Option<&str> {
        self.meta.cwd.as_deref()
    }

    /// `skill` inputs of the main log's `Skill` calls, in order (denied ones and repeated
    /// lines included).
    pub fn main_skill_calls(&self) -> Vec<String> {
        self.calls()
            .filter(|c| c.file == 0 && c.tool == "Skill")
            .filter_map(|c| c.input.get("skill").and_then(Value::as_str).map(String::from))
            .collect()
    }

    /// Skill names listed to the agent (`skill_listing`), first listing order, once each.
    pub fn listed(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for e in &self.events {
            if let Event::Listing { names } = e {
                for n in names {
                    if !out.contains(n) {
                        out.push(n.clone());
                    }
                }
            }
        }
        out
    }

    /// The run stopped at `--max-turns`.
    pub fn max_turns_reached(&self) -> bool {
        self.events.iter().any(|e| matches!(e, Event::MaxTurns))
    }

    /// Hash of the skill text the main session loaded (the injected `Base directory for this
    /// skill:` messages, minus that first line, which names the temp workspace, and minus
    /// the invocation's `ARGUMENTS:`, which are the agent's); `None` when no skill was
    /// loaded.
    pub fn seen_context(&self) -> Option<String> {
        let loaded: Vec<&str> = self
            .events
            .iter()
            .filter_map(|e| match e {
                Event::Injected { text, main: true, .. } if text.starts_with(SKILL_BASE) => Some(text.as_str()),
                _ => None,
            })
            .map(|t| {
                let body = t.split_once('\n').map_or("", |(_, rest)| rest);
                let body = body.rfind("\nARGUMENTS: ").map_or(body, |i| &body[..i]);
                body.trim_end()
            })
            .collect();
        if loaded.is_empty() {
            return None;
        }
        Some(crate::ledger::content_hash(&loaded, &[]))
    }
}
