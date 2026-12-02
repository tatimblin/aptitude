use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use super::*;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn read(rel: &str) -> Trace {
    read_claude(&fixtures().join(rel), Duration::ZERO).unwrap()
}

/// Every session log under `tests/fixtures` (main logs only).
fn all_logs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in walkdir::WalkDir::new(fixtures()).into_iter().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "jsonl") && !p.to_string_lossy().contains("/subagents/") {
            out.push(p.to_path_buf());
        }
    }
    out.sort();
    assert!(out.len() > 20, "{out:?}");
    out
}

fn call<'a>(t: &'a Trace, id: &str) -> &'a Call {
    t.calls().find(|c| c.id == id).unwrap_or_else(|| panic!("no call {id}"))
}

#[test]
fn outcomes_are_joined_with_who_decided_and_why() {
    let t = read("claude-2.1.332/outcomes/11111111-0000-4000-8000-000000000001.jsonl");
    assert_eq!(t.meta.agent, "claude");
    assert_eq!(t.meta.session_id.as_deref(), Some("11111111-0000-4000-8000-000000000001"));
    assert_eq!(t.meta.agent_version.as_deref(), Some("2.1.332"));
    assert_eq!(t.cwd(), Some("/w/proj"));
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    let status = |id| call(&t, id).outcome.as_ref().map(|o| o.status);
    assert_eq!(status("toolu_read"), Some(ToolOutcome::Success));
    assert_eq!(status("toolu_bash_fail"), Some(ToolOutcome::Error));
    assert_eq!(status("toolu_write_denied"), Some(ToolOutcome::Denied));
    assert_eq!(status("toolu_edit_denied"), Some(ToolOutcome::Denied));
    assert_eq!(status("toolu_glob_noresult"), None);
    let denied = call(&t, "toolu_write_denied").outcome.as_ref().unwrap();
    assert!(!denied.text.is_empty());
    // No subagents/ directory: the sidechain Grep is a subagent's call.
    let names = |t: &Trace| t.tool_calls().unwrap().into_iter().map(|c| c.name).collect::<Vec<_>>();
    assert_eq!(names(&t), ["Read", "Bash", "Write", "Edit", "Grep", "Bash", "Glob"]);
    assert!(t.calls().any(|c| c.sidechain && c.actor.is_some()));
    // With one, it repeats a subagent log's call: a call of the trace, not of the assertions'.
    let text = std::fs::read_to_string(t.meta.path.as_ref().unwrap()).unwrap();
    let t = decode_claude(&text, Some(&[]));
    assert!(t.calls().any(|c| c.sidechain));
    assert_eq!(names(&t), ["Read", "Bash", "Write", "Edit", "Bash", "Glob"]);
}

#[test]
fn subagent_logs_are_tagged_and_merged() {
    let t = read("claude-2.1.332/subagents/22222222-0000-4000-8000-000000000002.jsonl");
    assert!(t.meta.subagents_dir);
    let calls = t.tool_calls().unwrap();
    let agents: Vec<Option<(&str, u32)>> =
        calls.iter().map(|c| c.agent.as_ref().map(|a| (a.agent_type.as_str(), a.depth))).collect();
    assert!(agents.iter().any(Option::is_none));
    assert!(agents.iter().any(|a| matches!(a, Some((_, 2)))));
    // Sorted by timestamp.
    assert!(calls.windows(2).all(|w| w[0].timestamp <= w[1].timestamp || w[1].timestamp.is_empty()));
    // Subagent API calls count, but the main session's model is the main session's.
    assert!(t.api_calls() > t.events.iter().filter(|e| matches!(e, Event::Api(a) if a.file == 0)).count());
}

#[test]
fn listing_injection_and_max_turns() {
    let t = read("claude-2.1.332/skills/invoke-max-turns.jsonl");
    assert!(t.max_turns_reached());
    assert!(!read("claude-2.1.332/skills/listing-project.jsonl").listed().is_empty());
    assert!(t.events.iter().any(|e| matches!(e, Event::Injected { .. })));
    assert!(t.seen_context().is_some());
    assert!(!read("claude-2.1.332/skills/listing-default.jsonl").max_turns_reached());
}

#[test]
fn usage_once_per_message() {
    let t = read("trigger/usage-dedupe.jsonl");
    assert_eq!(t.total_tokens(), 1112 + 2008);
    assert_eq!(read("claude-2.1.332/load/usage.jsonl").total_tokens(), 23342);
}

#[test]
fn loads_are_main_log_only_and_keep_their_text() {
    let t = read("claude-2.1.332/load/nested-on-read.jsonl");
    let loads: Vec<&Load> = t.events.iter().filter_map(|e| if let Event::Load(l) = e { Some(l) } else { None }).collect();
    assert!(loads.iter().any(|l| l.how == LoadHow::Nested));
    for l in loads.iter().filter(|l| !l.text.is_empty()) {
        assert_eq!(t.texts.get(&text_hash(&l.text)), Some(&l.text));
    }
}

fn line(v: Value) -> String {
    format!("{v}\n")
}

fn tool_use(uuid: &str, id: &str, name: &str, input: Value) -> String {
    line(json!({"type":"assistant","uuid":uuid,"timestamp":"t","message":{"id":format!("m-{uuid}"),"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}}))
}

#[test]
fn main_skill_calls_keep_order_and_repeats_but_not_subagents() {
    let s = |u: &str, id: &str, skill: &str| tool_use(u, id, "Skill", json!({"skill": skill}));
    let main = format!("{}{}{}", s("u1", "a", "notes"), s("u1", "a", "notes"), s("u2", "b", "plan"));
    let sub = SubagentLog { id: "x".into(), text: s("u3", "c", "other"), ..Default::default() };
    let t = decode_claude(&main, Some(&[sub]));
    assert_eq!(t.main_skill_calls(), ["notes", "notes", "plan"]);
}

#[test]
fn a_message_repeated_in_a_subagent_log() {
    let msg = |id: &str| {
        line(json!({"type":"assistant","message":{"id":id,"model":"claude-x","usage":{"input_tokens":10,"output_tokens":5}}}))
    };
    let sub = SubagentLog { id: "s".into(), text: msg("m1") + &msg("m2"), ..Default::default() };
    let t = decode_claude(&(msg("m1") + &msg("m1")), Some(&[sub]));
    // Usage counts it once per log, tokens and API calls once.
    assert_eq!(t.usage().input, 30);
    assert_eq!(t.total_tokens(), 30);
    assert_eq!(t.api_calls(), 2);
}

#[test]
fn who_decided_comes_from_the_first_result_line_that_says() {
    let result = |uuid: &str, decision: Value| {
        line(json!({"type":"user","uuid":uuid,"permissionDecision":decision,
            "message":{"content":[{"type":"tool_result","tool_use_id":"b","content":"ok"}]}}))
    };
    let log = tool_use("u1", "b", "Bash", json!({"command":"ls"}))
        + &result("u2", Value::Null)
        + &result("u3", json!({"decision":"accept","source":"user_temporary"}));
    let t = decode_claude(&log, Some(&[]));
    assert_eq!(call(&t, "b").outcome.as_ref().unwrap().decided_by, Some(DecidedBy::UserOnce));
}

#[test]
fn repeated_lines_are_marked_not_dropped() {
    let a = tool_use("u1", "x", "Bash", json!({"command":"ls"}));
    let log = format!("{a}{a}{}", tool_use("u2", "x", "Bash", json!({"command":"ls"})));
    let t = decode_claude(&log, Some(&[]));
    let repeats: Vec<bool> = t.calls().map(|c| c.repeat).collect();
    assert_eq!(repeats, [false, true, true]);
    assert_eq!(t.tool_calls().unwrap().len(), 3);
    assert_eq!(t.api_calls(), 2);
}

#[test]
fn reason_codes_are_refined_once() {
    let log = tool_use("u1", "w", "WebSearch", json!({}))
        + &line(json!({"type":"user","uuid":"u2","permissionDecision":{"decision":"reject","source":"config","reasonCode":"unknown"},
            "message":{"content":[{"type":"tool_result","tool_use_id":"w","is_error":true,
            "content":[{"type":"text","text":"Claude requested permissions to use WebSearch, but you haven't granted it yet."}]}]}}));
    let t = decode_claude(&log, Some(&[]));
    let o = call(&t, "w").outcome.clone().unwrap();
    assert_eq!(o.status, ToolOutcome::Denied);
    assert_eq!(o.decided_by, Some(DecidedBy::Config));
    assert_eq!(o.reason_code.as_deref(), Some("unknown:not-granted"));
}

#[test]
fn bad_lines_are_errors_but_a_partial_last_line_is_not() {
    let good = tool_use("u1", "a", "Read", json!({}));
    let partial = format!("{good}{{\"type\":\"user\",\"mess");
    assert!(decode_claude(&partial, Some(&[])).errors.is_empty());
    let bad = format!("{{not json\n{good}");
    let t = decode_claude(&bad, Some(&[]));
    assert_eq!(t.errors.len(), 1);
    assert!(t.tool_calls().is_err());
    // The profile still reads what it can.
    assert_eq!(t.calls().count(), 1);
}

#[test]
fn kiro_calls_make_a_trace_without_outcomes() {
    let calls = vec![crate::parser::ToolCall::new("fs_read", json!({"path":"/a"}), "t")];
    let t = Trace::from_calls("kiro", &calls);
    let back = t.tool_calls().unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].id, None);
    assert!(back[0].outcome.is_none());
}

#[test]
fn decided_by_reads_every_source() {
    let d = |pd: Value| DecidedBy::of_line(&json!({ "permissionDecision": pd }));
    assert_eq!(d(json!({"decision":"accept","source":"config","reasonType":"rule"})), Some(DecidedBy::Config));
    assert_eq!(d(json!({"decision":"reject","source":"config","reasonCode":"bashMiss:too-complex"})), Some(DecidedBy::Config));
    assert_eq!(d(json!({"decision":"accept","source":"user_temporary"})), Some(DecidedBy::UserOnce));
    assert_eq!(d(json!({"decision":"accept","source":"user_temporary","grantScope":"once"})), Some(DecidedBy::UserOnce));
    assert_eq!(d(json!({"decision":"accept","source":"user_temporary","grantScope":"session"})), Some(DecidedBy::UserSession));
    assert_eq!(d(json!({"decision":"accept","source":"user_permanent"})), Some(DecidedBy::UserPermanent));
    assert_eq!(d(json!({"decision":"reject","source":"user_reject"})), Some(DecidedBy::UserReject));
    assert_eq!(d(json!({"decision":"reject","source":"user_abort"})), Some(DecidedBy::UserReject));
    assert_eq!(d(json!({"decision":"reject","source":"hook","reasonType":"hook"})), Some(DecidedBy::Hook));
    assert_eq!(d(json!({"decision":"accept","source":"martian"})), None);
    assert_eq!(DecidedBy::of_line(&json!({"type":"user"})), None);
    assert!(DecidedBy::UserSession.is_user_approval() && !DecidedBy::UserReject.is_user_approval());
    assert_eq!(serde_json::to_string(&DecidedBy::UserOnce).unwrap(), "\"user_once\"");
}

#[test]
fn read_results_give_the_file_text_and_its_first_line() {
    use decode_claude::read_result;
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

/// The trace gives every fixture log the same answers as the readers it replaced.
#[cfg(feature = "yaml")]
#[test]
fn equivalent_to_the_old_readers_on_every_fixture() {
    for p in all_logs() {
        let text = std::fs::read_to_string(&p).unwrap();
        let t = read_claude(&p, Duration::ZERO).unwrap();
        let name = p.display().to_string();
        assert_eq!(t.model_id().map(String::from), crate::ledger::model_of_log(&text), "{name}");
        assert_eq!(Some(t.usage()), crate::ledger::Usage::from_session(&p), "{name}");
        assert_eq!(t.total_tokens(), crate::trigger::session_tokens(&text), "{name}");
        let scan = crate::trigger::detect::scan_log(&text);
        assert_eq!((t.listed(), t.max_turns_reached()), (scan.listed, scan.max_turns_reached), "{name}");
        let old = crate::agents::AgentHarness::new().parse_session_file(Some(crate::agents::AgentType::Claude), &p);
        match (old, t.tool_calls()) {
            (Ok(a), Ok(b)) => assert_eq!(serde_json::to_value(a).unwrap(), serde_json::to_value(b).unwrap(), "{name}"),
            (Err(_), Err(_)) => {}
            (a, b) => panic!("{name}: {:?} vs {:?}", a.map(|v| v.len()), b.map(|v| v.len())),
        }
        if let Some(read) = crate::stats::LogRead::open(&p) {
            assert_eq!(read.workdir.as_ref().map(|w| w.to_string_lossy().into_owned()), t.meta.cwd, "{name}");
        }
    }
}
