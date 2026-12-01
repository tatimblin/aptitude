//! `aptitude run --changed[=<ref>]`: the tests and trigger files that cover steering changed
//! since a base commit.
//!
//! The base is the merge-base of `<ref>` (default: the first of `origin/HEAD`, `main`,
//! `master`, ... that exists) with `HEAD`. Changed files include committed, staged, unstaged
//! and untracked ones. A test is selected when coverage maps a changed steering source to it,
//! or its own file changed; a skill's trigger file when a changed file is under the skill's
//! directory or is the trigger file itself. Lint is separate: CI runs
//! `aptitude lint --base main && aptitude run --changed`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use crate::lint::diff::{changed_files, detect_base, Base};

/// A skill with its trigger file (when it has one).
#[derive(Debug, Clone)]
pub struct SkillCandidate {
    pub skill: crate::trigger::TriggerSkill,
    /// Repo-relative skill directory.
    pub dir: PathBuf,
    /// Repo-relative trigger file, when it exists.
    pub prompts: Option<PathBuf>,
}

/// A selected test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedTest {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    /// The changed files that selected it.
    pub because: Vec<PathBuf>,
}

/// What `--changed` runs.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// Changed steering sources.
    pub changed_sources: Vec<PathBuf>,
    pub tests: Vec<SelectedTest>,
    /// Changed skills with a trigger file.
    pub skills: Vec<SkillCandidate>,
    /// Changed skills without one (reported, not run).
    pub skills_without_prompts: Vec<String>,
}

/// Select tests and skills for `changed` (repo-relative files).
pub fn select(
    model: &crate::steering::SteeringModel,
    coverage: &crate::steering::Coverage,
    changed: &[PathBuf],
    skills: &[SkillCandidate],
) -> Selection {
    let mut sel = Selection {
        changed_sources: model.sources.iter().map(|s| s.path.clone()).filter(|p| changed.contains(p)).collect(),
        ..Default::default()
    };
    let add = |sel: &mut Selection, t: &crate::steering::TestRef, why: &Path| match sel.tests.iter_mut().find(|s| s.test == t.test_path) {
        Some(s) => {
            if !s.because.iter().any(|b| b == why) {
                s.because.push(why.to_path_buf());
            }
        }
        None => sel.tests.push(SelectedTest { test: t.test_path.clone(), name: t.name.clone(), because: vec![why.to_path_buf()] }),
    };
    for (source, tests) in &coverage.by_source {
        if sel.changed_sources.contains(source) {
            for t in tests {
                add(&mut sel, t, source);
            }
        }
    }
    for t in coverage.by_source.values().flatten() {
        if changed.contains(&t.test_path) {
            add(&mut sel, t, &t.test_path.clone());
        }
    }
    sel.tests.sort_by(|a, b| a.test.cmp(&b.test));
    for c in skills {
        let touched = changed.iter().any(|f| f.starts_with(&c.dir) || c.prompts.as_deref() == Some(f.as_path()));
        if !touched {
            continue;
        }
        if c.prompts.is_some() {
            sel.skills.push(c.clone());
        } else {
            sel.skills_without_prompts.push(c.skill.name.clone());
        }
    }
    sel
}

/// The repo's skills (those in `model`, so fixture skills are left out), with their trigger
/// files.
pub fn skill_candidates(
    root: &Path,
    model: &crate::steering::SteeringModel,
    loc: &crate::trigger::PromptsLocation,
) -> anyhow::Result<Vec<SkillCandidate>> {
    let mut out = Vec::new();
    for skill in crate::trigger::find_skills(root)? {
        if model.source(&skill.skill_md).is_none() {
            continue;
        }
        let dir = skill.dir.strip_prefix(root).map(Path::to_path_buf).unwrap_or_else(|_| skill.dir.clone());
        let prompts = loc.existing(&skill).map(|p| p.strip_prefix(root).map(Path::to_path_buf).unwrap_or(p));
        out.push(SkillCandidate { skill, dir, prompts });
    }
    Ok(out)
}

/// What `--changed` found: the base, the selection, and coverage warnings.
#[derive(Debug, Clone)]
pub struct ChangedPlan {
    pub base: Base,
    pub selection: Selection,
    pub warnings: Vec<String>,
}

/// Work out the base, the changed files and the selection for the project at `root`.
pub fn plan(root: &Path, base: Option<&str>) -> anyhow::Result<ChangedPlan> {
    let root = root.canonicalize()?;
    let (cfg, cfg_path) = crate::lint::LintConfig::discover(&root)?;
    let config = crate::config::Config::try_discover(&root)?.map(|(c, _)| c).unwrap_or_default();
    let model = crate::steering::build(&root, &crate::cli::steering_config(&root, &cfg.steering))?;
    let (coverage, warnings) = crate::experiment::coverage::build(&root, &config, &model)?;
    let base = detect_base(&root, base)?;
    let files = changed_files(&root, &base.sha)?;
    let loc = crate::trigger::PromptsLocation::from_config(cfg_path.as_deref(), &root, &cfg.trigger.prompts);
    let skills = skill_candidates(&root, &model, &loc)?;
    Ok(ChangedPlan { selection: select(&model, &coverage, &files, &skills), base, warnings })
}

/// The header and selection, as text (`--list-tests`, and above a `--changed` run).
pub fn render(p: &ChangedPlan) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let b = &p.base;
    let short = &b.sha[..b.sha.len().min(10)];
    let list: Vec<String> = p.selection.changed_sources.iter().map(|p| p.display().to_string()).collect();
    let _ = writeln!(
        s,
        "changed since {} ({short}): {}",
        b.name,
        if list.is_empty() { "no steering sources".into() } else { list.join(", ") }
    );
    for w in &p.warnings {
        let _ = writeln!(s, "  warning: {w}");
    }
    if p.selection.tests.is_empty() {
        let _ = writeln!(s, "tests: none selected");
    }
    for t in &p.selection.tests {
        let why: Vec<String> = t.because.iter().map(|p| p.display().to_string()).collect();
        let _ = writeln!(s, "  {}  (changed: {})", t.test.display(), why.join(", "));
    }
    for c in &p.selection.skills {
        let _ = writeln!(s, "  {}  (trigger file of {})", c.prompts.as_deref().unwrap_or(Path::new("")).display(), c.skill.name);
    }
    for name in &p.selection.skills_without_prompts {
        let _ = writeln!(s, "  {name}: changed skill with no trigger file; skipped");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steering::{Coverage, Load, Source, SourceKind, SteeringModel, TestRef};
    use crate::trigger::TriggerSkill;

    fn source(p: &str) -> Source {
        Source { path: p.into(), kind: SourceKind::ClaudeMd, load: Load::Always, tokens: 1, frontmatter: None, skill: None }
    }

    fn tref(p: &str) -> TestRef {
        TestRef { test_path: p.into(), name: p.into() }
    }

    fn model() -> SteeringModel {
        SteeringModel {
            version: 1,
            root: "/r".into(),
            sources: vec![source("CLAUDE.md"), source("db/CLAUDE.md"), source("skills/x/SKILL.md")],
            items: vec![],
        }
    }

    fn coverage() -> Coverage {
        let mut c = Coverage::default();
        c.by_source.insert("CLAUDE.md".into(), vec![tref("tests/a/t.aptitude.yaml"), tref("tests/b/t.aptitude.yaml")]);
        c.by_source.insert("db/CLAUDE.md".into(), vec![tref("tests/b/t.aptitude.yaml")]);
        c.by_source.insert("skills/x/SKILL.md".into(), vec![tref("tests/x/t.aptitude.yaml")]);
        c
    }

    fn skill(name: &str, prompts: bool) -> SkillCandidate {
        let dir = PathBuf::from(format!("skills/{name}"));
        SkillCandidate {
            skill: TriggerSkill {
                name: name.into(),
                dir: PathBuf::from("/r").join(&dir),
                skill_md: dir.join("SKILL.md"),
                description: String::new(),
                description_line: 0,
                body: String::new(),
            },
            prompts: prompts.then(|| PathBuf::from(format!("tests/{name}/triggers.yaml"))),
            dir,
        }
    }

    fn names(sel: &Selection) -> Vec<String> {
        sel.tests.iter().map(|t| t.test.display().to_string()).collect()
    }

    #[test]
    fn selection_follows_changed_sources() {
        let (m, c) = (model(), coverage());
        let skills = [skill("x", true), skill("y", false)];
        let p = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();

        // Only db/CLAUDE.md changed: only test b.
        let sel = select(&m, &c, &p(&["db/CLAUDE.md", "src/main.rs"]), &skills);
        assert_eq!(sel.changed_sources, p(&["db/CLAUDE.md"]));
        assert_eq!(names(&sel), ["tests/b/t.aptitude.yaml"]);
        assert!(sel.skills.is_empty() && sel.skills_without_prompts.is_empty());

        // Root CLAUDE.md and db: test b once, with both reasons.
        let sel = select(&m, &c, &p(&["CLAUDE.md", "db/CLAUDE.md"]), &skills);
        assert_eq!(names(&sel), ["tests/a/t.aptitude.yaml", "tests/b/t.aptitude.yaml"]);
        assert_eq!(sel.tests[1].because, p(&["CLAUDE.md", "db/CLAUDE.md"]));

        // A skill script changed: the skill's trigger file, but not its test (the script is
        // not a steering source). The test file itself changing selects the test.
        let sel = select(&m, &c, &p(&["skills/x/scripts/run.sh", "tests/x/t.aptitude.yaml"]), &skills);
        assert_eq!(names(&sel), ["tests/x/t.aptitude.yaml"]);
        assert_eq!(sel.skills.len(), 1);
        // The trigger file changing selects it too.
        let sel = select(&m, &c, &p(&["tests/x/triggers.yaml"]), &skills);
        assert_eq!(sel.skills.len(), 1);
        // A changed skill without a trigger file is reported, not run.
        let sel = select(&m, &c, &p(&["skills/y/SKILL.md"]), &skills);
        assert_eq!(sel.skills_without_prompts, ["y"]);

        // Nothing changed: nothing selected.
        let sel = select(&m, &c, &[], &skills);
        assert!(sel.tests.is_empty() && sel.skills.is_empty() && sel.changed_sources.is_empty());
    }

    // -- git ----------------------------------------------------------------------------

    fn sh(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(st.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&st.stderr));
    }

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    /// A repo on `main` with CLAUDE.md, db/CLAUDE.md, a skill with a trigger file, and one
    /// test per CLAUDE.md, then a branch.
    fn git_repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        sh(r, &["init", "-q", "-b", "main"]);
        write(&r.join("CLAUDE.md"), "# Root\n\n- Use pnpm.\n");
        write(&r.join("db/CLAUDE.md"), "# DB\n\n- Use migrations.\n");
        write(&r.join(".claude/skills/greet/SKILL.md"), "---\nname: greet\ndescription: Use when greeting.\n---\n\nSay hi.\n");
        write(&r.join("tests/greet/triggers.yaml"), "should: [hi]\nshould_not: [bye]\n");
        for (t, from, ws) in [("root", "../../CLAUDE.md", "CLAUDE.md"), ("db", "../../db/CLAUDE.md", "db/CLAUDE.md")] {
            write(&r.join(format!("tests/{t}/fixture/.keep")), "");
            write(
                &r.join(format!("tests/{t}/test.aptitude.yaml")),
                &format!("name: {t}\nprompt: p\nfixture: fixture\ncontext: [{{path: {ws}, from: {from}}}]\nassertions: []\n"),
            );
        }
        sh(r, &["add", "-A"]);
        sh(r, &["commit", "-q", "-m", "init"]);
        sh(r, &["checkout", "-q", "-b", "feature"]);
        d
    }

    #[test]
    fn base_detection_and_changed_files() {
        let d = git_repo();
        let r = d.path();
        write(&r.join("x.txt"), "x");
        sh(r, &["add", "x.txt"]);
        sh(r, &["commit", "-q", "-m", "x"]);
        let b = detect_base(r, None).unwrap();
        assert_eq!(b.name, "main");
        assert_eq!(detect_base(r, Some("main")).unwrap().sha, b.sha);
        assert!(detect_base(r, Some("nope")).unwrap_err().to_string().contains("--changed=nope"));
        // Committed, unstaged and untracked changes all count.
        write(&r.join("db/CLAUDE.md"), "# DB\n\n- Use migrations. Always.\n");
        write(&r.join("new.md"), "n");
        let files = changed_files(r, &b.sha).unwrap();
        assert_eq!(files, [PathBuf::from("db/CLAUDE.md"), "new.md".into(), "x.txt".into()]);
        // No main/master/origin: an error that says what to pass.
        let lone = tempfile::tempdir().unwrap();
        sh(lone.path(), &["init", "-q", "-b", "trunk"]);
        write(&lone.path().join("a"), "a");
        sh(lone.path(), &["add", "a"]);
        sh(lone.path(), &["commit", "-q", "-m", "a"]);
        assert!(detect_base(lone.path(), None).unwrap_err().to_string().contains("Pass --changed=<base>"));
    }

    #[test]
    fn plan_on_a_git_repo() {
        let d = git_repo();
        let r = d.path().canonicalize().unwrap();
        write(&r.join("db/CLAUDE.md"), "# DB\n\n- Use migrations. Always.\n");
        let p = plan(&r, None).unwrap();
        assert_eq!(p.base.name, "main");
        assert_eq!(p.selection.changed_sources, [PathBuf::from("db/CLAUDE.md")]);
        assert_eq!(names(&p.selection), ["tests/db/test.aptitude.yaml"]);
        assert!(p.selection.skills.is_empty());
        let text = render(&p);
        assert!(text.contains("changed since main (") && text.contains("): db/CLAUDE.md"), "{text}");
        assert!(text.contains("  tests/db/test.aptitude.yaml  (changed: db/CLAUDE.md)"), "{text}");

        // A changed skill selects its trigger file.
        write(&r.join(".claude/skills/greet/SKILL.md"), "---\nname: greet\ndescription: Use when greeting people.\n---\n\nSay hi.\n");
        let p = plan(&r, Some("main")).unwrap();
        assert_eq!(p.selection.skills.len(), 1);
        assert_eq!(p.selection.skills[0].prompts.as_deref(), Some(Path::new("tests/greet/triggers.yaml")));
        assert!(render(&p).contains("tests/greet/triggers.yaml  (trigger file of greet)"));
    }
}
