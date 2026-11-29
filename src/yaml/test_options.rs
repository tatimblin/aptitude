//! Top-level run options of a YAML test file: fixture, context (steering under
//! test), `git: init`, and agent options.
//!
//! These are deserialized from the same YAML document as [`Test`] (which
//! ignores the keys), so the `Test` struct literal stays unchanged.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

use super::Test;
use crate::config::RunSettings;
use crate::workspace::Transform;

/// Run options declared at the top level of a test file. All optional.
///
/// ```yaml
/// fixture: fixture            # relative to the test file's directory
/// context:
///   - CLAUDE.md                                      # removed by --without-context
///   - { path: CLAUDE.md, without: CLAUDE.without.md } # replaced by --without-context
/// git: init
/// permission_mode: acceptEdits
/// allowed_tools: ["Bash(make *)"]
/// disallowed_tools: [WebFetch]
/// model: sonnet
/// agent_args: [--setting-sources, project]
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct TestOptions {
    /// Fixture directory, relative to the test file's directory. When set, the
    /// agent runs in a fresh temp copy of it.
    pub fixture: Option<PathBuf>,
    /// Steering files under test (paths relative to the fixture root).
    pub context: Vec<ContextEntry>,
    /// `git: init` initializes a repo with one commit in the workspace.
    pub git: Option<GitMode>,
    /// Agent permission mode (e.g. `acceptEdits`).
    pub permission_mode: Option<String>,
    /// Tools the agent may use without prompting.
    pub allowed_tools: Option<Vec<String>>,
    /// Tools the agent may not use.
    pub disallowed_tools: Option<Vec<String>>,
    /// Model override.
    pub model: Option<String>,
    /// Extra raw arguments for the agent CLI (appended after config defaults).
    pub agent_args: Vec<String>,
}

/// One entry of a test's `context:` list.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum ContextEntry {
    /// A path (relative to the fixture root) removed when running without context.
    Path(PathBuf),
    /// A path replaced with the contents of `without` (relative to the test file).
    Replace { path: PathBuf, without: PathBuf },
}

impl ContextEntry {
    /// The workspace-relative path this entry refers to.
    pub fn path(&self) -> &Path {
        match self {
            ContextEntry::Path(p) => p,
            ContextEntry::Replace { path, .. } => path,
        }
    }
}

/// Value of the `git:` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitMode {
    /// `git init`, then commit the prepared workspace.
    Init,
}

impl TestOptions {
    /// Parse the run options from a test file's YAML.
    pub fn from_yaml(content: &str) -> Result<Self> {
        serde_yaml::from_str(content).context("Failed to parse test run options")
    }

    /// Load the run options from a test file.
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).context("Failed to read test file")?;
        Self::from_yaml(&content)
    }

    /// The agent run options, as one precedence layer.
    pub fn run_settings(&self) -> RunSettings {
        RunSettings {
            permission_mode: self.permission_mode.clone(),
            allowed_tools: self.allowed_tools.clone(),
            disallowed_tools: self.disallowed_tools.clone(),
            model: self.model.clone(),
            agent_args: self.agent_args.clone(),
        }
    }

    /// Transforms that strip `context:` from a workspace.
    ///
    /// `test_dir` is the directory containing the test file; `without` files
    /// are read relative to it.
    /// Absolute paths of every `context[].without` file (resolved against
    /// `test_dir`). These are never copied into a fixture workspace.
    pub fn without_files(&self, test_dir: &Path) -> Vec<std::path::PathBuf> {
        self.context
            .iter()
            .filter_map(|entry| match entry {
                ContextEntry::Replace { without, .. } => Some(test_dir.join(without)),
                ContextEntry::Path(_) => None,
            })
            .collect()
    }

    pub fn context_transforms(&self, test_dir: &Path) -> Result<Vec<Transform>> {
        self.context
            .iter()
            .map(|entry| match entry {
                ContextEntry::Path(p) => Ok(Transform::Remove(p.clone())),
                ContextEntry::Replace { path, without } => {
                    let src = test_dir.join(without);
                    let contents = std::fs::read_to_string(&src).with_context(|| {
                        format!("Failed to read context `without` file {}", src.display())
                    })?;
                    Ok(Transform::Replace(path.clone(), contents))
                }
            })
            .collect()
    }
}

/// Load a test and its run options from one file.
pub fn load_test_with_options(path: &Path) -> Result<(Test, TestOptions)> {
    let content = std::fs::read_to_string(path).context("Failed to read test file")?;
    let test: Test = serde_yaml::from_str(&content).context("Failed to parse YAML")?;
    test.validate()?;
    let options = TestOptions::from_yaml(&content)?;
    Ok((test, options))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_test_still_parses() {
        let yaml = "name: t\nprompt: p\nassertions: []\n";
        assert!(serde_yaml::from_str::<Test>(yaml).is_ok());
        let o = TestOptions::from_yaml(yaml).unwrap();
        assert_eq!(o, TestOptions::default());
        assert_eq!(o.run_settings(), RunSettings::default());
    }

    #[test]
    fn run_option_fields_parse() {
        let yaml = r#"
name: t
prompt: p
fixture: fixture
git: init
permission_mode: acceptEdits
allowed_tools: ["Bash(make *)", Edit]
disallowed_tools: [WebFetch]
model: opus
agent_args: [--setting-sources, project]
context:
  - CLAUDE.md
  - { path: .claude/CLAUDE.md, without: CLAUDE.without.md }
assertions:
  - tool: Read
"#;
        // The Test struct ignores the run-option keys.
        let test: Test = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(test.assertions.len(), 1);

        let o = TestOptions::from_yaml(yaml).unwrap();
        assert_eq!(o.fixture, Some(PathBuf::from("fixture")));
        assert_eq!(o.git, Some(GitMode::Init));
        assert_eq!(
            o.context,
            vec![
                ContextEntry::Path("CLAUDE.md".into()),
                ContextEntry::Replace {
                    path: ".claude/CLAUDE.md".into(),
                    without: "CLAUDE.without.md".into()
                },
            ]
        );
        let rs = o.run_settings();
        assert_eq!(rs.permission_mode.as_deref(), Some("acceptEdits"));
        assert_eq!(rs.allowed_tools, Some(vec!["Bash(make *)".into(), "Edit".into()]));
        assert_eq!(rs.disallowed_tools, Some(vec!["WebFetch".into()]));
        assert_eq!(rs.model.as_deref(), Some("opus"));
        assert_eq!(rs.agent_args, vec!["--setting-sources", "project"]);
    }

    #[test]
    fn bad_git_mode_rejected() {
        assert!(TestOptions::from_yaml("git: clone\n").is_err());
    }

    #[test]
    fn context_transforms_built() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("CLAUDE.without.md"), "base only\n").unwrap();
        let o = TestOptions::from_yaml(
            "context: [a.md, {path: CLAUDE.md, without: CLAUDE.without.md}]\n",
        )
        .unwrap();
        assert_eq!(
            o.context_transforms(dir.path()).unwrap(),
            vec![
                Transform::Remove("a.md".into()),
                Transform::Replace("CLAUDE.md".into(), "base only\n".into()),
            ]
        );

        let missing = TestOptions::from_yaml("context: [{path: x, without: nope.md}]\n").unwrap();
        assert!(missing.context_transforms(dir.path()).is_err());
    }

    #[test]
    fn existing_example_tests_still_parse() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let config = crate::config::Config::default();
        for path in crate::discovery::discover_tests(&root, &config).unwrap() {
            let (_, opts) = load_test_with_options(&path)
                .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
            // Fixture and context paths exist; `without` files are readable.
            let test_dir = path.parent().unwrap();
            if let Some(fx) = &opts.fixture {
                let fx = test_dir.join(fx);
                assert!(fx.is_dir(), "{}: fixture {} missing", path.display(), fx.display());
                for entry in &opts.context {
                    let p = fx.join(entry.path());
                    assert!(p.exists(), "{}: context {} missing", path.display(), p.display());
                }
                opts.context_transforms(test_dir)
                    .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
            }
        }
    }
}
