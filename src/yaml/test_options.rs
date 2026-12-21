//! Top-level run options of a YAML test file: fixture, context (steering under
//! test), `git: init`, and agent options.
//!
//! These are deserialized from the same YAML document as [`Test`] (which
//! ignores the keys), so the `Test` struct literal stays unchanged. Because
//! each struct ignores the other's keys, [`check_top_level_keys`] rejects any
//! key that belongs to neither.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Component, Path, PathBuf};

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
///   - { path: .claude/skills/x, from: ../skills/x }  # copied in; removed by --without-context
/// git: init
/// permission_mode: acceptEdits
/// allowed_tools: ["Bash(make *)"]
/// disallowed_tools: [WebFetch]
/// model: sonnet
/// agent_args: [--setting-sources, project]
/// mcp: allow                  # default isolated: the user's MCP servers stay out
/// template: true              # render {{today-3d}} etc. in the prompt and fixture files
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
    /// `mcp: allow` lets the user's own MCP servers load (default: isolated).
    pub mcp: Option<crate::config::McpMode>,
    /// `template: true` renders date placeholders (`{{today-3d}}`, see [`crate::template`])
    /// in the prompt and every fixture text file; a list of globs limits the files.
    pub template: Option<TemplateSpec>,
}

/// The `template:` key: `true` / `false`, or a list of fixture-relative globs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum TemplateSpec {
    Enabled(bool),
    Files(Vec<String>),
}

impl TemplateSpec {
    /// Whether templating is on.
    pub fn enabled(&self) -> bool {
        !matches!(self, TemplateSpec::Enabled(false))
    }

    /// The globs limiting which files render (`None` = all text files).
    pub fn files(&self) -> Option<Vec<String>> {
        match self {
            TemplateSpec::Files(f) => Some(f.clone()),
            TemplateSpec::Enabled(_) => None,
        }
    }
}

/// One entry of a test's `context:` list.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawContextEntry")]
pub enum ContextEntry {
    /// A path (relative to the fixture root) removed when running without context.
    Path(PathBuf),
    /// A path replaced with the contents of `without` (relative to the test file).
    Replace { path: PathBuf, without: PathBuf },
    /// `from` (a file or directory, relative to the test file) is copied into
    /// the workspace at `path` before every run, overwriting fixture content
    /// there. Removed when running without context.
    From { path: PathBuf, from: PathBuf },
}

/// The YAML shape of a [`ContextEntry`], before validation.
#[derive(Deserialize)]
#[serde(untagged)]
enum RawContextEntry {
    Path(PathBuf),
    Map(RawContextMap),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawContextMap {
    path: PathBuf,
    without: Option<PathBuf>,
    from: Option<PathBuf>,
}

impl TryFrom<RawContextEntry> for ContextEntry {
    type Error = String;

    fn try_from(raw: RawContextEntry) -> std::result::Result<Self, String> {
        let (path, without, from, bare) = match raw {
            RawContextEntry::Path(p) => (p, None, None, true),
            RawContextEntry::Map(m) => (m.path, m.without, m.from, false),
        };
        // A path must name something inside the workspace: relative, no `..`, and not the
        // workspace root itself (`.` or empty).
        let inside = path.components().any(|c| matches!(c, Component::Normal(_)))
            && path
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
        if !inside {
            return Err(format!(
                "context `path` must be relative and inside the workspace (no `..`, not `.`): {}",
                path.display()
            ));
        }
        if bare {
            return Ok(ContextEntry::Path(path));
        }
        match (without, from) {
            (Some(without), None) => Ok(ContextEntry::Replace { path, without }),
            (None, Some(from)) => Ok(ContextEntry::From { path, from }),
            (Some(_), Some(_)) => Err(format!(
                "context entry `{}`: use either `without` or `from`, not both",
                path.display()
            )),
            (None, None) => Err(format!(
                "context entry `{}`: a map needs `without` or `from` (or write the bare path)",
                path.display()
            )),
        }
    }
}

impl ContextEntry {
    /// The workspace-relative path this entry refers to.
    pub fn path(&self) -> &Path {
        match self {
            ContextEntry::Path(p) => p,
            ContextEntry::Replace { path, .. } => path,
            ContextEntry::From { path, .. } => path,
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

    /// Load the run options from a test file (and check that every
    /// `context[].from` source exists).
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).context("Failed to read test file")?;
        let opts = Self::from_yaml(&content)?;
        opts.validate_paths(path.parent().unwrap_or(Path::new(".")))?;
        Ok(opts)
    }

    /// Check that every `context[].from` source exists (relative to `test_dir`).
    pub fn validate_paths(&self, test_dir: &Path) -> Result<()> {
        for entry in &self.context {
            if let ContextEntry::From { from, .. } = entry {
                let src = test_dir.join(from);
                if !src.exists() {
                    anyhow::bail!("context `from` source not found: {}", src.display());
                }
            }
        }
        Ok(())
    }

    /// Whether any `context:` entry uses the `from:` form.
    pub fn has_copy_in(&self) -> bool {
        self.context.iter().any(|e| matches!(e, ContextEntry::From { .. }))
    }

    /// A [`Transform::CopyIn`] for every `context[].from` entry, in order.
    /// Applied on every run, before any other transform.
    pub fn copy_in_transforms(&self, test_dir: &Path) -> Vec<Transform> {
        self.context
            .iter()
            .filter_map(|entry| match entry {
                ContextEntry::From { path, from } => Some(Transform::CopyIn {
                    from: absolute(&test_dir.join(from)),
                    to: path.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    /// The agent run options, as one precedence layer.
    pub fn run_settings(&self) -> RunSettings {
        RunSettings {
            permission_mode: self.permission_mode.clone(),
            allowed_tools: self.allowed_tools.clone(),
            disallowed_tools: self.disallowed_tools.clone(),
            model: self.model.clone(),
            agent_args: self.agent_args.clone(),
            mcp: self.mcp,
        }
    }

    /// Absolute paths of every `context[].without` file (resolved against
    /// `test_dir`). These are never copied into a fixture workspace.
    pub fn without_files(&self, test_dir: &Path) -> Vec<std::path::PathBuf> {
        self.context
            .iter()
            .filter_map(|entry| match entry {
                ContextEntry::Replace { without, .. } => Some(test_dir.join(without)),
                ContextEntry::Path(_) | ContextEntry::From { .. } => None,
            })
            .collect()
    }

    /// Transforms that strip `context:` from a workspace (the without-context
    /// arm). `test_dir` is the directory containing the test file; `without`
    /// files are read relative to it. `from:` entries are removed, so apply
    /// these after [`Self::copy_in_transforms`].
    pub fn context_transforms(&self, test_dir: &Path) -> Result<Vec<Transform>> {
        self.context
            .iter()
            .map(|entry| match entry {
                ContextEntry::Path(p) | ContextEntry::From { path: p, .. } => {
                    Ok(Transform::Remove(p.clone()))
                }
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

/// The field names serde expects for struct `T`, read from its
/// `Deserialize` impl (so they can never drift from the struct).
fn struct_fields<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
    use serde::de::{self, Visitor};

    struct Collector<'a>(&'a mut &'static [&'static str]);

    impl<'de> de::Deserializer<'de> for Collector<'_> {
        type Error = de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
            Err(de::Error::custom("not a struct"))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _visitor: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = fields;
            Err(de::Error::custom("fields collected"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    let mut fields: &'static [&'static str] = &[];
    let _ = T::deserialize(Collector(&mut fields));
    fields
}

/// Every valid top-level key of a test file: the union of [`Test`] and
/// [`TestOptions`] fields. Derived from the structs' serde impls.
pub fn top_level_keys() -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = struct_fields::<Test>().to_vec();
    for k in struct_fields::<TestOptions>() {
        if !keys.contains(k) {
            keys.push(k);
        }
    }
    keys
}

/// Reject unknown top-level keys (e.g. `fixtrue:`), which `Test` and
/// `TestOptions` would otherwise each silently ignore.
pub fn check_top_level_keys(content: &str) -> Result<()> {
    let doc: serde_yaml::Value = serde_yaml::from_str(content).context("Failed to parse YAML")?;
    let Some(map) = doc.as_mapping() else {
        return Ok(()); // the struct deserializers report the shape error
    };
    let valid = top_level_keys();
    let unknown: Vec<String> = map
        .keys()
        .filter_map(|k| match k.as_str() {
            Some(s) if valid.contains(&s) => None,
            Some(s) => Some(s.to_string()),
            None => Some(format!("{k:?}")),
        })
        .collect();
    if !unknown.is_empty() {
        anyhow::bail!(
            "unknown top-level key{} {}. Valid keys: {}",
            if unknown.len() == 1 { "" } else { "s" },
            unknown.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(", "),
            valid.join(", ")
        );
    }
    Ok(())
}

/// Load a test and its run options from one file.
pub fn load_test_with_options(path: &Path) -> Result<(Test, TestOptions)> {
    let content = std::fs::read_to_string(path).context("Failed to read test file")?;
    check_top_level_keys(&content)?;
    let test: Test = serde_yaml::from_str(&content).context("Failed to parse YAML")?;
    test.validate()?;
    let options = TestOptions::from_yaml(&content)?;
    options.validate_paths(path.parent().unwrap_or(Path::new(".")))?;
    Ok((test, options))
}

/// `p` canonicalized, or made absolute against the cwd if it can't be.
fn absolute(p: &Path) -> PathBuf {
    p.canonicalize()
        .or_else(|_| std::path::absolute(p))
        .unwrap_or_else(|_| p.to_path_buf())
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
    fn from_context_entries_parse_and_build_transforms() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("skills/x")).unwrap();
        std::fs::write(root.join("skills/x/SKILL.md"), "s").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "c").unwrap();
        std::fs::create_dir_all(root.join("tests/a")).unwrap();
        let test_dir = root.join("tests/a");

        let o = TestOptions::from_yaml(
            "context:\n  - {path: .claude/skills/x, from: ../../skills/x}\n  - a.md\n  - {path: CLAUDE.md, from: ../../CLAUDE.md}\n",
        )
        .unwrap();
        assert_eq!(
            o.context[0],
            ContextEntry::From { path: ".claude/skills/x".into(), from: "../../skills/x".into() }
        );
        assert!(o.has_copy_in());
        o.validate_paths(&test_dir).unwrap();
        assert_eq!(
            o.copy_in_transforms(&test_dir),
            vec![
                Transform::CopyIn { from: root.join("skills/x"), to: ".claude/skills/x".into() },
                Transform::CopyIn { from: root.join("CLAUDE.md"), to: "CLAUDE.md".into() },
            ]
        );
        // Without-context removes the copied-in paths.
        assert_eq!(
            o.context_transforms(&test_dir).unwrap(),
            vec![
                Transform::Remove(".claude/skills/x".into()),
                Transform::Remove("a.md".into()),
                Transform::Remove("CLAUDE.md".into()),
            ]
        );
        assert!(o.without_files(&test_dir).is_empty());

        // Missing source: error at load.
        let missing = TestOptions::from_yaml("context: [{path: x, from: ../nope}]\n").unwrap();
        assert!(missing.validate_paths(&test_dir).is_err());
        let p = test_dir.join("t.aptitude.yaml");
        std::fs::write(&p, "name: t\nprompt: p\ncontext: [{path: x, from: ../nope}]\nassertions: []\n")
            .unwrap();
        let err = load_test_with_options(&p).unwrap_err().to_string();
        assert!(err.contains("not found"), "{err}");
        assert!(TestOptions::load(&p).is_err());
    }

    #[test]
    fn bad_context_maps_rejected() {
        for yaml in [
            "context: [{path: ../x, from: a}]\n",
            "context: [{path: /abs, from: a}]\n",
            "context: [{path: a/../../b, from: a}]\n",
            "context: [{path: x, from: a, without: b}]\n",
            "context: [{path: x}]\n",
            "context: [{path: x, form: a}]\n",
            "context: [{path: ., from: a}]\n",
            "context: [{path: '', from: a}]\n",
            "context: [{path: ./., from: a}]\n",
            "context: ['.']\n",
            "context: [{path: ., without: w.md}]\n",
        ] {
            assert!(TestOptions::from_yaml(yaml).is_err(), "{yaml}");
        }
        // `..` is fine in `from` (it is relative to the test file).
        assert!(TestOptions::from_yaml("context: [{path: x, from: ../../a}]\n").is_ok());
    }

    #[test]
    fn mcp_and_template_keys_parse() {
        let o = TestOptions::from_yaml("mcp: allow\ntemplate: true\n").unwrap();
        assert_eq!(o.mcp, Some(crate::config::McpMode::Allow));
        assert!(!o.run_settings().clone().into_options().isolate_mcp);
        assert_eq!(o.template, Some(TemplateSpec::Enabled(true)));
        assert!(o.template.as_ref().unwrap().enabled());
        assert_eq!(o.template.unwrap().files(), None);

        let o = TestOptions::from_yaml("template: [logs/*.log, notes.md]\n").unwrap();
        assert_eq!(o.template.as_ref().unwrap().files().unwrap(), ["logs/*.log", "notes.md"]);
        assert!(o.run_settings().into_options().isolate_mcp, "isolated by default");

        let o = TestOptions::from_yaml("template: false\n").unwrap();
        assert!(!o.template.unwrap().enabled());
        assert!(TestOptions::from_yaml("mcp: maybe\n").is_err());
    }

    #[test]
    fn top_level_keys_match_structs() {
        let mut keys = top_level_keys();
        keys.sort_unstable();
        let mut expected = vec![
            "name", "prompt", "agent", "assertions", "fixture", "context", "git",
            "permission_mode", "allowed_tools", "disallowed_tools", "model", "agent_args",
            "mcp", "template",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected, "update docs/reference/yaml-api.md if the key set changed");
    }

    #[test]
    fn unknown_top_level_key_rejected() {
        for typo in ["fixtrue: fixture", "permision_mode: acceptEdits"] {
            let yaml = format!("name: t\nprompt: p\n{typo}\nassertions: []\n");
            let err = check_top_level_keys(&yaml).unwrap_err().to_string();
            let key = typo.split(':').next().unwrap();
            assert!(err.contains(&format!("`{key}`")), "{err}");
            assert!(err.contains("permission_mode") && err.contains("fixture"), "{err}");
        }

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.aptitude.yaml");
        std::fs::write(&p, "name: t\nprompt: p\nfixtrue: x\nassertions: []\n").unwrap();
        assert!(load_test_with_options(&p).is_err());
        assert!(super::super::load_test(&p).is_err());
    }

    #[test]
    fn every_valid_top_level_key_accepted() {
        let yaml = r#"
name: t
prompt: p
agent: claude
fixture: fixture
context: [CLAUDE.md]
git: init
permission_mode: acceptEdits
allowed_tools: [Edit]
disallowed_tools: [WebFetch]
model: opus
agent_args: [--verbose]
mcp: allow
template: [logs/**]
assertions: []
"#;
        check_top_level_keys(yaml).unwrap();
        let doc: serde_yaml::Mapping = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(doc.len(), top_level_keys().len(), "test covers every key");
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
                    let p = match entry {
                        ContextEntry::From { from, .. } => test_dir.join(from),
                        _ => fx.join(entry.path()),
                    };
                    assert!(p.exists(), "{}: context {} missing", path.display(), p.display());
                }
                opts.context_transforms(test_dir)
                    .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
            }
        }
    }
}
