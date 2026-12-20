//! `profile --flamegraph` and `aptitude flamegraph` wiring: the files they write, the flags
//! they need. Static view only (an empty projects dir), so no session logs are read.
#![cfg(feature = "yaml")]

use std::path::Path;
use std::process::{Command, Output};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_aptitude"))
}

fn write(p: &Path, s: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

fn ok(o: &Output) -> String {
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(o.status.success(), "{}{err}", String::from_utf8_lossy(&o.stdout));
    err
}

fn git(root: &Path, args: &[&str]) {
    let st = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(st.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&st.stderr));
}

/// A git repo with one skill, committed; `projects/` is an empty Claude projects dir.
fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        &r.join("skills/greet/SKILL.md"),
        "---\nname: greet\ndescription: Use when greeting.\n---\n\n# Greet\n\n## Steps\n\nSay hi to the user by name.\n\n## Removed later\n\nThis paragraph goes away in the working tree.\n",
    );
    std::fs::create_dir_all(r.join("projects")).unwrap();
    git(r, &["init", "-q"]);
    git(r, &["add", "."]);
    git(r, &["commit", "-qm", "init"]);
    d
}

fn profile(r: &Path) -> Command {
    let mut c = bin();
    c.arg("profile").arg(r).arg("--projects-dir").arg(r.join("projects"));
    c
}

#[test]
fn profile_writes_a_flamegraph_with_or_without_pprof() {
    let d = repo();
    let r = d.path();
    let fg = r.join("out/fg.svg");
    std::fs::create_dir_all(fg.parent().unwrap()).unwrap();
    let err = ok(&profile(r).arg("--flamegraph").arg(&fg).output().unwrap());
    assert!(err.contains("wrote ") && err.contains("fg.svg"), "{err}");
    let svg = std::fs::read_to_string(&fg).unwrap();
    assert!(svg.starts_with("<svg "));
    // Titled by the repo (the `repo` label the writer sets), not by its one skill.
    let repo_name = r.file_name().unwrap().to_string_lossy().into_owned();
    assert!(svg.contains(&format!("<title>{repo_name}: steering</title>")), "{}", &svg[..400]);
    assert!(svg.contains("estimated steering tokens, static view (each file once)"));
    assert!(svg.contains("## Steps"));
    assert!(!r.join("out/fg.pb.gz").exists(), "no pprof file without --pprof");

    // --label works with --flamegraph alone; a `task` label beats the repo name.
    ok(&profile(r).args(["--label", "task=hello", "--flamegraph"]).arg(&fg).output().unwrap());
    let svg = std::fs::read_to_string(&fg).unwrap();
    assert!(svg.contains("<title>hello</title>"), "{}", &svg[..300]);
    // The drawing options live on `aptitude flamegraph` only.
    for flag in ["--flamegraph-sample", "--flamegraph-width", "--flamegraph-title"] {
        let o = profile(r).arg("--flamegraph").arg(&fg).args([flag, "x"]).output().unwrap();
        assert!(!o.status.success(), "{flag} is gone");
    }
    // `repo` is aptitude's own label.
    assert!(!profile(r).args(["--label", "repo=x", "--flamegraph"]).arg(&fg).output().unwrap().status.success());
}

#[test]
fn flamegraph_draws_a_diff_of_two_profiles() {
    let d = repo();
    let r = d.path();
    let (a, b) = (r.join("a.pb.gz"), r.join("b.pb.gz"));
    ok(&profile(r).args(["--label", "variant=main", "--pprof"]).arg(&a).output().unwrap());
    write(&r.join("skills/greet/SKILL.md"), "---\nname: greet\ndescription: Use when greeting.\n---\n\n# Greet\n\n## Steps\n\nSay hi to the user by name.\n");
    ok(&profile(r).args(["--label", "variant=pr", "--pprof"]).arg(&b).output().unwrap());

    // The helper: two existing profiles, to stdout.
    let o = bin().arg("flamegraph").arg(&b).arg("--base").arg(&a).output().unwrap();
    ok(&o);
    let svg = String::from_utf8(o.stdout).unwrap();
    assert!(svg.contains("main \u{2192} pr"), "sides named by --label variant");
    assert!(svg.contains("(only in main)") && svg.contains("## Removed later"));
    assert!(svg.contains("fewer tokens in pr than main"));

    // The same diff from `profile --flamegraph-base`, the new side measured fresh.
    let fg = r.join("d.svg");
    ok(&profile(r).args(["--label", "variant=pr", "--flamegraph"]).arg(&fg).arg("--flamegraph-base").arg(&a).output().unwrap());
    assert_eq!(std::fs::read_to_string(&fg).unwrap(), svg, "deterministic, and the same either way");

    // --names, --title, -o.
    let out = r.join("n.svg");
    ok(&bin().arg("flamegraph").arg(&b).arg("--base").arg(&a).args(["--names", "before,after", "--title", "T", "-o"]).arg(&out).output().unwrap());
    let n = std::fs::read_to_string(&out).unwrap();
    assert!(n.contains("before \u{2192} after") && n.contains("<title>T</title>"));
}

#[test]
fn pprof_base_also_draws_the_static_diff() {
    let d = repo();
    let r = d.path();
    write(&r.join("skills/greet/SKILL.md"), "---\nname: greet\ndescription: Use when greeting.\n---\n\n# Greet\n\n## Steps\n\nSay hi to the user by name.\n");
    let fg = r.join("fg.svg");
    ok(&profile(r).arg("--flamegraph").arg(&fg).args(["--pprof-base", "HEAD"]).output().unwrap());
    let s = std::fs::read_to_string(r.join("fg.static.svg")).unwrap();
    assert!(s.contains("HEAD \u{2192} working tree"), "{}", &s[..400]);
    assert!(s.contains("(only in HEAD)"));
    assert!(!r.join("fg.base.pb.gz").exists() && !r.join("fg.static.pb.gz").exists(), "no pprof files without --pprof");
}

#[test]
fn flags_need_an_export_and_bad_input_fails() {
    let d = repo();
    let r = d.path();
    for args in [vec!["--label", "variant=x"], vec!["--pprof-base", "HEAD"], vec!["--flamegraph-base", "a.pb.gz"]] {
        let o = profile(r).args(&args).output().unwrap();
        assert!(!o.status.success(), "{args:?} alone should fail");
    }
    let o = bin().arg("flamegraph").arg(r.join("missing.pb.gz")).output().unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("missing.pb.gz"));
    let junk = r.join("junk.pb.gz");
    std::fs::write(&junk, b"\x0a\xff").unwrap();
    let o = bin().arg("flamegraph").arg(&junk).output().unwrap();
    assert!(!o.status.success());
    let p = r.join("p.pb.gz");
    ok(&profile(r).arg("--pprof").arg(&p).output().unwrap());
    let o = bin().arg("flamegraph").arg(&p).args(["--sample", "nope"]).output().unwrap();
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("no sample type `nope`"));
    let o = bin().arg("flamegraph").arg(&p).args(["--sample", "effect"]).output().unwrap();
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("not additive"));
    // --full needs a diff.
    assert!(!bin().arg("flamegraph").arg(&p).arg("--full").output().unwrap().status.success());
}
