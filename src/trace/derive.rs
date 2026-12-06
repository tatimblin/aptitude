//! What the readers of a session derive from its [`Trace`].

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::{Event, Spend, TokenCounts, Trace};
use crate::ledger::Usage;

/// Add one API call's `usage` to `out`, cache writes split by
/// `cache_creation.ephemeral_{5m,1h}_input_tokens` (writes not covered count as 5m).
fn add_usage(out: &mut Usage, u: &TokenCounts) {
    out.input += u.input;
    out.cache_read += u.cache_read;
    out.output += u.output;
    out.cache_write_5m += u.cache_write_5m + u.cache_write.saturating_sub(u.cache_write_5m + u.cache_write_1h);
    out.cache_write_1h += u.cache_write_1h;
}

impl Trace {
    /// The API calls' token usage, once per message and log file. Cache writes are split by
    /// `cache_creation.ephemeral_{5m,1h}_input_tokens`; writes not covered by that split
    /// count as 5m writes.
    pub fn usage(&self) -> Usage {
        let mut out = Usage::default();
        for u in self.api_usage() {
            add_usage(&mut out, u);
        }
        out
    }

    /// What each main-log `Agent`/`Task` call spent, by its tool_use id: the API calls of the
    /// subagent it started, with every subagent that one started (at any depth) rolled in.
    ///
    /// A subagent log belongs to a call by its meta's `toolUseId`, else by the main log's
    /// result line naming it (`toolUseResult.agentId`); a nested one (depth >= 2) to its
    /// `parentAgentId`'s call. Messages a log repeats from its parent's log (same
    /// `message.id`) and `<synthetic>` messages are left out. Subagents tied to no main-log
    /// call (a slash command's own agent, a parent missing) are not in the map.
    pub fn dispatch_spend(&self) -> HashMap<String, Spend> {
        let subs = &self.subagents;
        let by_id: HashMap<&str, usize> = subs.iter().enumerate().map(|(i, s)| (s.id.as_str(), i)).collect();
        let main_calls: HashSet<&str> =
            self.calls().filter(|c| c.file == 0 && matches!(c.tool.as_str(), "Agent" | "Task")).map(|c| c.id.as_str()).collect();
        // The depth-1 subagent a subagent rolls into, following `parentAgentId`.
        let root_of = |mut i: usize| {
            let mut seen = HashSet::new();
            while let Some(p) = subs[i].parent_id.as_deref() {
                if !seen.insert(i) {
                    return None;
                }
                i = *by_id.get(p)?;
            }
            Some(i)
        };
        // The main-log call that started a depth-1 subagent.
        let call_of = |i: usize| -> Option<String> {
            let s = &subs[i];
            let id = s.tool_use_id.as_deref().filter(|id| main_calls.contains(id));
            id.or_else(|| self.agent_results.get(&s.id).map(String::as_str))
                .filter(|id| main_calls.contains(id))
                .map(String::from)
        };
        // Message ids per log, and each subagent log's parent log.
        let mut ids: HashMap<usize, HashSet<&str>> = HashMap::new();
        for e in &self.events {
            if let Event::Api(a) = e {
                if let Some(id) = a.msg_id.as_deref() {
                    ids.entry(a.file).or_default().insert(id);
                }
            }
        }
        let parent_file = |s: &super::Subagent| match s.parent_id.as_deref() {
            Some(p) => by_id.get(p).map_or(0, |&p| subs[p].file),
            None => 0,
        };
        // Log file → (call id, parent's log file, the depth-1 subagent's own log).
        let mut owner: HashMap<usize, (String, usize, bool)> = HashMap::new();
        let mut meta_model: HashMap<String, Option<&str>> = HashMap::new();
        let mut out: HashMap<String, Spend> = HashMap::new();
        for (i, s) in subs.iter().enumerate() {
            let Some(root) = root_of(i) else { continue };
            let Some(call) = call_of(root) else { continue };
            owner.insert(s.file, (call.clone(), parent_file(s), i == root));
            if i == root {
                meta_model.insert(call.clone(), s.model.as_deref());
            }
            out.entry(call).or_default().agents += 1;
        }
        let none = HashSet::new();
        for e in &self.events {
            let Event::Api(a) = e else { continue };
            let Some((call, parent, own)) = owner.get(&a.file) else { continue };
            if a.model.as_deref().is_some_and(|m| m.starts_with('<')) {
                continue;
            }
            if a.msg_id.as_deref().is_some_and(|id| ids.get(parent).unwrap_or(&none).contains(id)) {
                continue;
            }
            let sp = out.get_mut(call).expect("owned");
            sp.api_calls += 1;
            if let Some(u) = &a.usage {
                add_usage(&mut sp.usage, u);
            }
            if *own && sp.model.is_none() {
                sp.model = a.model.clone();
            }
        }
        for (call, sp) in out.iter_mut() {
            if sp.model.is_none() {
                sp.model = meta_model.get(call).copied().flatten().map(String::from);
            }
        }
        out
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

    /// Skill names listed to the main agent (the main log's `skill_listing`s; a
    /// subagent's own listing is left out), first listing order, once each.
    pub fn listed(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for e in &self.events {
            if let Event::Listing { names, file: 0 } = e {
                for n in names {
                    if !out.contains(n) {
                        out.push(n.clone());
                    }
                }
            }
        }
        out
    }

    /// The main agent's run stopped at `--max-turns` (a `max_turns_reached` in the main log).
    pub fn max_turns_reached(&self) -> bool {
        self.events.iter().any(|e| matches!(e, Event::MaxTurns { file: 0 }))
    }

    /// Hash of the skill text the main session loaded (the `Base directory for this skill:`
    /// texts of the main log, [`Trace::skill_base_texts`], minus that first line, which
    /// names the temp workspace, and minus the invocation's `ARGUMENTS:`, which are the
    /// agent's); `None` when no skill was loaded. It versions ledger records before v3
    /// (`run --stats`), so what it covers must not change: every such text counts, the
    /// injected SKILL.md bodies and any later request that repeats one alike.
    pub fn seen_context(&self) -> Option<String> {
        let loaded: Vec<&str> = self
            .skill_base_texts
            .iter()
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
