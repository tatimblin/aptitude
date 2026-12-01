//! Reading one run's session: was the skill triggered, which other skills ran, what was
//! listed, and how many tokens it cost. Facts per `tests/fixtures/claude-2.1.332/FACTS.md`.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::parser::{ToolCall, ToolOutcome};

/// The 15 bundled built-in skills Claude Code 2.1.332 lists under
/// `--setting-sources project` (FACTS.md section 1).
pub const BUILTIN_SKILLS: &[&str] = &[
    "dataviz",
    "update-config",
    "keybindings-help",
    "code-review",
    "simplify",
    "fewer-permission-prompts",
    "claude-approvals",
    "loop",
    "schedule",
    "claude-api",
    "workflow-authoring",
    "run",
    "plugin-authoring",
    "init",
    "security-review",
];

/// Whether a `Skill` tool call's `skill` param names `name`: equal, or `<plugin>:<name>`.
pub fn skill_matches(param: &str, name: &str) -> bool {
    param == name || param.strip_suffix(name).is_some_and(|p| p.ends_with(':'))
}

/// What one run's session shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEvidence {
    /// The skill under test was invoked: a Skill tool call that was not denied, or a Read
    /// of its SKILL.md that succeeded (or whose outcome is unknown).
    pub triggered: bool,
    /// Every `skill` param of `Skill` tool calls that were not denied, in order.
    pub skills_invoked: Vec<String>,
    /// Skill names from the `skill_listing` attachments, in order, deduplicated.
    pub listed: Vec<String>,
    /// Tokens used (input + cache creation + cache read + output), deduplicated by message id.
    pub tokens: u64,
    /// The run hit `--max-turns` (a normal stop, not a failure).
    pub max_turns_reached: bool,
}

impl RunEvidence {
    /// Skills invoked other than `name`.
    pub fn competitors<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.skills_invoked.iter().map(String::as_str).filter(move |s| !skill_matches(s, name))
    }
}

/// Analyze a run: `calls` are the parsed tool calls, `log` the raw session JSONL.
pub fn analyze(calls: &[ToolCall], log: &str, name: &str) -> RunEvidence {
    let skill_md_suffix = format!(".claude/skills/{name}/SKILL.md");
    let mut ev = RunEvidence::default();
    for call in calls {
        match call.name.as_str() {
            _ if call.is_denied() => {}
            "Skill" => {
                if let Some(s) = call.params.get("skill").and_then(Value::as_str) {
                    if skill_matches(s, name) {
                        ev.triggered = true;
                    }
                    ev.skills_invoked.push(s.to_string());
                }
            }
            "Read" => {
                let path = call.params.get("file_path").and_then(Value::as_str).unwrap_or("");
                if path.ends_with(&skill_md_suffix) && call.outcome != Some(ToolOutcome::Error) {
                    ev.triggered = true;
                }
            }
            _ => {}
        }
    }
    let log = scan_log(log);
    ev.listed = log.listed;
    ev.tokens = log.tokens;
    ev.max_turns_reached = log.max_turns_reached;
    ev
}

/// Facts read straight from the session JSONL.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LogScan {
    pub listed: Vec<String>,
    pub tokens: u64,
    pub max_turns_reached: bool,
}

/// Scan session JSONL for skill listings, usage and max-turns. Unknown and malformed lines
/// are skipped.
pub(crate) fn scan_log(log: &str) -> LogScan {
    let mut out = LogScan::default();
    let mut seen_listed = HashSet::new();
    let mut seen_msgs = HashSet::new();
    for line in log.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        match v.get("type").and_then(Value::as_str) {
            Some("attachment") => {
                let att = &v["attachment"];
                match att.get("type").and_then(Value::as_str) {
                    Some("skill_listing") => {
                        for n in att["names"].as_array().into_iter().flatten() {
                            if let Some(n) = n.as_str() {
                                if seen_listed.insert(n.to_string()) {
                                    out.listed.push(n.to_string());
                                }
                            }
                        }
                    }
                    Some("max_turns_reached") => out.max_turns_reached = true,
                    _ => {}
                }
            }
            Some("assistant") => {
                let msg = &v["message"];
                let Some(usage) = msg.get("usage") else { continue };
                if let Some(id) = msg.get("id").and_then(Value::as_str) {
                    if !seen_msgs.insert(id.to_string()) {
                        continue;
                    }
                }
                out.tokens += [
                    "input_tokens",
                    "cache_creation_input_tokens",
                    "cache_read_input_tokens",
                    "output_tokens",
                ]
                .iter()
                .filter_map(|k| usage.get(k).and_then(Value::as_u64))
                .sum::<u64>();
            }
            _ => {}
        }
    }
    out
}

/// Total tokens of a session log, deduplicated by `message.id`.
pub fn session_tokens(log: &str) -> u64 {
    scan_log(log).tokens
}

/// The listed names that are Claude Code built-ins.
pub fn builtins_in(listed: &[String]) -> Vec<String> {
    listed.iter().filter(|n| BUILTIN_SKILLS.contains(&n.as_str())).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fixture(rel: &str) -> String {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(rel);
        std::fs::read_to_string(p).unwrap()
    }

    fn calls(rel: &str) -> Vec<ToolCall> {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(rel);
        crate::parser::parse_jsonl_file(&p).unwrap()
    }

    #[test]
    fn detects_invoke() {
        let rel = "claude-2.1.332/skills/invoke.jsonl";
        let ev = analyze(&calls(rel), &fixture(rel), "demo-greeter");
        assert!(ev.triggered);
        assert_eq!(ev.skills_invoked, vec!["demo-greeter"]);
        assert_eq!(ev.competitors("demo-greeter").count(), 0);
        assert!(!ev.max_turns_reached);
        assert!(ev.tokens > 0);

        let other = analyze(&calls(rel), &fixture(rel), "something-else");
        assert!(!other.triggered);
        assert_eq!(other.competitors("something-else").collect::<Vec<_>>(), vec!["demo-greeter"]);
    }

    #[test]
    fn max_turns_is_a_normal_stop() {
        let rel = "claude-2.1.332/skills/invoke-max-turns.jsonl";
        let ev = analyze(&calls(rel), &fixture(rel), "demo-greeter");
        assert!(ev.triggered && ev.max_turns_reached);
    }

    #[test]
    fn listing_project_names_and_builtins() {
        let ev = analyze(&[], &fixture("claude-2.1.332/skills/listing-project.jsonl"), "x");
        assert_eq!(ev.listed.len(), 16);
        assert_eq!(ev.listed[0], "demo-greeter");
        let b = builtins_in(&ev.listed);
        assert_eq!(b.len(), 15);
        assert!(!b.contains(&"demo-greeter".to_string()));
    }

    #[test]
    fn listing_default_has_plugin_names() {
        let ev = analyze(&[], &fixture("claude-2.1.332/skills/listing-default.jsonl"), "x");
        assert_eq!(ev.listed.len(), 101);
        assert!(ev.listed.iter().any(|n| n.contains(':')));
        assert_eq!(builtins_in(&ev.listed).len(), 15);
    }

    #[test]
    fn plugin_name_matching() {
        assert!(skill_matches("greeter", "greeter"));
        assert!(skill_matches("acme:greeter", "greeter"));
        assert!(!skill_matches("acme-greeter", "greeter"));
        assert!(!skill_matches("greeter2", "greeter"));
        assert!(!skill_matches("acme:greeter2", "greeter"));
    }

    #[test]
    fn read_of_skill_md_counts() {
        let c = ToolCall::new(
            "Read",
            serde_json::json!({"file_path": "/w/.claude/skills/greeter/SKILL.md"}),
            "t",
        );
        assert!(analyze(&[c], "", "greeter").triggered);
    }

    #[test]
    fn denied_skill_and_failed_skill_md_read_do_not_trigger() {
        let with = |name: &str, params: serde_json::Value, outcome| ToolCall {
            outcome: Some(outcome),
            ..ToolCall::new(name, params, "t")
        };
        let skill = serde_json::json!({"skill": "greeter"});
        let md = serde_json::json!({"file_path": "/w/.claude/skills/greeter/SKILL.md"});
        for c in [
            with("Skill", skill.clone(), ToolOutcome::Denied),
            with("Read", md.clone(), ToolOutcome::Denied),
            with("Read", md.clone(), ToolOutcome::Error),
        ] {
            let ev = analyze(std::slice::from_ref(&c), "", "greeter");
            assert!(!ev.triggered, "{c:?}");
            assert!(ev.skills_invoked.is_empty(), "{c:?}");
        }
        assert!(analyze(&[with("Skill", skill, ToolOutcome::Success)], "", "greeter").triggered);
        assert!(analyze(&[with("Read", md, ToolOutcome::Success)], "", "greeter").triggered);
    }

    #[test]
    fn tokens_dedupe_by_message_id() {
        // msg_A (repeated): 2+100+1000+10; msg_B: 3+0+2000+5.
        assert_eq!(session_tokens(&fixture("trigger/usage-dedupe.jsonl")), 1112 + 2008);
        // usage.jsonl: one line, 2 + 11782 + 11416 + 142.
        assert_eq!(session_tokens(&fixture("claude-2.1.332/load/usage.jsonl")), 23342);
    }
}
