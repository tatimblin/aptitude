//! Profile tests on crafted session logs (no real data).

use std::io::Read;
use std::path::Path;

use serde_json::json;

use super::collect::{self, encode_dir, Sources};
use super::measure::{self, bash_execs, disagreement, Context};
use super::session::{parse_texts, Origin};
use crate::steering::{self, Load, SteeringConfig};

fn line(v: serde_json::Value) -> String {
    v.to_string()
}

fn prompt(uuid: &str, ts: &str, cwd: &str, text: &str) -> String {
    line(json!({"type":"user","uuid":uuid,"timestamp":ts,"cwd":cwd,"message":{"role":"user","content":text}}))
}

fn call(uuid: &str, ts: &str, id: &str, name: &str, input: serde_json::Value) -> String {
    line(json!({"type":"assistant","uuid":uuid,"timestamp":ts,"message":{"id":format!("m-{uuid}"),"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}}))
}

fn meta(uuid: &str, ts: &str, src: &str, text: &str) -> String {
    line(json!({"type":"user","uuid":uuid,"timestamp":ts,"isMeta":true,"sourceToolUseID":src,"message":{"role":"user","content":[{"type":"text","text":text}]}}))
}

fn result(uuid: &str, ts: &str, id: &str) -> String {
    line(json!({"type":"user","uuid":uuid,"timestamp":ts,"toolUseResult":{},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"ok"}]}}))
}

/// A session in `cwd` that loads CLAUDE.md and AGENTS.md, invokes `foo` (which opens
/// references/a.md, runs scripts/run.py and invokes `bar`), then in a second turn reads
/// references/never.md.
fn session_log(cwd: &str) -> String {
    let skill_dir = format!("{cwd}/skills/foo");
    [
        line(json!({"type":"attachment","uuid":"a1","timestamp":"2026-11-01T00:00:00.000Z","cwd":cwd,
            "attachment":{"type":"instructions","files":[
                {"path":format!("{cwd}/CLAUDE.md"),"type":"Project","content":"x".repeat(40)},
                {"path":format!("{cwd}/AGENTS.md"),"type":"Project","content":"y".repeat(80)}]}})),
        line(json!({"type":"attachment","uuid":"a2","timestamp":"2026-11-01T00:00:00.100Z",
            "attachment":{"type":"skill_listing","names":["foo","plugin:bar","plugin:other"]}})),
        prompt("u1", "2026-11-01T00:00:01.000Z", cwd, "do the foo thing"),
        call("c1", "2026-11-01T00:00:02.000Z", "t1", "Skill", json!({"skill":"foo"})),
        call("c1", "2026-11-01T00:00:02.000Z", "t1", "Skill", json!({"skill":"foo"})), // dup uuid
        result("r1", "2026-11-01T00:00:02.100Z", "t1"),
        meta("m1", "2026-11-01T00:00:02.200Z", "t1", &format!("Base directory for this skill: {skill_dir}\n\n{}", "b".repeat(400))),
        call("c2", "2026-11-01T00:00:03.000Z", "t2", "Read", json!({"file_path":format!("{skill_dir}/references/a.md")})),
        call("c3", "2026-11-01T00:00:04.000Z", "t3", "Bash", json!({"command":"python3 skills/foo/scripts/run.py --x 1"})),
        call("c4", "2026-11-01T00:00:05.000Z", "t4", "Skill", json!({"skill":"plugin:bar"})),
        meta("m2", "2026-11-01T00:00:05.200Z", "t4", &"c".repeat(80)),
        call("c5", "2026-11-01T00:00:06.000Z", "t5", "Bash", json!({"command":"git status --porcelain"})),
        prompt("u2", "2026-11-01T00:01:00.000Z", cwd, "now something else"),
        call("c6", "2026-11-01T00:01:01.000Z", "t6", "Read", json!({"file_path":format!("{skill_dir}/references/never.md")})),
        line(json!({"type":"attachment","uuid":"a3","timestamp":"2026-11-01T00:01:01.100Z",
            "attachment":{"type":"nested_memory","path":format!("{cwd}/CLAUDE.md"),"content":{"path":format!("{cwd}/CLAUDE.md"),"type":"Project","content":"x".repeat(40)}}})),
    ]
    .join("\n")
}

fn write(p: &Path, s: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(&r.join("CLAUDE.md"), "# Proj\n\nUse make.\n");
    write(&r.join("AGENTS.md"), "# Agents\n\nBe brief.\n");
    write(
        &r.join("skills/foo/SKILL.md"),
        "---\nname: foo\ndescription: does foo\n---\n# Foo\n\n## Run\n\nRun `python3 scripts/run.py --x` first.\n\n## Unused\n\nCall `--never-seen` rarely.\n",
    );
    write(&r.join("skills/foo/references/a.md"), "a\n");
    write(&r.join("skills/foo/references/never.md"), "n\n");
    write(&r.join("skills/foo/scripts/run.py"), "print(1)\n");
    d
}

#[test]
fn parse_dedupes_and_splits_turns() {
    let s = parse_texts(Path::new("s.jsonl"), Origin::User, &session_log("/w/p"), &[], 4.0);
    assert_eq!(s.cwd.as_deref(), Some("/w/p"));
    assert_eq!(s.loads.len(), 3);
    assert_eq!(s.loads[0].tokens, 10);
    assert_eq!(s.prompts.len(), 2);
    assert_eq!(s.calls.len(), 6, "duplicate uuid line read once");
    let inv = s.invocations();
    assert_eq!(inv.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(), ["foo", "plugin:bar"]);
    assert_eq!(s.base_dirs.get("t1").map(String::as_str), Some("/w/p/skills/foo"));
    assert_eq!(s.turn_after(inv[0].0), 1..5);
    assert!(s.injected["t1"] > 100);
}

#[test]
fn measures_loads_skills_and_files() {
    let r = repo();
    let root = r.path().canonicalize().unwrap();
    let cwd = root.to_string_lossy().into_owned();
    let projects = tempfile::tempdir().unwrap();
    let dir = projects.path().join(encode_dir(&cwd));
    write(&dir.join("s1.jsonl"), &session_log(&cwd));
    // A second session in a worktree that loads nothing.
    let wt = format!("{cwd}/.claude/worktrees/x");
    write(
        &projects.path().join(encode_dir(&wt)).join("s2.jsonl"),
        &prompt("z1", "2026-11-02T00:00:00.000Z", &wt, "hello"),
    );
    // An unrelated sibling dir is not read.
    write(
        &projects.path().join(format!("{}-sibling", encode_dir(&cwd))).join("s3.jsonl"),
        &session_log("/elsewhere"),
    );

    let model = steering::build(&root, &SteeringConfig::default()).unwrap();
    let skills = steering::discover::skills(&root).unwrap();
    let names: Vec<String> = skills.iter().map(|s| s.name.clone()).collect();
    let src = Sources {
        projects: projects.path().to_path_buf(),
        user: true,
        runs: false,
        sessions_glob: None,
        since: None,
        chars_per_token: 4.0,
    };
    let (sessions, g) = collect::gather(&root, &src, &names);
    assert_eq!(sessions.len(), 2);
    assert_eq!(g.user_from.len(), 2);
    let ctx = Context { root: &root, model: &model, skills: &skills, ledger: &[], sections: true };
    let p = measure::measure(&ctx, &sessions, g);

    let claude = p.loaded.iter().find(|l| l.source == "CLAUDE.md").unwrap();
    assert_eq!((claude.sessions_loaded, claude.sessions_total, claude.loads), (1, 2, 2));
    assert_eq!(claude.declared.as_deref(), Some("always"));
    assert!(claude.disagreement.as_deref().unwrap().contains("1/2"));
    let agents = p.loaded.iter().find(|l| l.source == "AGENTS.md").unwrap();
    // Root CLAUDE.md exists, so the model declares AGENTS.md on-demand; logs show it loaded.
    assert!(agents.disagreement.as_deref().unwrap().starts_with("declared on_demand"), "{:?}", agents.disagreement);

    let foo = p.skills.iter().find(|s| s.skill == "foo").unwrap();
    assert_eq!((foo.listed_sessions, foo.invoked_sessions, foo.invocations, foo.invoked_first), (1, 1, 1, 1));
    assert_eq!(foo.then_invoked.get("plugin:bar"), Some(&1));
    assert_eq!(foo.transitive_tokens, Some(20));
    assert!(p.skills.iter().all(|s| s.skill != "plugin:other"), "listed-only outside skills are counted, not listed");
    assert_eq!(p.other_listed, 1);

    let files = &p.skill_files[0];
    assert_eq!(files.invocations, 1);
    let get = |f: &str| files.files.iter().find(|r| r.path == f).unwrap();
    assert_eq!((get("skills/foo/references/a.md").opened, get("skills/foo/references/a.md").first_opened), (1, 1));
    assert_eq!(get("skills/foo/scripts/run.py").via.get("Bash-exec"), Some(&1));
    assert_eq!(get("skills/foo/references/never.md").opened, 0, "opened in a later turn only");

    let secs = p.sections.as_ref().unwrap();
    let run = secs.iter().find(|s| s.section.ends_with("Run")).unwrap();
    assert_eq!((run.hot, run.invocations), (1, 1));
    let unused = secs.iter().find(|s| s.section.ends_with("Unused")).unwrap();
    assert_eq!(unused.hot, 0);

    let text = super::render::text(&p);
    assert!(text.contains("not opened in any of 1 invocations"), "{text}");
    assert!(!text.contains("unused"));

    let out = tempfile::tempdir().unwrap();
    let pb = out.path().join("p.pb.gz");
    super::pprof::write(&p, &model, &pb).unwrap();
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(std::fs::File::open(&pb).unwrap()).read_to_end(&mut raw).unwrap();
    let s = String::from_utf8_lossy(&raw);
    for want in ["loads", "tokens", "opens", "invocations", "skills/foo/references/a.md", "skills/foo/SKILL.md#Foo/Run"] {
        assert!(s.contains(want), "pprof string table lacks {want}");
    }
}

#[test]
fn fallback_scan_matches_project_listing_or_base_dir() {
    let mk = |listing: serde_json::Value, base: Option<&str>| {
        let mut l = vec![
            prompt("u", "2026-11-01T00:00:00.000Z", "/t/aptitude-x", "hi"),
            line(json!({"type":"attachment","uuid":"a","attachment":{"type":"skill_listing","names":listing}})),
        ];
        if let Some(b) = base {
            l.push(call("c", "2026-11-01T00:00:01.000Z", "t", "Skill", json!({"skill":"foo"})));
            l.push(meta("m", "2026-11-01T00:00:02.000Z", "t", &format!("Base directory for this skill: {b}\n\nbody")));
        }
        parse_texts(Path::new("s"), Origin::Run, &l.join("\n"), &[], 4.0)
    };
    let skills = vec!["foo".to_string()];
    assert!(collect::shows_repo_skill(&mk(json!(["foo", "loop"]), None), &skills));
    assert!(!collect::shows_repo_skill(&mk(json!(["foo", "p:x"]), None), &skills), "user listing");
    assert!(collect::shows_repo_skill(&mk(json!(["p:x"]), Some("/t/aptitude-x/.claude/skills/foo")), &skills));
    assert!(!collect::shows_repo_skill(&mk(json!(["p:x"]), Some("/home/.claude/skills/foo")), &skills));
}

#[test]
fn bash_exec_targets() {
    assert_eq!(bash_execs("python3 -u scripts/a.py --x"), ["scripts/a.py"]);
    assert_eq!(bash_execs("cd skills/foo && ./scripts/b.sh 2>&1 | tail"), ["skills/foo/scripts/b.sh"]);
    assert_eq!(bash_execs("FOO=1 node /abs/c.mjs"), ["/abs/c.mjs"]);
    assert_eq!(bash_execs("uv run scripts/d.py"), ["scripts/d.py"]);
    assert!(bash_execs("git status; ls -la").is_empty());
    assert!(bash_execs("python3 $DIR/x.py").is_empty());
}

#[test]
fn since_and_disagreement() {
    assert_eq!(collect::parse_since("14d").unwrap().as_secs(), 14 * 86_400);
    assert_eq!(collect::parse_since("2w").unwrap().as_secs(), 14 * 86_400);
    assert!(collect::parse_since("x").is_err());
    assert_eq!(disagreement(&Load::Always, 3, 3, 3), None);
    assert!(disagreement(&Load::OnRead { dir: "db".into() }, 4, 4, 4).unwrap().contains("at startup in 4/4"));
    assert!(disagreement(&Load::OnDemand, 2, 1, 4).unwrap().contains("at startup in 1/4"));
    assert_eq!(disagreement(&Load::OnRead { dir: "db".into() }, 1, 0, 4), None);
    assert_eq!(disagreement(&Load::Unknown, 0, 0, 4), None);
}
