//! Steering coverage: which tests exercise which repo steering sources,
//! computed from the tests' `context:` entries. Needs no agent runs.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::Config;
use crate::steering::{Coverage, SteeringModel, TestRef};
use crate::yaml::{ContextEntry, TestOptions};

/// Build the coverage map for the repo at `root`.
///
/// Tests are discovered under `root` with `config`'s pattern and excludes.
/// Each `context:` entry covers a repo path: `from:` entries their source
/// (relative to the test file), other entries `fixture/<path>` (only when the
/// test has a fixture). Paths are canonicalized, so a fixture symlink into
/// the repo covers its target; paths outside `root` are ignored. A model
/// source is covered when its path equals or is under a covered path.
///
/// Returns the coverage plus one warning per test that could not be loaded.
/// Exclude globs (repo-relative, `<dir>/**`) for the fixture directories of the repo's
/// aptitude tests. A fixture is a sample project the agent works in during a test, so its
/// CLAUDE.md and skills are test data, not this repo's steering.
pub fn fixture_excludes(root: &Path, config: &Config) -> Vec<String> {
    let Ok(root) = root.canonicalize() else {
        return Vec::new();
    };
    let Ok(tests) = crate::discovery::discover_tests(&root, config) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for test_path in tests {
        let Ok((_, opts)) = crate::yaml::load_test_with_options(&test_path) else {
            continue;
        };
        let Some(fixture) = opts.fixture.as_ref() else {
            continue;
        };
        let dir = test_path.parent().unwrap_or(Path::new("/")).join(fixture);
        let Ok(dir) = dir.canonicalize() else {
            continue;
        };
        if dir == root {
            continue; // a test whose fixture is the repo itself: keep the repo's steering
        }
        if let Ok(rel) = dir.strip_prefix(&root) {
            let glob = format!("{}/**", rel.to_string_lossy());
            if !out.contains(&glob) {
                out.push(glob);
            }
        }
    }
    out
}

pub fn build(root: &Path, config: &Config, model: &SteeringModel) -> Result<(Coverage, Vec<String>)> {
    let root = root
        .canonicalize()
        .with_context(|| format!("Repo root not found: {}", root.display()))?;
    let mut warnings = Vec::new();
    let mut coverage = Coverage::default();

    // Canonical source paths, computed once.
    let sources: Vec<(PathBuf, PathBuf)> = model
        .sources
        .iter()
        .map(|s| {
            let abs = root.join(&s.path);
            (s.path.clone(), abs.canonicalize().unwrap_or(abs))
        })
        .collect();

    for test_path in crate::discovery::discover_tests(&root, config)? {
        let (test, opts) = match crate::yaml::load_test_with_options(&test_path) {
            Ok(t) => t,
            Err(e) => {
                warnings.push(format!("{}: skipped: {e:#}", test_path.display()));
                continue;
            }
        };
        let test_abs = test_path.canonicalize().unwrap_or(test_path.clone());
        let test_dir = test_abs.parent().unwrap_or(Path::new("/"));
        let covered: Vec<PathBuf> = covered_paths(&opts, test_dir)
            .into_iter()
            .filter(|p| p.starts_with(&root))
            .collect();
        if covered.is_empty() {
            continue;
        }
        let test_ref = TestRef {
            test_path: test_abs.strip_prefix(&root).unwrap_or(&test_abs).to_path_buf(),
            name: test.name.clone(),
        };
        for (rel, abs) in &sources {
            if covered.iter().any(|c| abs.starts_with(c)) {
                coverage.by_source.entry(rel.clone()).or_default().push(test_ref.clone());
            }
        }
    }
    for refs in coverage.by_source.values_mut() {
        refs.sort();
        refs.dedup();
    }
    Ok((coverage, warnings))
}

/// Canonical absolute repo paths covered by a test's `context:` entries.
/// Entries whose path does not exist are skipped.
fn covered_paths(opts: &TestOptions, test_dir: &Path) -> Vec<PathBuf> {
    let fixture = opts.fixture.as_ref().map(|f| test_dir.join(f));
    opts.context
        .iter()
        .filter_map(|entry| match entry {
            ContextEntry::From { from, .. } => test_dir.join(from).canonicalize().ok(),
            ContextEntry::Path(_) | ContextEntry::Replace { .. } => {
                fixture.as_ref()?.join(entry.path()).canonicalize().ok()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steering::{Load, Source, SourceKind};
    use std::fs;

    fn source(path: &str) -> Source {
        Source {
            path: path.into(),
            kind: SourceKind::ClaudeMd,
            load: Load::Always,
            tokens: 0,
            frontmatter: None,
            skill: None,
        }
    }

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    #[test]
    fn maps_sources_to_tests() {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(&r.join("CLAUDE.md"), "root");
        write(&r.join("skills/x/SKILL.md"), "x");
        write(&r.join("skills/x/refs/a.md"), "a");
        write(&r.join("skills/y/SKILL.md"), "y");
        write(&r.join("uncovered/CLAUDE.md"), "u");

        // from: a skill directory (nested coverage) and the root CLAUDE.md.
        write(
            &r.join("tests/a/t.aptitude.yaml"),
            "name: A\nprompt: p\nfixture: fixture\ncontext:\n  - {path: .claude/skills/x, from: ../../skills/x}\n  - {path: CLAUDE.md, from: ../../CLAUDE.md}\nassertions: []\n",
        );
        fs::create_dir_all(r.join("tests/a/fixture")).unwrap();
        // Fixture-relative entry inside root: covers the fixture's own copy.
        write(&r.join("tests/b/fixture/CLAUDE.md"), "fx");
        write(
            &r.join("tests/b/t.aptitude.yaml"),
            "name: B\nprompt: p\nfixture: fixture\ncontext: [CLAUDE.md, {path: skills/y, from: ../../skills/y}]\nassertions: []\n",
        );
        // Unparseable test: a warning, not an error.
        write(&r.join("tests/c/t.aptitude.yaml"), "name: C\nprompt: p\nbogus: 1\nassertions: []\n");

        // Outside root: ignored.
        let outside = tempfile::tempdir().unwrap();
        write(&outside.path().join("CLAUDE.md"), "o");
        write(
            &r.join("tests/d/t.aptitude.yaml"),
            &format!(
                "name: D\nprompt: p\nfixture: fixture\ncontext: [{{path: CLAUDE.md, from: {}}}]\nassertions: []\n",
                outside.path().join("CLAUDE.md").display()
            ),
        );
        fs::create_dir_all(r.join("tests/d/fixture")).unwrap();

        let model = SteeringModel {
            version: 1,
            root: r.to_path_buf(),
            sources: vec![
                source("CLAUDE.md"),
                source("skills/x/SKILL.md"),
                source("skills/x/refs/a.md"),
                source("skills/y/SKILL.md"),
                source("uncovered/CLAUDE.md"),
                source("tests/b/fixture/CLAUDE.md"),
            ],
            items: vec![],
        };
        let (cov, warnings) = build(r, &Config::default(), &model).unwrap();

        let a = TestRef { test_path: "tests/a/t.aptitude.yaml".into(), name: "A".into() };
        let b = TestRef { test_path: "tests/b/t.aptitude.yaml".into(), name: "B".into() };
        assert_eq!(cov.covers(Path::new("CLAUDE.md")), std::slice::from_ref(&a));
        assert_eq!(cov.covers(Path::new("skills/x/SKILL.md")), std::slice::from_ref(&a));
        assert_eq!(cov.covers(Path::new("skills/x/refs/a.md")), std::slice::from_ref(&a));
        assert_eq!(cov.covers(Path::new("skills/y/SKILL.md")), std::slice::from_ref(&b));
        assert_eq!(cov.covers(Path::new("tests/b/fixture/CLAUDE.md")), [b]);
        assert!(cov.covers(Path::new("uncovered/CLAUDE.md")).is_empty());
        assert_eq!(cov.by_source.len(), 5);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("tests/c"), "{warnings:?}");
    }

    #[test]
    fn fixture_dirs_become_excludes() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().canonicalize().unwrap();
        write(&r.join("skills/x/SKILL.md"), "---\nname: x\ndescription: d\n---\n");
        write(&r.join("tests/x/fixture/CLAUDE.md"), "fixture steering");
        write(
            &r.join("tests/x/t.aptitude.yaml"),
            "name: T\nprompt: p\nfixture: fixture\ncontext: [{path: .claude/skills/x, from: ../../skills/x}]\nassertions: []\n",
        );
        let ex = fixture_excludes(&r, &Config::default());
        assert_eq!(ex, vec!["tests/x/fixture/**".to_string()]);
        let cfg = crate::steering::SteeringConfig { exclude: ex, ..Default::default() };
        let m = crate::steering::build(&r, &cfg).unwrap();
        assert!(m.sources.iter().all(|s| !s.path.starts_with("tests/x/fixture")));
        assert!(m.sources.iter().any(|s| s.path == Path::new("skills/x/SKILL.md")));
    }
}
