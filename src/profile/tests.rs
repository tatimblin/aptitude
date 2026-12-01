//! Profile tests on crafted session logs (no real data).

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
    write(&r.join("skills/foo/scripts/__pycache__/run.cpython-314.pyc"), "\0");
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

fn sources(projects: &Path, user: bool, runs: bool) -> Sources {
    Sources { projects: projects.to_path_buf(), user, runs, sessions_glob: None, since: None, chars_per_token: 4.0 }
}

fn profile_of(root: &Path, sessions: &[super::session::Session], g: collect::Gathered) -> measure::Profile {
    let model = steering::build(root, &SteeringConfig::default()).unwrap();
    let skills = steering::discover::skills(root).unwrap();
    let ctx = Context { root, model: &model, skills: &skills, ledger: &[] };
    measure::measure(&ctx, sessions, g)
}

#[test]
fn static_view_without_sessions() {
    let r = repo();
    let root = r.path().canonicalize().unwrap();
    let p = profile_of(&root, &[], Default::default());
    assert_eq!(p.sessions.total, 0);
    assert!(p.skill_files.is_empty());
    let claude = p.sources.iter().find(|s| s.source == "CLAUDE.md").unwrap();
    assert_eq!((claude.kind.as_deref(), claude.load.as_deref()), (Some("claude_md"), Some("always")));
    assert!(claude.measured.is_none());
    assert_eq!(p.sources[0].source, "CLAUDE.md", "always-loaded first");
    let foo = p.skills.iter().find(|s| s.skill == "foo").unwrap();
    assert!(foo.listing_tokens.unwrap() > 0 && foo.body_tokens.unwrap() > 0);
    assert_eq!((foo.md_files, foo.other_files), (2, 1), "__pycache__ is not counted");
    assert!(foo.measured.is_none());
    assert!(p.totals.from_listings > 0);

    let text = super::render::text(&p);
    assert!(text.contains(": static view"), "{text}");
    assert!(!text.contains("loaded in") && !text.contains("skill files"), "{text}");
    assert!(text.ends_with("from skill listings)\n"), "{text}");
    let json = serde_json::to_value(&p).unwrap();
    assert!(json.get("items").is_none() && json["skills"][0].get("measured").is_none());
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

    let (sessions, g) = collect::gather(&root, &sources(projects.path(), true, false));
    assert_eq!(sessions.len(), 2);
    assert_eq!(g.user_from.len(), 2);
    let p = profile_of(&root, &sessions, g);

    let claude = p.sources.iter().find(|l| l.source == "CLAUDE.md").unwrap();
    let m = claude.measured.as_ref().unwrap();
    assert_eq!((m.sessions_loaded, m.loads), (1, 2));
    assert_eq!(claude.load.as_deref(), Some("always"));
    assert!(m.disagreement.as_deref().unwrap().contains("1/2"));
    let agents = p.sources.iter().find(|l| l.source == "AGENTS.md").unwrap();
    // Root CLAUDE.md exists, so the model declares AGENTS.md on-demand; logs show it loaded.
    let d = agents.measured.as_ref().unwrap().disagreement.as_deref().unwrap();
    assert!(d.starts_with("declared on_demand"), "{d}");

    let foo = p.skills.iter().find(|s| s.skill == "foo").unwrap();
    let fm = foo.measured.as_ref().unwrap();
    assert_eq!((fm.listed_sessions, fm.invoked_sessions, fm.invocations, fm.invoked_first), (1, 1, 1, 1));
    assert_eq!(fm.then_invoked.get("plugin:bar"), Some(&1));
    assert_eq!(fm.transitive_tokens, Some(20));
    assert!(foo.body_tokens.is_some(), "static columns kept");
    assert!(p.skills.iter().all(|s| s.skill != "plugin:other"), "listed-only outside skills are counted, not listed");
    assert_eq!(p.other_listed, 1);

    let files = &p.skill_files[0];
    assert_eq!(files.invocations, 1);
    let get = |f: &str| files.files.iter().find(|r| r.path == f);
    assert_eq!(get("skills/foo/references/a.md").map(|r| (r.opened, r.first_opened)), Some((1, 1)));
    assert_eq!(get("skills/foo/scripts/run.py").unwrap().via.get("Bash-exec"), Some(&1));
    assert_eq!(get("skills/foo/references/never.md").unwrap().opened, 0, "opened in a later turn only");
    assert!(get("skills/foo/SKILL.md").is_none(), "SKILL.md is never listed as not opened");
    assert!(files.files.iter().all(|r| !r.path.contains("__pycache__")));

    let text = super::render::text(&p);
    assert!(text.contains("not opened in any of 1 invocations: skills/foo/references/never.md"), "{text}");
    assert!(!text.contains("SKILL.md, ") && !text.contains(".pyc"), "{text}");
    assert!(text.contains("loaded in"), "{text}");

    let model = steering::build(&root, &SteeringConfig::default()).unwrap();
    let files_view = super::render::files(&p, &model);
    assert!(files_view.contains("opened in 1/1 invocations"), "{files_view}");
    assert!(files_view.contains("invoked 1 times"), "{files_view}");
    assert!(files_view.contains("loaded in 1/2 sessions"), "{files_view}");
}

#[test]
fn altered_arms_do_not_count_toward_load_notes() {
    let r = repo();
    let root = r.path().canonicalize().unwrap();
    let cwd = root.to_string_lossy().into_owned();
    let projects = tempfile::tempdir().unwrap();
    let dir = projects.path().join(encode_dir(&cwd));
    write(&dir.join("s1.jsonl"), &session_log(&cwd));
    write(&dir.join("s2.jsonl"), &prompt("z1", "2026-11-02T00:00:00.000Z", &cwd, "hello"));
    let (mut sessions, g) = collect::gather(&root, &sources(projects.path(), true, false));
    // The session that loads nothing is a without-context arm: CLAUDE.md is not "declared
    // always; loaded in 1/2".
    sessions.iter_mut().find(|s| s.path.ends_with("s2.jsonl")).unwrap().altered = true;
    let p = profile_of(&root, &sessions, g);
    let m = p.sources.iter().find(|l| l.source == "CLAUDE.md").unwrap().measured.clone().unwrap();
    assert_eq!(m.sessions_loaded, 1);
    assert_eq!(m.disagreement, None);
}

#[test]
fn fallback_scan_keeps_sessions_under_the_repo() {
    let r = repo();
    let root = r.path().canonicalize().unwrap();
    let cwd = root.to_string_lossy().into_owned();
    let projects = tempfile::tempdir().unwrap();
    // A session in a subdirectory of the repo: picked up by the fallback.
    let sub = format!("{cwd}/skills/foo");
    write(&projects.path().join(encode_dir(&sub)).join("a.jsonl"), &session_log(&sub));
    // A temp workspace that installs a skill of the same name: not under the repo.
    let tmp = "/tmp/aptitude-abc";
    write(&projects.path().join(encode_dir(tmp)).join("b.jsonl"), &session_log(tmp));
    // A sibling whose encoded name shares the prefix but whose cwd is elsewhere.
    write(
        &projects.path().join(format!("{}-x", encode_dir(&cwd))).join("c.jsonl"),
        &session_log(&format!("{cwd}-x")),
    );
    let (sessions, g) = collect::gather(&root, &sources(projects.path(), false, true));
    assert_eq!(g.runs_from.as_deref(), Some("fallback-scan"));
    assert_eq!(sessions.len(), 1, "{:?}", sessions.iter().map(|s| &s.cwd).collect::<Vec<_>>());
    assert_eq!(sessions[0].cwd.as_deref(), Some(sub.as_str()));
    assert_eq!(sessions[0].origin, Origin::Run);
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

#[cfg(unix)]
#[test]
fn installed_attributes_symlinked_skills_and_keeps_no_text() {
    let r = repo();
    let root = r.path().canonicalize().unwrap();
    let home = tempfile::tempdir().unwrap();
    let link = home.path().join(".claude/skills/foo");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(root.join("skills/foo"), &link).unwrap();
    let link = link.to_string_lossy().into_owned();
    let cwd = "/elsewhere/other-proj";
    let log = [
        prompt("u1", "2026-11-01T00:00:01.000Z", cwd, "secret prompt text"),
        call("c1", "2026-11-01T00:00:02.000Z", "t1", "Skill", json!({"skill":"foo","args":"secret args"})),
        meta("m1", "2026-11-01T00:00:02.200Z", "t1", &format!("Base directory for this skill: {link}\n\nbody")),
        call("c2", "2026-11-01T00:00:03.000Z", "t2", "Read", json!({"file_path":format!("{link}/references/a.md")})),
        call("c3", "2026-11-01T00:00:04.000Z", "t3", "Bash", json!({"command":"cat secret.txt"})),
        call("c4", "2026-11-01T00:00:05.000Z", "t4", "Skill", json!({"skill":"plugin:bar"})),
        meta("m2", "2026-11-01T00:00:05.200Z", "t4", "Base directory for this skill: /plugins/bar\n\nx"),
    ]
    .join("\n");
    let projects = tempfile::tempdir().unwrap();
    write(&projects.path().join(encode_dir(cwd)).join("s1.jsonl"), &log);
    // No Skill call: scanned, never parsed. A session inside the repo: not "other".
    write(&projects.path().join("-x").join("s2.jsonl"), &prompt("u1", "2026-11-01T00:00:01.000Z", "/x", "hi"));
    write(&projects.path().join("-y").join("s3.jsonl"), &session_log(&root.join("sub").to_string_lossy()));
    let skills = steering::discover::skills(&root).unwrap();
    let (sessions, summary) = collect::installed(projects.path(), &root, &skills, None, false, 4.0);
    assert_eq!((summary.scanned, summary.sessions, summary.projects, summary.invocations), (3, 1, 1, 1));
    assert!(summary.project_names.is_empty());
    let s = &sessions[0];
    assert_eq!(s.calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["Skill", "Read"]);
    assert!(s.loads.is_empty() && s.listed.is_empty());

    let g = collect::Gathered { installed: Some(summary), ..Default::default() };
    let p = profile_of(&root, &sessions, g);
    let foo = p.skills.iter().find(|s| s.skill == "foo").unwrap();
    assert_eq!(foo.measured.as_ref().unwrap().invocations, 1);
    let files = &p.skill_files[0];
    assert_eq!(files.files.iter().find(|f| f.path == "skills/foo/references/a.md").unwrap().opened, 1);
    let json = serde_json::to_string(&p).unwrap();
    let text = super::render::text(&p);
    for out in [&json, &text] {
        assert!(!out.contains("secret") && !out.contains("other-proj"), "{out}");
    }
    assert!(text.contains("installed: 1 session in 1 other project invoked this repo's skills"), "{text}");

    let (_, named) = collect::installed(projects.path(), &root, &skills, None, true, 4.0);
    assert_eq!(named.project_names, [cwd]);
}
