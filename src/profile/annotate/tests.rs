use std::path::Path;

use serde_json::{json, Value};

use super::*;
use crate::ledger::Usage;
use crate::profile::measure::Context;
use crate::profile::session::{Origin, Session};
use crate::steering::{self, SteeringConfig};

fn call(session: &str, id: &str, requested: &str, actual: &str, at: Option<(&str, DispatchAt)>) -> DispatchCall {
    DispatchCall {
        session: PathBuf::from(session),
        id: id.into(),
        subagent_type: Some("general-purpose".into()),
        description: None,
        requested: requested.into(),
        actual: actual.into(),
        tokens: 0,
        usage: Usage::default(),
        api_calls: 0,
        agents: 0,
        at: at.map(|(p, a)| (p.to_string(), a)),
        tied: false,
    }
}

fn hit(session: &str, id: &str, shape: &str, path: &str, line: u32) -> CallHit {
    CallHit {
        session: PathBuf::from(session),
        id: id.into(),
        tool: "Bash".into(),
        shape: shape.into(),
        subagent: false,
        path: path.into(),
        line,
    }
}

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";
const HAIKU: &str = "claude-haiku-5-5";

const T_OLD: &str = "# T\n\n```\nSubagent (general-purpose):\n  description: \"Review\"\n  prompt: |\n    Review it.\n```\n";
const T_NEW: &str = "# T\n\n```\nSubagent (general-purpose):\n  description: \"Review\"\n  model: [MODEL: required]\n  prompt: |\n    Review it.\n```\n";
const S_OLD: &str = "# Par\n\n## 1. Split\n\nOne per domain.\n\n## 2. Write\n\nFocused prompts.\n\n## 3. Dispatch\n\nAll at once.\n\n## 4. Review\n\nCheck the results.\n";
const S_NEW: &str = "# Par\n\n## 1. Split\n\nOne per domain.\n\n## 2. Write\n\nFocused prompts.\n\n## 3. Dispatch\n\nAll at once.\n\nSpecify the model on each dispatch;\nan omitted model inherits the session's.\n\n## 4. Review\n\nCheck the results.\n";

const R_OLD: &str = "# Test\n\nRun the tests.\n";
const R_NEW: &str = "# Test\n\nRun the tests.\nRun `npm test` and `npm run lint` before you commit.\n";

/// Three changed files: a template whose added `model:` line the after-dispatches land on;
/// a skill whose added paragraph nothing lands on (its dispatches stay on the heading; one
/// lands on no line; one lands outside the diff); a rule whose added line only tool calls
/// land on (one call, `npm test && npm run lint`, on it twice).
fn sample() -> Annotation {
    let t = "skills/rev/t.md";
    let s = "skills/par/SKILL.md";
    let mut before = ArmInput { sessions: 3, ..Default::default() };
    let mut after = ArmInput { sessions: 3, ..Default::default() };
    for (i, sess) in ["a1", "a2"].iter().enumerate() {
        before.calls.push(call(sess, &format!("b{i}"), INHERIT, OPUS, Some((t, DispatchAt::Line(4)))));
        before.in_context.entry(PathBuf::from(sess)).or_default().insert(t.into());
    }
    before.calls.push(call("a3", "b3", INHERIT, OPUS, Some((s, DispatchAt::Line(11)))));
    before.calls.push(call("a3", "b4", INHERIT, OPUS, Some((s, DispatchAt::Line(11)))));
    before.in_context.entry(PathBuf::from("a3")).or_default().insert(s.into());
    after.calls.push(call("c1", "x1", "sonnet", SONNET, Some((t, DispatchAt::Line(6)))));
    after.calls.push(call("c2", "x2", "opus", OPUS, Some((t, DispatchAt::Line(6)))));
    after.calls.push(call("c3", "x3", "haiku", HAIKU, Some((s, DispatchAt::Line(11)))));
    after.calls.push(call("c3", "x4", "haiku", HAIKU, None));
    after.calls.push(call("c3", "x5", "haiku", HAIKU, Some(("CLAUDE.md", DispatchAt::Line(2)))));
    for (sess, p) in [("c1", t), ("c2", t), ("c3", s)] {
        after.in_context.entry(PathBuf::from(sess)).or_default().insert(p.into());
    }
    let r = "rules/test.md";
    before.hits = vec![hit("a1", "t1", "npm test", r, 3), hit("a2", "t2", "npm test", r, 3)];
    after.hits = vec![
        hit("c1", "t1", "npm test", r, 4),
        hit("c1", "t2", "npm test", r, 4),
        hit("c2", "t3", "npm test", r, 4),
        hit("c2", "t3", "npm run", r, 4),
        hit("c3", "t4", "npm test", r, 3),
    ];
    (before.traced, after.traced) = (2, 6);
    let files = [
        FileDiff { path: t.into(), old: T_OLD.into(), new: T_NEW.into() },
        FileDiff { path: s.into(), old: S_OLD.into(), new: S_NEW.into() },
        FileDiff { path: r.into(), old: R_OLD.into(), new: R_NEW.into() },
    ];
    annotate("main (abc1234)", &files, &before, &after)
}

fn rows(f: &FileAnn) -> Vec<&Row> {
    f.lines.iter().filter_map(|l| if let Line::Row(r) = l { Some(r) } else { None }).collect()
}

#[test]
fn diff_rows_number_both_sides() {
    let r = diff_rows("a\nb\nc\n", "a\nx\nc\nd\n");
    let got: Vec<(char, Option<u32>, Option<u32>, &str)> = r.iter().map(|(t, o, n, s)| (t.sign(), *o, *n, s.as_str())).collect();
    assert_eq!(
        got,
        [(' ', Some(1), Some(1), "a"), ('-', Some(2), None, "b"), ('+', None, Some(2), "x"), (' ', Some(3), Some(3), "c"), ('+', None, Some(4), "d")]
    );
}

#[test]
fn chips_name_what_was_asked_and_what_ran() {
    let c = |requested: Option<&str>, ran: &str| Chip { n: 2, requested: requested.map(String::from), ran: ran.into() }.text();
    assert_eq!(c(None, "opus"), "2× not set → opus");
    assert_eq!(c(Some("sonnet"), "sonnet"), "2× model: sonnet");
    assert_eq!(c(Some("claude-sonnet-4-5"), "sonnet"), "2× model: claude-sonnet-4-5");
    assert_eq!(c(Some("sonnet"), "opus"), "2× model: sonnet → opus");
    assert_eq!((family(OPUS), family(NO_LOG), family("gpt-x")), ("opus".into(), "no log".into(), "gpt-x".into()));
}

#[test]
fn lines_carry_each_arms_dispatches_and_marks() {
    let a = sample();
    assert_eq!(
        a.summary,
        Summary {
            sessions: (3, 3),
            dispatches: (4, 5),
            set_model: (0, 5),
            blocks: 3,
            blocks_hit: 2,
            on_changed: 2,
            unattributed: (0, 1),
            calls: (2, 6),
            calls_on_changed: 3,
        }
    );
    let paths: Vec<&str> = a.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["rules/test.md", "skills/par/SKILL.md", "skills/rev/t.md"]);

    // The rule: tool calls only; the added line is a hit, one chip per shape.
    let r = rows(&a.files[0]);
    let old = r.iter().find(|r| r.old == Some(3)).unwrap();
    assert_eq!((old.mark, old.before.text(), old.after.text()), (Mark::Attributed, "2× Bash: npm test".into(), "1× Bash: npm test".into()));
    let added = r.iter().find(|r| r.tag == Tag::Added).unwrap();
    assert_eq!((added.mark, added.after.text()), (Mark::Hit, "3× Bash: npm test, 1× Bash: npm run".into()));

    // The template: before on the header (old 4), after on the added `model:` line.
    let t = rows(&a.files[2]);
    let header = t.iter().find(|r| r.old == Some(4)).unwrap();
    assert_eq!((header.mark, header.before.text(), header.after.is_empty()), (Mark::Attributed, "2× not set → opus".into(), true));
    let model = t.iter().find(|r| r.tag == Tag::Added).unwrap();
    assert_eq!((model.new, model.mark, model.after.text()), (Some(6), Mark::Hit, "1× model: opus, 1× model: sonnet".into()));
    assert_eq!(a.files[2].in_context, (Some(2), Some(2)));

    // The skill: the heading has both arms; the paragraph is untraced; a gap collapses the top.
    let f = &a.files[1];
    assert!(matches!(f.lines[1], Line::Gap(_)), "{:?}", f.lines);
    let s = rows(f);
    let heading = s.iter().find(|r| r.new == Some(11)).unwrap();
    assert_eq!((heading.before.text(), heading.after.text()), ("2× not set → opus".into(), "1× model: haiku".into()));
    let marks: Vec<Mark> = s.iter().filter(|r| r.tag == Tag::Added).map(|r| r.mark).collect();
    assert_eq!(marks, [Mark::Untraced { first: true }, Mark::Untraced { first: false }, Mark::None]);
    // The unplaced dispatch goes under the one changed file its session had in context; the
    // one on CLAUDE.md is outside the diff.
    assert_eq!(f.notes.iter().map(Note::text).collect::<Vec<_>>(), ["after: 1× model: haiku landed on no line (in sessions with only this changed file in context)"]);
    assert_eq!(a.notes.iter().map(Note::text).collect::<Vec<_>>(), ["after: 1× model: haiku on CLAUDE.md:2, outside the diff"]);
}

/// Compare `text` with `tests/golden/<name>.txt` (`UPDATE_GOLDEN=1` writes it).
fn golden(name: &str, text: &str) {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(format!("{name}.txt"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&file, text).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&file).unwrap_or_default();
    assert!(want == text, "{name} differs from {} (UPDATE_GOLDEN=1 rewrites it):\n{text}", file.display());
}

#[test]
fn text_md_and_json_match_the_goldens() {
    let a = sample();
    golden("profile-annotate-text", &a.text());
    golden("profile-annotate-md", &a.md());
    golden("profile-annotate-json", &format!("{}\n", serde_json::to_string_pretty(&a.json()).unwrap()));
}

#[test]
fn json_names_kinds_marks_and_both_kinds_of_hits() {
    let v = sample().json();
    assert_eq!(v["base"], "main (abc1234)");
    assert_eq!(v["summary"]["tool_calls_on_steering"], json!({"before": 2, "after": 6}));
    assert_eq!(v["summary"]["after_on_changed_lines"], json!({"dispatches": 2, "tool_calls": 3}));
    let lines = &v["files"][0]["lines"];
    let added = lines.as_array().unwrap().iter().find(|l| l["kind"] == "added").unwrap();
    assert_eq!(added["new"], 4);
    assert_eq!(added["mark"], "hit");
    assert_eq!(added["after"]["tool_calls"][0], json!({"n": 3, "tool": "Bash", "shape": "npm test", "label": "Bash: npm test"}));
    assert_eq!(added["before"], json!({"dispatches": [], "tool_calls": []}));
    let skill = &v["files"][1];
    assert_eq!(skill["lines"][1], json!({"kind": "gap", "lines": skill["lines"][1]["lines"]}));
    let kinds: Vec<&str> = skill["lines"].as_array().unwrap().iter().map(|l| l["kind"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"context") && kinds.contains(&"added") && kinds.contains(&"gap"), "{kinds:?}");
    let untraced = skill["lines"].as_array().unwrap().iter().filter(|l| l["mark"] == "untraced").count();
    assert_eq!(untraced, 2);
    let header = v["files"][2]["lines"].as_array().unwrap().iter().find(|l| l["old"] == 4).unwrap();
    assert_eq!(header["before"]["dispatches"][0], json!({"n": 2, "requested": null, "ran": "opus", "label": "not set → opus"}));
    assert_eq!(skill["notes"][0]["arm"], "after");
    assert_eq!(v["notes"][0]["dispatches"][0]["label"], "model: haiku");
}

#[test]
fn md_fences_outrun_the_backticks_inside() {
    let md = sample().md();
    assert_eq!(fence_for(&[" ```".into(), "+``x``".into()]), "````");
    assert_eq!(fence_for(&["plain".into()]), "```");
    assert!(md.contains("```diff\n--- a/skills/par/SKILL.md"), "{md}");
    assert!(md.contains("! after: untraced — no dispatch or tool call attributed to lines 15–16"), "{md}");
    assert!(md.contains("+Run `npm test` and `npm run lint` before you commit.\n! after: 3× Bash: npm test, 1× Bash: npm run"), "{md}");
}

#[test]
fn svg_is_self_contained_and_deterministic() {
    let a = sample();
    let svg = a.svg();
    assert_eq!(svg, sample().svg());
    assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
    assert!(svg.trim_end().ends_with("</svg>"));
    // Palette: haiku and sonnet solid, an unset model dashed in opus violet.
    assert!(svg.contains(r##"fill="#008a17""##) && svg.contains(r##"fill="#257de0""##));
    assert!(svg.contains(r##"fill="#ffffff" stroke="#6a4ce2" stroke-width="1.3" stroke-dasharray="3 2""##));
    assert!(svg.contains("untraced:\u{a0}nothing\u{a0}attributed"));
    // Tool calls: grey, square-cornered chips.
    assert!(svg.contains(r##"rx="3" fill="#f6f8fa" stroke="#8c959f""##));
    assert!(svg.contains("Bash:\u{a0}npm\u{a0}test"));
    assert!(!svg.contains("<script") && !svg.contains("href="));
}

// ---- end to end: before attributed against the base text, after against the new one ------

struct Log {
    lines: Vec<String>,
    n: u32,
    cwd: String,
}

impl Log {
    fn new(cwd: &str) -> Self {
        Log { lines: Vec::new(), n: 0, cwd: cwd.to_string() }
    }
    fn push(&mut self, mut v: Value) {
        self.n += 1;
        v["timestamp"] = json!(format!("2026-11-01T00:00:{:02}.000Z", self.n));
        v["uuid"] = json!(format!("u{}", self.n));
        v["cwd"] = json!(self.cwd);
        self.lines.push(v.to_string());
    }
    fn call(&mut self, id: &str, name: &str, input: Value, result: &str) {
        self.push(json!({"type":"assistant","message":{"id":format!("msg-{id}"),"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}}));
        self.push(json!({"type":"user","toolUseResult":{},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":result,"is_error":false}]}}));
    }
    fn invoke(&mut self, id: &str, base: &str) {
        self.call(id, "Skill", json!({"skill":"rev"}), "Launching skill: rev");
        let file = std::fs::read_to_string(format!("{base}/SKILL.md")).unwrap();
        let body = crate::profile::session::skill_body(&file);
        self.push(json!({"type":"user","isMeta":true,"sourceToolUseID":id,"message":{"role":"user","content":[{"type":"text","text":format!("Base directory for this skill: {base}\n\n{body}")}]}}));
    }
    fn session(&self, path: &str, subs: &[crate::trace::SubagentLog]) -> Session {
        let t = crate::trace::decode_claude(&self.lines.join("\n"), Some(subs));
        Session::from_trace(&t, Path::new(path), Origin::User, 4.0)
    }
}

fn subagent(id: &str, call: &str, model: &str) -> crate::trace::SubagentLog {
    let line = json!({"type":"assistant","message":{"id":format!("msg-{id}"),"model":model,"usage":{"input_tokens":10,"output_tokens":1}}});
    crate::trace::SubagentLog { id: id.into(), tool_use_id: Some(call.into()), text: format!("{line}\n"), ..Default::default() }
}

const SKILL: &str = "---\nname: rev\ndescription: reviews\n---\n# Rev\n\nDispatch a `general-purpose` subagent with [t.md](t.md).\nRun `npm test` first.\n";

fn tree(template: &str) -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let r = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(r.join("skills/rev")).unwrap();
    std::fs::write(r.join("skills/rev/SKILL.md"), SKILL).unwrap();
    std::fs::write(r.join("skills/rev/t.md"), template).unwrap();
    (d, r)
}

/// One session in `root`: invoke the skill, read the template, dispatch (with `model`).
fn session(root: &Path, name: &str, model: Option<&str>, ran: &str) -> Session {
    let r = root.to_string_lossy().into_owned();
    let mut l = Log::new(&r);
    l.invoke("s1", &format!("{r}/skills/rev"));
    l.call("b1", "Bash", json!({"command":"npm test -- --ci && ls"}), "ok");
    l.call("r1", "Read", json!({"file_path":format!("{r}/skills/rev/t.md")}), "");
    let mut input = json!({"subagent_type":"general-purpose","prompt":"p"});
    if let Some(m) = model {
        input["model"] = json!(m);
    }
    l.call("a1", "Agent", input, "done");
    l.session(name, &[subagent("x1", "a1", ran)])
}

fn arm(root: &Path, sessions: &[Session]) -> ArmInput {
    let model = steering::build(root, &SteeringConfig::default()).unwrap();
    let skills = steering::discover::skills(root).unwrap();
    let ctx = Context { root, model: &model, skills: &skills, ledger: &[] };
    ArmInput::of(crate::profile::attrib::attribute(&ctx, sessions), sessions.len(), in_context(&ctx, sessions))
}

#[test]
fn before_lands_on_the_base_text_after_on_the_working_tree() {
    let (_b, base) = tree(T_OLD);
    let (_n, new) = tree(T_NEW);
    let before = arm(&base, &[session(&base, "a.jsonl", None, OPUS)]);
    let after = arm(&new, &[session(&new, "b.jsonl", Some("sonnet"), SONNET)]);
    let files = [FileDiff { path: "skills/rev/t.md".into(), old: T_OLD.into(), new: T_NEW.into() }];
    let a = annotate("main (abc1234)", &files, &before, &after);
    let r = rows(&a.files[0]);
    let header = r.iter().find(|r| r.old == Some(4)).unwrap();
    assert_eq!(header.before.text(), "1× not set → opus");
    let added = r.iter().find(|r| r.tag == Tag::Added).unwrap();
    assert_eq!((added.new, added.after.text(), added.mark), (Some(6), "1× model: sonnet".into(), Mark::Hit));
    assert_eq!(a.files[0].in_context, (Some(1), Some(1)));
    // The Bash call lands on the skill's `npm test` line, by its shape (`ls` lands nowhere);
    // the Read of the template on the line linking it.
    let h: Vec<(&str, u32, &str, &str)> = after.hits.iter().map(|h| (h.path.as_str(), h.line, h.tool.as_str(), h.shape.as_str())).collect();
    assert_eq!(h, [("skills/rev/SKILL.md", 8, "Bash", "npm test"), ("skills/rev/SKILL.md", 7, "Read", "skills/rev/t.md")]);
    assert_eq!(a.summary.calls.1, after.traced);
    assert_eq!((a.summary.set_model, a.summary.blocks_hit, a.summary.on_changed), ((0, 1), 1, 1));
}
