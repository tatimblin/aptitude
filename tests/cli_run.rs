//! The `aptitude` binary's `run` plan, caps and multi-path selection, and plain output when
//! stdout is not a TTY. Nothing here starts an agent: every `run` is `--list-tests` or over
//! its cap.
#![cfg(feature = "yaml")]

use std::path::Path;
use std::process::{Command, Output};

fn bin() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_aptitude"));
    c.env_remove("NO_COLOR");
    c
}

fn write(p: &Path, s: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, s).unwrap();
}

fn text(o: &Output) -> (String, String) {
    (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

/// A project with one skill and its trigger file (2 should, 1 should-not), and two tests.
fn project() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    std::fs::create_dir_all(r.join(".git")).unwrap();
    write(&r.join(".aptitude.yaml"), "trigger: { runs: 3, confirm_runs: 2 }\n");
    write(&r.join(".claude/skills/greet/SKILL.md"), "---\nname: greet\ndescription: Use when greeting.\n---\n\nSay hi.\n");
    write(&r.join("tests/greet/triggers.yaml"), "should: [hi there, greet Ada]\nshould_not: [bye]\n");
    for t in ["a", "b"] {
        write(&r.join(format!("tests/{t}/fixture/.keep")), "");
        write(
            &r.join(format!("tests/{t}/test.aptitude.yaml")),
            &format!("name: {t}\nprompt: p\nfixture: fixture\nassertions:\n  - tool: Read\n"),
        );
    }
    d
}

#[test]
fn list_tests_prints_a_plan_for_tests_and_trigger_files() {
    let d = project();
    let o = bin().current_dir(d.path()).args(["run", "--list-tests"]).output().unwrap();
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}{err}");
    assert!(out.contains("tests/a/test.aptitude.yaml") && out.contains("tests/b/test.aptitude.yaml"), "{out}");
    assert!(out.contains("1 run  ~50k tokens (50k/run: no history)"), "{out}");
    assert!(out.contains("3 prompts × 3 runs (+≤ 6 confirm reruns)  ~72k tokens (8.0k/run: no history)"), "{out}");
    assert!(
        out.contains(
            "total: 2 test run(s) + 9 trigger run(s) (triggers.yaml) = 11 new run(s) (+≤ 6 confirm reruns) of a cap of 60, 0 reused, ~172k tokens est.\n\
             only tests: add -p '*.aptitude.{yaml,yml}'; only trigger files: name them as PATH\n"
        ),
        "{out}"
    );

    // The hint does what it says: -p selects only tests, a trigger file path only triggers.
    let o = bin().current_dir(d.path()).args(["run", "--list-tests", "-p", "*.aptitude.{yaml,yml}"]).output().unwrap();
    let (out, _) = text(&o);
    assert!(out.contains("total: 2 new run(s) of a cap") && !out.contains("triggers.yaml"), "{out}");
    let o = bin().current_dir(d.path()).args(["run", "--list-tests", "tests/greet/triggers.yaml"]).output().unwrap();
    let (out, _) = text(&o);
    assert!(out.contains("total: 9 new run(s) (+≤ 6 confirm reruns) of a cap") && !out.contains("test.aptitude.yaml"), "{out}");

    // JSON carries the same plan.
    let o = bin().current_dir(d.path()).args(["run", "--list-tests", "--json"]).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((v["plan"]["runs"].as_u64(), v["plan"]["test_runs"].as_u64(), v["plan"]["trigger_runs"].as_u64()), (Some(11), Some(2), Some(9)));
    assert_eq!(v["plan"]["rows"][2]["kind"], "trigger");
    assert_eq!(v["plan"]["rows"][2]["basis"], "no history");
}

#[test]
fn several_paths_are_deduplicated_into_one_plan() {
    let d = project();
    let o = bin()
        .current_dir(d.path())
        .args(["run", "tests/a/test.aptitude.yaml", "tests/a", "tests/b/test.aptitude.yaml", "./tests/a/", "--list-tests"])
        .output()
        .unwrap();
    let (out, err) = text(&o);
    assert!(o.status.success(), "{out}{err}");
    assert_eq!(out.matches("tests/a/test.aptitude.yaml").count(), 1, "{out}");
    assert!(out.contains("total: 2 new run(s) of a cap of 60"), "{out}");

    for flag in [&["--stats"][..], &["--without", "CLAUDE.md:1"], &["--changed"]] {
        let o = bin().current_dir(d.path()).args(["run", "tests/a", "tests/b"]).args(flag).output().unwrap();
        let (_, err) = text(&o);
        assert!(!o.status.success());
        assert!(err.contains(&format!("{} takes at most one PATH (got 2)", flag[0])), "{err}");
    }
}

#[test]
fn over_the_cap_prints_the_plan_runs_nothing_and_exits_2() {
    let d = project();
    let o = bin().current_dir(d.path()).args(["run", "--max-runs", "5"]).output().unwrap();
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}{err}");
    assert!(err.contains("over the cap: 11 new runs exceed the cap of 5"), "{err}");
    assert!(out.is_empty(), "nothing ran: {out}");

    // The config cap, and the old `trigger.max_runs` alias.
    write(&d.path().join(".aptitude.yaml"), "trigger: { max_runs: 4 }\n");
    let o = bin().current_dir(d.path()).args(["run"]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    write(&d.path().join(".aptitude.yaml"), "run: { max_runs: 100, max_tokens: 1000 }\n");
    let o = bin().current_dir(d.path()).args(["run", "--json"]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert!(v["plan"]["over_cap"][0].as_str().unwrap().contains("run.max_tokens"), "{v}");
}

#[test]
fn piped_output_has_no_ansi_codes() {
    let o = bin().arg("agents").output().unwrap();
    assert!(!o.stdout.contains(&0x1b), "{}", String::from_utf8_lossy(&o.stdout));

    // `analyze` prints pass/fail marks and the results line.
    let d = tempfile::tempdir().unwrap();
    let test = d.path().join("t.aptitude.yaml");
    write(&test, "name: t\nprompt: p\nassertions:\n  - tool: Read\n  - tool: WebFetch\n");
    let log = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-2.1.332/outcomes/11111111-0000-4000-8000-000000000001.jsonl");
    let o = bin().arg("analyze").arg(&test).arg(&log).output().unwrap();
    let (out, err) = text(&o);
    assert!(out.contains("✓") && out.contains("✗") && out.contains("Results: 1/2 passed"), "{out}{err}");
    assert!(!o.stdout.contains(&0x1b) && !o.stderr.contains(&0x1b), "{out}{err}");
}

#[test]
fn version_flag() {
    let o = bin().arg("--version").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), format!("aptitude {}", env!("CARGO_PKG_VERSION")));
}
