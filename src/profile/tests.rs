//! Profile tests on crafted session logs (no real data).

use std::path::Path;

use serde_json::json;

use super::collect::{self, encode_dir, Sources};
use super::measure::{self, bash_execs, disagreement, Context};
use super::session::{Origin, Session};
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
    let s = Session::from_trace(&crate::trace::decode_claude(&session_log("/w/p"), Some(&[])), Path::new("s.jsonl"), Origin::User, 4.0);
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

    let text = super::render::text(&p, None);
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

    let text = super::render::text(&p, None);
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
    // A cd keeps to its subshell; quoted paths stay whole; substitutions run too.
    assert_eq!(bash_execs("(cd sub && python3 a.py); python3 b.py"), ["sub/a.py", "b.py"]);
    assert_eq!(bash_execs("node \"scripts/my x.js\" # scripts/c.sh"), ["scripts/my x.js"]);
    assert_eq!(bash_execs("echo \"$(python3 c.py)\""), ["c.py"]);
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
    let text = super::render::text(&p, None);
    for out in [&json, &text] {
        assert!(!out.contains("secret") && !out.contains("other-proj"), "{out}");
    }
    assert!(text.contains("installed: 1 session in 1 other project invoked this repo's skills"), "{text}");

    let (_, named) = collect::installed(projects.path(), &root, &skills, None, true, 4.0);
    assert_eq!(named.project_names, [cwd]);
}

// ---- pprof ----

/// A decoded pprof sample: root-first `(function name, filename, line)` frames and values.
type Frames = Vec<(String, String, i64)>;

/// The parts of a decoded `profile.proto` the tests check.
struct Decoded {
    types: Vec<String>,
    default_type: String,
    samples: Vec<(Frames, Vec<i64>)>,
}

type Field = (u64, Result<u64, Vec<u8>>);

fn read_varint(b: &[u8], i: &mut usize) -> u64 {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let byte = b[*i];
        *i += 1;
        v |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return v;
        }
        shift += 7;
    }
}

/// `(field, varint value or bytes)` of a message.
fn fields(b: &[u8]) -> Vec<Field> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let key = read_varint(b, &mut i);
        match key & 7 {
            0 => out.push((key >> 3, Ok(read_varint(b, &mut i)))),
            2 => {
                let n = read_varint(b, &mut i) as usize;
                out.push((key >> 3, Err(b[i..i + n].to_vec())));
                i += n;
            }
            w => panic!("wire type {w}"),
        }
    }
    out
}

fn packed(b: &[u8]) -> Vec<u64> {
    let mut i = 0;
    let mut v = Vec::new();
    while i < b.len() {
        v.push(read_varint(b, &mut i));
    }
    v
}

fn num(fs: &[Field], f: u64) -> u64 {
    fs.iter().find(|(k, _)| *k == f).and_then(|(_, v)| v.as_ref().ok().copied()).unwrap_or(0)
}

fn bytes_of(fs: &[Field], f: u64) -> Vec<u8> {
    fs.iter().find(|(k, _)| *k == f).and_then(|(_, v)| v.as_ref().err().cloned()).unwrap_or_default()
}

fn decode(gz: &[u8]) -> Decoded {
    use std::io::Read;
    assert_eq!(&gz[..2], &[0x1f, 0x8b], "gzip header");
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(gz).read_to_end(&mut raw).unwrap();
    let top = fields(&raw);
    let msgs = |f: u64| -> Vec<Vec<Field>> {
        top.iter().filter(|(k, _)| *k == f).map(|(_, v)| fields(v.as_ref().unwrap_err())).collect()
    };
    let strings: Vec<String> = top
        .iter()
        .filter(|(f, _)| *f == 6)
        .map(|(_, v)| String::from_utf8(v.clone().unwrap_err()).unwrap())
        .collect();
    let types: Vec<String> = msgs(1).iter().map(|fs| strings[num(fs, 1) as usize].clone()).collect();
    let mut funcs = std::collections::HashMap::new();
    for fs in msgs(5) {
        // Names are shielded for pprof's UI (`.` → `․`); compare against the plain text.
        let name = strings[num(&fs, 2) as usize].replace('\u{2024}', ".");
        funcs.insert(num(&fs, 1), (name, strings[num(&fs, 4) as usize].clone()));
    }
    let mut locs = std::collections::HashMap::new();
    for fs in msgs(4) {
        let line = fields(&bytes_of(&fs, 4));
        let (name, file) = funcs[&num(&line, 1)].clone();
        locs.insert(num(&fs, 1), (name, file, num(&line, 2) as i64));
    }
    let samples = msgs(2)
        .iter()
        .map(|fs| {
            let mut frames: Frames = packed(&bytes_of(fs, 1)).iter().map(|i| locs[i].clone()).collect();
            frames.reverse();
            (frames, packed(&bytes_of(fs, 2)).into_iter().map(|v| v as i64).collect())
        })
        .collect();
    let default_type = strings[num(&top, 14) as usize].clone();
    Decoded { types, default_type, samples }
}

fn names(frames: &Frames) -> Vec<&str> {
    frames.iter().map(|(n, _, _)| n.as_str()).collect()
}

/// The sample whose leaf frame is named `leaf` and has a nonzero value of type `ty`.
fn sample<'a>(d: &'a Decoded, leaf: &str, ty: usize) -> &'a (Frames, Vec<i64>) {
    d.samples
        .iter()
        .find(|(f, v)| f.last().is_some_and(|l| l.0 == leaf) && v[ty] != 0)
        .unwrap_or_else(|| panic!("no sample with leaf {leaf}: {:?}", d.samples.iter().map(|s| names(&s.0)).collect::<Vec<_>>()))
}

fn pprof_of(root: &Path, sessions: &[super::session::Session], g: collect::Gathered) -> Decoded {
    let model = steering::build(root, &SteeringConfig::default()).unwrap();
    let skills = steering::discover::skills(root).unwrap();
    let ctx = Context { root, model: &model, skills: &skills, ledger: &[] };
    let p = measure::measure(&ctx, sessions, g);
    decode(&super::pprof::bytes(&p, &model, &skills, 4.0, None).unwrap())
}

#[test]
fn pprof_static_stacks_go_into_headings() {
    use super::pprof::{INVOCATIONS, LOADS, OPENS, TOKENS};
    let r = repo();
    let root = r.path().canonicalize().unwrap();
    let d = pprof_of(&root, &[], Default::default());
    assert_eq!(d.types.len(), super::pprof::N);
    assert_eq!(d.types[..4], ["tokens", "invocations", "opens", "loads"]);
    assert_eq!(d.default_type, "tokens");

    // SKILL.md: frontmatter is lines 1-4, `# Foo` 5, `## Run` 7, the paragraph 9.
    let (frames, vals) = sample(&d, "Run `python3 scripts/run.py --x` first.", TOKENS);
    assert_eq!(
        names(frames),
        ["skill:foo", "skills/foo/SKILL.md", "# Foo", "## Run", "Run `python3 scripts/run.py --x` first."]
    );
    let lines: Vec<i64> = frames.iter().map(|f| f.2).collect();
    assert_eq!(lines, [1, 1, 5, 7, 9]);
    assert!(frames.iter().all(|f| f.1 == "skills/foo/SKILL.md"), "{frames:?}");
    assert!(vals[TOKENS] > 0 && vals[INVOCATIONS] == 0 && vals[OPENS] == 0 && vals[LOADS] == 0);
    // A heading carries its own tokens on its frame; `## Unused` is a sibling of `## Run`.
    let (frames, _) = sample(&d, "## Unused", TOKENS);
    assert_eq!(names(frames), ["skill:foo", "skills/foo/SKILL.md", "# Foo", "## Unused"]);
    assert_eq!(frames[3].2, 11);
    // Static view: every file appears once (× 1), listing included, no counts.
    assert_eq!(names(&sample(&d, "a", TOKENS).0), ["skill:foo", "skills/foo/references/a.md", "a"]);
    // A file reached by a reference hangs under the reference line (static: the first one).
    let (frames, _) = sample(&d, "skills/foo/scripts/run.py", TOKENS);
    assert_eq!(
        names(frames),
        ["skill:foo", "skills/foo/SKILL.md", "# Foo", "## Run", "→ scripts/run.py", "skills/foo/scripts/run.py"]
    );
    assert_eq!((frames[4].1.as_str(), frames[4].2), ("skills/foo/SKILL.md", 9));
    assert_eq!(names(&sample(&d, "(listing)", TOKENS).0), ["skill:foo", "(listing)"]);
    let (frames, _) = sample(&d, "Use make.", TOKENS);
    assert_eq!(names(frames), ["loaded", "CLAUDE.md", "# Proj", "Use make."]);
    assert_eq!((frames[3].1.as_str(), frames[3].2), ("CLAUDE.md", 3));
    assert!(d.samples.iter().all(|(_, v)| v[INVOCATIONS] == 0 && v[OPENS] == 0 && v[LOADS] == 0));
    assert!(!d.samples.iter().any(|(f, _)| f.iter().any(|x| x.1.contains("__pycache__"))));
}

#[test]
fn pprof_measured_counts_and_unopened_files() {
    use super::pprof::{INVOCATIONS, LOADS, OPENS, TOKENS};
    let r = repo();
    let root = r.path().canonicalize().unwrap();
    let cwd = root.to_string_lossy().into_owned();
    let projects = tempfile::tempdir().unwrap();
    write(&projects.path().join(encode_dir(&cwd)).join("s1.jsonl"), &session_log(&cwd));
    let (sessions, g) = collect::gather(&root, &sources(projects.path(), true, false));
    let d = pprof_of(&root, &sessions, g);

    assert_eq!(sample(&d, "skill:foo", INVOCATIONS).1[INVOCATIONS], 1);
    assert_eq!(sample(&d, "skills/foo/SKILL.md", LOADS).1[LOADS], 1);
    assert_eq!(sample(&d, "skills/foo/references/a.md", OPENS).1[OPENS], 1);
    // Opened in a later turn only: not counted, but still there as a narrow marker.
    let (frames, vals) = sample(&d, "(not opened)", TOKENS);
    assert_eq!(names(frames), ["skill:foo", "skills/foo/references/never.md", "(not opened)"]);
    assert_eq!(vals[TOKENS], 1);
    // The script ran but was never read: opens, no tokens.
    assert_eq!(sample(&d, "skills/foo/scripts/run.py", OPENS).1[OPENS], 1);
    assert!(!d.samples.iter().any(|(f, v)| f.last().unwrap().0 == "skills/foo/scripts/run.py" && v[TOKENS] > 0));
    // CLAUDE.md loaded twice (startup + nested): tokens are item tokens × 2.
    assert_eq!(sample(&d, "CLAUDE.md", LOADS).1[LOADS], 2);
    let model = steering::build(&root, &SteeringConfig::default()).unwrap();
    let item = model.items.iter().find(|i| i.text == "Use make.").unwrap();
    assert_eq!(sample(&d, "Use make.", TOKENS).1[TOKENS], i64::from(item.tokens) * 2);
    // An invoked skill from outside the repo.
    assert_eq!(sample(&d, "skill:plugin:bar", INVOCATIONS).1[INVOCATIONS], 1);
}

#[test]
fn pprof_leaf_names_are_short() {
    assert_eq!(super::pprof::leaf_name("- a   b\n  c"), "- a b");
    let n = super::pprof::leaf_name(&"x".repeat(80));
    assert_eq!(n.chars().count(), 51);
    assert!(n.ends_with('…'));
}

fn git_in(root: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn installed_attributes_plugin_cache_copies_by_history() {
    let r = repo();
    let root = r.path().canonicalize().unwrap();
    git_in(&root, &["init", "-q"]);
    git_in(&root, &["add", "-A"]);
    git_in(&root, &["commit", "-q", "-m", "one"]);
    let old_md = std::fs::read_to_string(root.join("skills/foo/SKILL.md")).unwrap();
    std::fs::write(root.join("skills/foo/SKILL.md"), format!("{old_md}\nMore.\n")).unwrap();
    git_in(&root, &["commit", "-q", "-am", "two"]);
    let first = git_in(&root, &["rev-parse", "HEAD~1"]);

    // ~/.claude/{projects, plugins/cache}: a copy of the first version, and a stranger.
    let home = tempfile::tempdir().unwrap();
    let claude = home.path().join(".claude");
    let projects = claude.join("projects");
    let good = claude.join("plugins/cache/mkt/foo/1.0.0");
    write(&good.join("SKILL.md"), &old_md);
    write(&good.join("references/a.md"), "a\n");
    let bad = claude.join("plugins/cache/other-mkt/foo/9.9.9");
    write(&bad.join("SKILL.md"), "---\nname: foo\n---\nsomething else\n");
    let good_s = good.canonicalize().unwrap().to_string_lossy().into_owned();
    let bad_s = bad.canonicalize().unwrap().to_string_lossy().into_owned();
    let cwd = "/elsewhere/other-proj";
    let log = [
        prompt("u1", "2026-11-01T00:00:01.000Z", cwd, "secret prompt"),
        call("c1", "2026-11-01T00:00:02.000Z", "t1", "Skill", json!({"skill":"mkt:foo"})),
        meta("m1", "2026-11-01T00:00:02.200Z", "t1", &format!("Base directory for this skill: {good_s}\n\nbody")),
        call("c2", "2026-11-01T00:00:03.000Z", "t2", "Read", json!({"file_path":format!("{good_s}/references/a.md")})),
        call("c3", "2026-11-01T00:00:04.000Z", "t3", "Skill", json!({"skill":"other-mkt:foo"})),
        meta("m2", "2026-11-01T00:00:04.200Z", "t3", &format!("Base directory for this skill: {bad_s}\n\nbody")),
    ]
    .join("\n");
    std::fs::create_dir_all(&projects).unwrap();
    write(&projects.join(encode_dir(cwd)).join("s1.jsonl"), &log);
    let skills = steering::discover::skills(&root).unwrap();
    let (sessions, summary) = collect::installed(&projects, &root, &skills, None, false, 4.0);
    assert_eq!((summary.sessions, summary.invocations), (1, 1), "{summary:?}");
    assert_eq!(summary.via_cache.len(), 1);
    assert_eq!(summary.via_cache[0].skill, "foo");
    assert!(first.starts_with(&summary.via_cache[0].commit), "{} vs {first}", summary.via_cache[0].commit);
    assert_eq!(summary.cache_unmatched, 1);

    let g = collect::Gathered { installed: Some(summary), ..Default::default() };
    let p = profile_of(&root, &sessions, g);
    let files = p.skill_files.iter().find(|f| f.skill == "foo").unwrap();
    assert_eq!(files.files.iter().find(|f| f.path == "skills/foo/references/a.md").unwrap().opened, 1);
    let text = super::render::text(&p, None);
    assert!(text.contains(&format!("foo: 1 invocation via plugin cache (matches repo@{})", &first[..12])), "{text}");
    assert!(!text.contains("secret") && !text.contains("other-proj"), "{text}");
}

/// A Bash call and its result, decided by `decision` (`permissionDecision`).
fn decided(n: u32, cmd: &str, decision: serde_json::Value, outcome: &str, text: &str) -> [String; 2] {
    let ts = format!("2026-11-01T00:02:{n:02}.000Z");
    [
        call(&format!("dc{n}"), &ts, &format!("d{n}"), "Bash", json!({ "command": cmd })),
        line(json!({"type":"user","uuid":format!("dr{n}"),"timestamp":ts,"toolUseResult":{},"permissionDecision":decision,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":format!("d{n}"),"content":text,"is_error":outcome != "ok"}]}})),
    ]
}

#[test]
fn findings_lead_the_report_sorted_and_capped() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let claude = "# Proj\n\n## Build\n\nRun `make check` before commit.\n\n## Architecture\n\nThe parser lives in src/parser.rs and reads logs line by line; keep it small and fast.\n";
    write(&root.join("CLAUDE.md"), claude);
    let skill = "---\nname: foo\ndescription: does foo\n---\n# Foo\n\n```bash\npython3 scripts/run.py add --at 3\npython3 scripts/run.py list\ncurl -s example.test\nzip -r out.zip .\ntar -czf out.tgz .\nrsync -a a b\nmake deploy\n```\n";
    write(&root.join("skills/foo/SKILL.md"), skill);
    write(&root.join("skills/foo/scripts/run.py"), "print(1)\n");
    write(&root.join("skills/foo/references/never.md"), "n\n");
    let r = root.to_string_lossy().into_owned();
    let body = super::session::skill_body(skill);
    let deny = json!({"decision":"reject","source":"config","reasonCode":"bashMiss:no-rule-match"});
    let once = json!({"decision":"accept","source":"user_temporary","grantScope":"once"});
    let mode = json!({"decision":"accept","source":"config","reasonType":"mode"});
    let mut lines = vec![
        line(json!({"type":"attachment","uuid":"a1","timestamp":"2026-11-01T00:00:00.000Z","cwd":r,
            "attachment":{"type":"instructions","files":[{"path":format!("{r}/CLAUDE.md"),"type":"Project","content":claude}]}})),
        prompt("u1", "2026-11-01T00:00:01.000Z", &r, "go"),
        call("c1", "2026-11-01T00:00:02.000Z", "t1", "Skill", json!({"skill":"foo"})),
        result("r1", "2026-11-01T00:00:02.100Z", "t1"),
        meta("m1", "2026-11-01T00:00:02.200Z", "t1", &format!("Base directory for this skill: {r}/skills/foo\n\n{body}")),
    ];
    // Failures: 3 on `make deploy` (line 14), 2 on `curl` (10), 1 each on four more lines.
    let mut calls: Vec<(&str, &serde_json::Value, &str, &str)> = Vec::new();
    calls.extend([("make deploy", &deny, "denied", "This command requires approval"); 3]);
    calls.extend([("curl -s example.test", &deny, "denied", "This command requires approval"); 2]);
    for cmd in ["zip -r out.zip .", "tar -czf out.tgz .", "rsync -a a b", "python3 scripts/run.py list"] {
        calls.push((cmd, &mode, "error", "Exit code 1\nfailed"));
    }
    calls.push(("python3 scripts/run.py add --at 9", &once, "ok", "ok"));
    calls.push(("python3 scripts/run.py add --at 8", &once, "ok", "ok"));
    for (n, (cmd, dec, outcome, text)) in calls.into_iter().enumerate() {
        lines.extend(decided(n as u32 + 1, cmd, dec.clone(), outcome, text));
    }
    let s = Session::from_trace(&crate::trace::decode_claude(&lines.join("\n"), Some(&[])), Path::new("s.jsonl"), Origin::User, 4.0);
    let sessions = vec![s];

    let model = steering::build(&root, &SteeringConfig::default()).unwrap();
    let skills = steering::discover::skills(&root).unwrap();
    let ctx = Context { root: &root, model: &model, skills: &skills, ledger: &[] };
    let p = measure::measure(&ctx, &sessions, Default::default());
    let a = super::attrib::attribute(&ctx, &sessions);
    let f = super::findings::build(&ctx, &p, &a);

    assert_eq!(f.failed_calls, 9);
    // One call, one row: the rows and the untraced calls add up to the total.
    assert_eq!(f.failures.iter().map(|x| x.calls).sum::<u64>() + f.failed_untraced, f.failed_calls);
    let order: Vec<(Option<u32>, u64)> = f.failures.iter().map(|x| (x.line, x.calls)).collect();
    assert_eq!(&order[..2], [(Some(14), 3), (Some(10), 2)]);
    assert_eq!(order.len(), 6);
    assert_eq!(f.failures[0].reason.as_deref(), Some("This command requires approval"));
    assert_eq!(f.failures[2].reason.as_deref(), Some("failed"), "the line after `Exit code N`");
    assert_eq!((f.prompted_calls, f.prompts.len(), f.prompts[0].line), (2, 1, Some(8)));
    let secs: Vec<&str> = f.costly_sections.iter().map(|s| s.heading.as_str()).collect();
    assert_eq!(secs[0], "## Architecture", "{secs:?}");
    assert!(f.costly_sections.iter().all(|s| s.path == "CLAUDE.md" && s.effect.is_none()));
    assert_eq!(f.unopened[0].path, "skills/foo/references/never.md");

    let text = super::render::text(&p, Some(&f));
    let at = |s: &str| text.find(s).unwrap_or_else(|| panic!("{s:?} not in\n{text}"));
    assert!(at("findings (1 sessions: 1 yours, 0 runs)") < at("steering files ("), "findings lead");
    assert!(at("skills/foo/SKILL.md:14") < at("skills/foo/SKILL.md:10"));
    at("3 denied in 1/1 sessions   `make deploy`");
    at("        [This command requires approval]");
    at("    + 1 more lines with 1 call (--files or --json lists all)");
    at("skills/foo/SKILL.md:8  2 prompts (approved once) in 1/1 sessions  `python3 scripts/run.py add --at");
    at("costliest always-loaded sections (weighted tokens):\n    CLAUDE.md ## Architecture");
    at("(effect: untested → aptitude run --without CLAUDE.md:9)");
    at("skill files never opened: skills/foo/references/never.md (0/1 invocations)");
    assert!(!text.contains("hot lines"), "{text}");
    // Uncapped (`--files`): all six.
    let all = super::findings::text(&f, &p, None);
    assert!(!all.contains("more (--files") && all.contains("rsync -a a b"), "{all}");
    // The JSON carries the same lists.
    let j = serde_json::to_value(&f).unwrap();
    assert_eq!(j["failures"].as_array().unwrap().len(), 6);
    assert_eq!(j["prompts"][0]["decided_by"]["user_once"], 2);
    // The pprof hint opens the top failed line's file by denials.
    let hint = super::findings::pprof_hint(&f, Path::new("p.pb.gz"));
    assert_eq!(hint, "go tool pprof -list . -sample_index=denials -show='skills/foo/SKILL\\.md$' p.pb.gz");
}

// ---- Bash reads shown by their output ----

/// Reference files with enough distinctive lines to be recognized in a Bash result.
const REF_X: &str = "# Calling convention\n\nResolve the reviewer before any review call.\nPin the model and the reasoning effort.\nNever send the raw prompt twice in one round.\n";
const REF_Y: &str = "# Round log\n\nAppend the full raw reviewer response verbatim.\nRecord the score and the verdict on one line.\nList the actions taken since the last round.\n";
const REF_Z: &str = "# Debate\n\nRules for the executor's rebuttal, point by point.\nQuote the criticism before answering it.\nConcede a point when the evidence is against you.\nNever rebut the same point twice in a round.\n\n## Ruling\n\nThe reviewer rules SUSTAINED or OVERRULED on each.\nA sustained point stays on the weakness list.\nAn overruled point is dropped from the next prompt.\n";

fn result_text(uuid: &str, ts: &str, id: &str, text: &str) -> String {
    line(json!({"type":"user","uuid":uuid,"timestamp":ts,"toolUseResult":{},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":text}]}}))
}

/// A session that invokes `foo` and reads its references through Bash with no literal path:
/// `cat $R/x.md` (a variable set in the same command), a `cd` + glob loop (y.md, z.md), and
/// partial views of z.md through a variable (`grep -h`, `head -4`: three of its eight
/// distinctive lines) in a turn of their own.
fn bash_reads_log(cwd: &str) -> String {
    let skill_dir = format!("{cwd}/skills/foo");
    let both = format!("=== y.md\n{REF_Y}=== z.md\n{REF_Z}");
    let grep = "Quote the criticism before answering it.\nThe reviewer rules SUSTAINED or OVERRULED on each.\n";
    let head = REF_Z.lines().take(4).collect::<Vec<_>>().join("\n");
    [
        prompt("u1", "2026-11-01T00:00:01.000Z", cwd, "do the foo thing"),
        call("c1", "2026-11-01T00:00:02.000Z", "t1", "Skill", json!({"skill":"foo"})),
        meta("m1", "2026-11-01T00:00:02.200Z", "t1", &format!("Base directory for this skill: {skill_dir}\n\nbody")),
        call("c2", "2026-11-01T00:00:03.000Z", "t2", "Bash", json!({"command":"R=skills/foo/references; cat $R/x.md"})),
        result_text("r2", "2026-11-01T00:00:03.100Z", "t2", REF_X),
        call("c3", "2026-11-01T00:00:04.000Z", "t3", "Bash", json!({"command":"cd skills/foo/references && for f in *.md; do echo \"=== $f\"; cat \"$f\"; done"})),
        result_text("r3", "2026-11-01T00:00:04.100Z", "t3", &both),
        prompt("u2", "2026-11-01T00:01:00.000Z", cwd, "again"),
        call("c4", "2026-11-01T00:01:01.000Z", "t4", "Skill", json!({"skill":"foo"})),
        meta("m4", "2026-11-01T00:01:01.200Z", "t4", &format!("Base directory for this skill: {skill_dir}\n\nbody")),
        call("c5", "2026-11-01T00:01:02.000Z", "t5", "Bash", json!({"command":"R=skills/foo/references; grep -h -e criticism -e rules $R/z.md; head -4 $R/z.md"})),
        result_text("r5", "2026-11-01T00:01:02.100Z", "t5", &format!("{grep}{head}\n")),
    ]
    .join("\n")
}

fn bash_reads_repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(&r.join("skills/foo/SKILL.md"), "---\nname: foo\ndescription: does foo\n---\n# Foo\n\nRead `references/x.md` first.\n");
    write(&r.join("skills/foo/references/x.md"), REF_X);
    write(&r.join("skills/foo/references/y.md"), REF_Y);
    write(&r.join("skills/foo/references/z.md"), REF_Z);
    d
}

#[test]
fn bash_reads_through_a_variable_or_a_glob_loop_count_as_opens() {
    let r = bash_reads_repo();
    let root = r.path().canonicalize().unwrap();
    let cwd = root.to_string_lossy().into_owned();
    let s = Session::from_trace(&crate::trace::decode_claude(&bash_reads_log(&cwd), Some(&[])), Path::new("s.jsonl"), Origin::User, 4.0);
    let p = profile_of(&root, &[s], Default::default());
    let files = &p.skill_files[0];
    assert_eq!(files.invocations, 2);
    let get = |f: &str| files.files.iter().find(|r| r.path == f).unwrap();
    for f in ["x", "y", "z"] {
        let row = get(&format!("skills/foo/references/{f}.md"));
        assert_eq!(row.opened, 1, "{f}.md: once, in the first turn; the second turn's grep and head do not count");
        assert_eq!(row.via.get("Bash-read"), Some(&1), "{f}.md");
    }
    assert_eq!(get("skills/foo/references/x.md").first_opened, 1);
}

#[test]
fn partial_views_through_a_variable_are_not_opens() {
    let r = bash_reads_repo();
    let root = r.path().canonicalize().unwrap();
    let cwd = root.to_string_lossy().into_owned();
    // Only the second turn: grep hits and `head -4` of z.md.
    let log = bash_reads_log(&cwd);
    let log: Vec<&str> = log.lines().skip(7).collect();
    let s = Session::from_trace(&crate::trace::decode_claude(&log.join("\n"), Some(&[])), Path::new("s.jsonl"), Origin::User, 4.0);
    let p = profile_of(&root, &[s], Default::default());
    let files = &p.skill_files[0];
    assert_eq!(files.invocations, 1);
    assert!(files.files.iter().all(|r| r.opened == 0), "{:?}", files.files);
}
