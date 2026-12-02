//! Library entry point for running one YAML test end to end.
//!
//! [`execute_test`] resolves run options (CLI > test file > config defaults),
//! prepares an isolated workspace from the test's fixture, runs the agent,
//! snapshots the workspace before and after, evaluates the assertions, and
//! returns a [`TestReport`]. It never prints; live progress is delivered via
//! the optional [`RunOptions::on_event`] callback.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

use crate::agents::{AgentHarness, AgentType, ExecutionConfig};
use crate::config::{Config, RunSettings};
use crate::parser::ToolCall;
use crate::report::{AssertionReport, TestReport};
use crate::streaming::StreamEvent;
use crate::workspace::{self, PrepareOptions, Transform, Workspace};
use crate::yaml::{run_yaml_test_for_agent, EvaluatedAssertion, GitMode, Test, TestOptions, TestResult};

/// Warning added when the agent's workdir contains the test file.
pub const TEST_FILE_IN_WORKDIR_WARNING: &str =
    "test file is inside the agent's workdir; the agent can read it — use `fixture:`";

/// Progress events delivered to [`RunOptions::on_event`].
#[derive(Debug)]
pub enum RunEvent<'e> {
    /// The workspace is ready and the agent is about to start.
    Started {
        /// Resolved agent name.
        agent: &'e str,
        /// The directory the agent runs in.
        workdir: &'e Path,
        /// True when `workdir` is a fresh temp copy of a fixture.
        isolated: bool,
        /// True when tool calls arrive live (otherwise all at once after exit).
        streaming: bool,
    },
    /// A live event from the agent. Tool-call names are canonical.
    Stream(&'e StreamEvent),
    /// The agent exited; assertions are about to be evaluated.
    Finished {
        session_log_path: Option<&'e Path>,
    },
}

/// Callback for [`RunEvent`]s.
pub type EventCallback<'a> = Box<dyn Fn(&RunEvent<'_>) + 'a>;

/// Options for [`execute_test`] coming from the caller (CLI or library user).
#[derive(Default)]
pub struct RunOptions<'a> {
    /// Agent override (highest precedence over the test's `agent:`).
    pub agent: Option<AgentType>,
    /// Workdir to use when the test has no fixture (default: current dir).
    pub workdir: Option<PathBuf>,
    /// The CLI layer of agent options (highest precedence).
    pub cli: RunSettings,
    /// Loaded config: `defaults:` (lowest precedence), `test_pattern`, `exclude`.
    pub config: Config,
    /// Fixture override (used instead of the test's `fixture:`), relative to the cwd.
    pub fixture: Option<PathBuf>,
    /// Strip the test's `context:` from the workspace before running.
    pub without_context: bool,
    /// Keep the temp workspace after the run.
    pub keep_workdir: bool,
    /// Snapshot the workdir even without a fixture (set when an assertion
    /// needs the change set). Runs with a fixture are always snapshotted.
    pub needs_snapshot: bool,
    /// Live progress callback.
    pub on_event: Option<EventCallback<'a>>,
    /// Extra workspace transforms (e.g. an experiment variant), applied after
    /// the test's `context:` transforms. Needs a fixture when non-empty.
    pub extra_transforms: Vec<Transform>,
    /// Append a [`crate::ledger::RunRecord`] for this run (arm `as_is`, or `without_context`
    /// with [`RunOptions::without_context`]). A ledger error becomes a report warning.
    pub ledger: Option<crate::ledger::LedgerTarget>,
}

impl<'a> RunOptions<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    fn emit(&self, event: RunEvent<'_>) {
        if let Some(cb) = &self.on_event {
            cb(&event);
        }
    }
}

/// Run a YAML test end to end. Reads the test's run options from `test_path`.
pub fn execute_test(test: &Test, test_path: &Path, opts: &RunOptions) -> Result<TestReport> {
    let test_opts = TestOptions::load(test_path)?;
    execute_test_with_options(test, &test_opts, test_path, opts)
}

/// Like [`execute_test`], with the test's run options already loaded.
pub fn execute_test_with_options(
    test: &Test,
    test_opts: &TestOptions,
    test_path: &Path,
    opts: &RunOptions,
) -> Result<TestReport> {
    let mut warnings = Vec::new();
    let test_path_abs = test_path
        .canonicalize()
        .with_context(|| format!("Test file not found: {}", test_path.display()))?;
    let test_dir = test_path_abs.parent().unwrap_or(Path::new("/")).to_path_buf();

    // Agent: CLI > test file > default (claude).
    let agent_type = match (opts.agent, &test.agent) {
        (Some(a), _) => a,
        (None, Some(name)) => AgentType::from_str(name)
            .with_context(|| format!("Unknown agent in test file: '{}'", name))?,
        (None, None) => AgentType::Claude,
    };

    let options = RunSettings::resolve(&opts.config.defaults, &test_opts.run_settings(), &opts.cli);

    // Fixture: CLI override (relative to cwd) > test file (relative to the test).
    let fixture = opts
        .fixture
        .clone()
        .or_else(|| test_opts.fixture.as_ref().map(|f| test_dir.join(f)));

    let transforms = workspace_transforms(test_opts, &test_dir, fixture.is_some(), opts, &mut warnings)?;

    // `template:` renders date placeholders in the prompt and the fixture copy, against
    // one clock reading.
    let template = test_opts.template.as_ref().filter(|t| t.enabled());
    let now = crate::template::now_secs();
    let prompt = match template {
        Some(_) => crate::template::render(&test.prompt, now),
        None => test.prompt.clone(),
    };
    if template.is_some() && fixture.is_none() {
        warnings.push("`template:` renders only the prompt without a fixture".to_string());
    }

    let workspace: Option<Workspace> = match &fixture {
        Some(fx) => {
            if opts.workdir.is_some() {
                warnings.push("--workdir is ignored because the test uses a fixture".to_string());
            }
            let mut prep = prepare_options(&test_path_abs, test_opts, &test_dir, opts);
            prep.template = template.map(|t| workspace::TemplateRender { files: t.files(), now });
            Some(workspace::prepare(fx, &transforms, &prep)?)
        }
        None => {
            if test_opts.git.is_some() {
                warnings.push("`git: init` is ignored without a fixture".to_string());
            }
            None
        }
    };

    let workdir = match (&workspace, &opts.workdir) {
        (Some(ws), _) => ws.path().to_path_buf(),
        (None, Some(dir)) => dir
            .canonicalize()
            .with_context(|| format!("Working directory not found: {}", dir.display()))?,
        (None, None) => std::env::current_dir()
            .and_then(|d| d.canonicalize())
            .context("Failed to get current directory")?,
    };

    if workspace.is_none() && test_path_abs.starts_with(&workdir) {
        warnings.push(TEST_FILE_IN_WORKDIR_WARNING.to_string());
    }

    let snapshot_excludes = &opts.config.exclude;
    // `file_changed` / `file_unchanged` need the change set.
    let take_snapshot = workspace.is_some() || opts.needs_snapshot || test.needs_snapshot();
    let before = if take_snapshot {
        Some(workspace::snapshot(&workdir, snapshot_excludes)?)
    } else {
        None
    };

    // What the ledger and the evidence need from the resolved options.
    let allowed_tools = options.allowed_tools.clone();
    let model = options.model.clone();
    let steering = opts.ledger.as_ref().map(|_| {
        (
            format!("{:08x}", crate::ledger::steering_hash(&test_path_abs, test_opts, &options)),
            crate::run::variant::inputs(test, &test_path_abs, test_opts, &options),
        )
    });

    let harness = AgentHarness::new();
    // `run.cache_ttl` (default 5m): repeat runs land within minutes, so the cheaper 5m
    // cache write pays off; the 1h default costs 2× input per written token.
    let config = ExecutionConfig::new()
        .with_working_dir(workdir.clone())
        .with_options(options)
        .with_env(opts.config.cache_ttl()?.env());

    let run = run_agent(&harness, agent_type, &prompt, config, &workdir, workspace.is_some(), opts)?;
    // The session log, decoded once (main log and subagent logs): assertions, evidence,
    // usage and ledger facts all read this.
    let log_trace = run.trace.as_ref().filter(|_| run.session_log_path.is_some());
    let usage = log_trace.map(crate::trace::Trace::usage);
    let model_id = log_trace.and_then(|t| t.model_id().map(str::to_string));

    let change_set = match &before {
        Some(before) => {
            let after = workspace::snapshot(&workdir, snapshot_excludes)?;
            Some(workspace::diff(before, &after))
        }
        None => None,
    };

    opts.emit(RunEvent::Finished {
        session_log_path: run.session_log_path.as_deref(),
    });

    // The executing agent doubles as the grader. Agents that report no
    // outcomes make `outcome:` filters fail rather than match nothing.
    let grader = harness.get_agent(agent_type);
    let results = run_yaml_test_for_agent(
        test,
        &run.tool_calls,
        &run.stdout,
        grader,
        Some(&workdir),
        change_set.as_ref(),
        grader.map(|a| a.as_ref()),
    );

    // Skills the run had installed: none once `--without-context` removed them.
    let skills = if opts.without_context {
        Vec::new()
    } else {
        crate::evidence::installed_skills(test_opts, &test_dir, fixture.as_deref())
    };
    let evidence = crate::evidence::analyze(crate::evidence::EvidenceInput {
        calls: &run.tool_calls,
        trace: log_trace,
        workdir: Some(&workdir),
        skills: &skills,
        allowed_tools: &allowed_tools,
    });
    let assertions = assertion_reports(results);

    if let (Some(target), Some((steering_hash, inputs))) = (&opts.ledger, steering) {
        let mut facts = log_trace.map(|t| crate::ledger::RunFacts::from_trace(t, &run.tool_calls));
        if let Some(f) = facts.as_mut().filter(|f| f.claude_version.is_none() && agent_type == AgentType::Claude) {
            f.claude_version = claude_version();
        }
        let record = crate::ledger::RunRecord {
            v: crate::ledger::VERSION,
            ts: crate::evidence::now_secs(),
            source: target.source.clone(),
            test_path: crate::evidence::rel_to(&target.root, &test_path_abs),
            test_name: test.name.clone(),
            arm: if opts.without_context { crate::ledger::Arm::WithoutContext } else { crate::ledger::Arm::AsIs },
            steering_hash,
            model,
            session_log: run.session_log_path.clone(),
            passed: assertions.iter().all(|a| a.passed),
            assertions: assertions
                .iter()
                .map(|a| crate::ledger::AssertionResult { id: a.id.clone(), passed: a.passed })
                .collect(),
            skill_invoked: (!evidence.skills_installed.is_empty()).then_some(!evidence.skill_not_invoked),
            skills_invoked: evidence.skills_invoked.clone(),
            tokens: evidence.tokens,
            usage,
            input_hash: Some(inputs.hash()),
            inputs: Some(inputs),
            facts,
            truncated: false,
        };
        if let Some(w) = crate::ledger::append_record(&target.root, &record) {
            warnings.push(w);
        }
    }

    let session_id = run
        .session_log_path
        .as_ref()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned());

    // Dropping the workspace deletes it unless --keep-workdir was set.
    drop(workspace);

    Ok(TestReport {
        name: test.name.clone(),
        assertions,
        session_id,
        session_log_path: run.session_log_path,
        workdir: Some(workdir),
        change_set,
        stdout: run.stdout,
        warnings,
        evidence: Some(evidence),
        weighted_tokens: usage.map(|u| u.weighted(model_id.as_deref())),
        usage,
        model_id,
    })
}

/// Every transform applied to the fixture copy, in order: `context[].from`
/// copies, then (with `--without-context`) the context removals/replacements,
/// then [`RunOptions::extra_transforms`].
fn workspace_transforms(
    test_opts: &TestOptions,
    test_dir: &Path,
    has_fixture: bool,
    opts: &RunOptions,
    warnings: &mut Vec<String>,
) -> Result<Vec<Transform>> {
    if !has_fixture {
        if opts.without_context {
            bail!("--without-context requires a fixture (`fixture:` in the test or --fixture)");
        }
        if test_opts.has_copy_in() {
            bail!("`context:` entries with `from:` require a fixture (`fixture:` in the test or --fixture)");
        }
        if !opts.extra_transforms.is_empty() {
            bail!("extra workspace transforms require a fixture (`fixture:` in the test or --fixture)");
        }
        return Ok(Vec::new());
    }
    let mut transforms = test_opts.copy_in_transforms(test_dir);
    if opts.without_context {
        if test_opts.context.is_empty() {
            warnings.push("--without-context: the test declares no `context:`; nothing was removed".to_string());
        }
        transforms.extend(test_opts.context_transforms(test_dir)?);
    }
    transforms.extend(opts.extra_transforms.iter().cloned());
    Ok(transforms)
}

/// Workspace options for a fixture run. The test file itself and every
/// `context[].without` file are always excluded from the copy, whatever
/// `test_pattern` is, so the agent can never read the test or the
/// "without" variant of its steering.
fn prepare_options(
    test_path_abs: &Path,
    test_opts: &TestOptions,
    test_dir: &Path,
    opts: &RunOptions,
) -> PrepareOptions {
    let mut exclude = vec![test_path_abs.to_path_buf()];
    exclude.extend(test_opts.without_files(test_dir));
    PrepareOptions {
        test_pattern: Some(opts.config.test_pattern.clone()),
        exclude,
        git_init: test_opts.git == Some(GitMode::Init),
        keep: opts.keep_workdir,
        template: None,
        slot: Some(slot_name(test_path_abs)),
    }
}

/// The deterministic workspace name of a test: `aptitude-t-<hash of its path>`. Repeat runs
/// of the test get the same cwd, so Claude Code's prompt cache (which includes the cwd)
/// carries over between them; concurrent runs get `-2`, `-3`, ... (see
/// [`workspace::SlotDir`]).
pub fn slot_name(test_path_abs: &Path) -> String {
    format!("aptitude-t-{}", crate::ledger::content_hash(&[&test_path_abs.to_string_lossy()], &[]))
}

/// Convert runner results into report entries. The id is the assertion's
/// `id:` when given, else its description.
pub fn assertion_reports(results: Vec<EvaluatedAssertion>) -> Vec<AssertionReport> {
    results
        .into_iter()
        .map(|r| {
            let (passed, message) = match r.result {
                TestResult::Pass => (true, None),
                TestResult::Fail { reason } => (false, Some(reason)),
            };
            AssertionReport {
                id: r.id,
                description: r.description,
                passed,
                message,
            }
        })
        .collect()
}

/// `claude --version` (`2.1.334 (Claude Code)` → `2.1.334`), for a session log without a
/// `version` field.
fn claude_version() -> Option<String> {
    let out = std::process::Command::new("claude").arg("--version").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace().next().filter(|v| out.status.success() && !v.is_empty()).map(str::to_string)
}

/// What one agent run produced.
struct AgentRun {
    tool_calls: Vec<ToolCall>,
    /// The decoded session (`None` when it could not be read and the live tail stood in).
    trace: Option<crate::trace::Trace>,
    stdout: Option<String>,
    session_log_path: Option<PathBuf>,
}

fn run_agent(
    harness: &AgentHarness,
    agent_type: AgentType,
    prompt: &str,
    config: ExecutionConfig,
    workdir: &Path,
    isolated: bool,
    opts: &RunOptions,
) -> Result<AgentRun> {
    let agent = harness
        .get_agent(agent_type)
        .ok_or_else(|| anyhow::anyhow!("Agent not found: {:?}", agent_type))?;
    let streaming = agent.supports_streaming();

    opts.emit(RunEvent::Started {
        agent: agent_type.as_str(),
        workdir,
        isolated,
        streaming,
    });

    if streaming {
        let handle = harness.execute_streaming(Some(agent_type), prompt, config)?;
        let mapping = agent.tool_mapping();
        let mut streamed = Vec::new();
        for event in &handle.receiver {
            let event = match event {
                StreamEvent::ToolCall(tc) => {
                    let normalized = ToolCall {
                        name: mapping.to_canonical(&tc.name),
                        ..tc
                    };
                    streamed.push(normalized.clone());
                    StreamEvent::ToolCall(normalized)
                }
                other => other,
            };
            opts.emit(RunEvent::Stream(&event));
        }
        let raw = handle.wait()?;
        // The live tail was display-only; assertions use the full decode
        // (outcomes + subagent calls). Fall back to the tail only if the
        // session log could not be parsed at all.
        let (tool_calls, trace) = match harness.collect_trace(Some(agent_type), &raw).and_then(|t| Ok((t.tool_calls()?, t))) {
            Ok((calls, trace)) => (calls, Some(trace)),
            Err(_) if raw.session_log_path.is_none() => (streamed, None),
            Err(e) => return Err(e),
        };
        Ok(AgentRun {
            tool_calls,
            trace,
            stdout: raw.stdout,
            session_log_path: raw.session_log_path,
        })
    } else {
        // `execute_trace` decodes the session and normalizes names.
        let (raw, trace) = harness.execute_trace(Some(agent_type), prompt, config)?;
        let tool_calls = trace.tool_calls()?;
        for tc in &tool_calls {
            opts.emit(RunEvent::Stream(&StreamEvent::ToolCall(tc.clone())));
        }
        Ok(AgentRun {
            tool_calls,
            trace: Some(trace),
            stdout: raw.stdout,
            session_log_path: raw.session_log_path,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(description: &str, result: TestResult) -> EvaluatedAssertion {
        EvaluatedAssertion {
            id: description.to_string(),
            description: description.to_string(),
            result,
        }
    }

    #[test]
    fn assertion_reports_map_results() {
        let reports = assertion_reports(vec![
            ev("Read called", TestResult::Pass),
            ev("Bash not called", TestResult::Fail { reason: "called 1 time".to_string() }),
            EvaluatedAssertion {
                id: "no-edits".to_string(),
                description: "Edit not called".to_string(),
                result: TestResult::Pass,
            },
        ]);
        assert_eq!(reports[2].id, "no-edits");
        assert_eq!(reports[2].description, "Edit not called");
        assert_eq!(reports[0].id, "Read called");
        assert!(reports[0].passed && reports[0].message.is_none());
        assert_eq!(reports[1].id, "Bash not called");
        assert!(!reports[1].passed);
        assert_eq!(reports[1].message.as_deref(), Some("called 1 time"));
    }

    fn write_test(dir: &Path, extra: &str) -> PathBuf {
        let p = dir.join("t.aptitude.yaml");
        std::fs::write(&p, format!("name: t\nprompt: p\n{extra}assertions: []\n")).unwrap();
        p
    }

    #[test]
    fn fixture_copy_excludes_test_file_and_without_files() {
        // The test file sits inside its own fixture under a name that the
        // configured test_pattern does not match.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("CLAUDE.md"), "steer").unwrap();
        std::fs::write(root.join("CLAUDE.without.md"), "base").unwrap();
        let path = root.join("check.yaml");
        std::fs::write(
            &path,
            "name: t\nprompt: p\nfixture: .\ncontext: [{path: CLAUDE.md, without: CLAUDE.without.md}]\nassertions: []\n",
        )
        .unwrap();
        let (_, topts) = crate::yaml::load_test_with_options(&path).unwrap();
        let opts = RunOptions::new();
        assert!(!crate::discovery::matches_pattern(&path, &opts.config.test_pattern));

        let popts = prepare_options(&path, &topts, &root, &opts);
        let ws = workspace::prepare(&root, &[], &popts).unwrap();
        assert!(ws.path().join("CLAUDE.md").is_file());
        assert!(!ws.path().join("check.yaml").exists(), "test file copied into fixture");
        assert!(!ws.path().join("CLAUDE.without.md").exists(), "without file copied");
    }

    #[test]
    fn from_context_and_extra_transforms_applied_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("skills/x")).unwrap();
        std::fs::write(root.join("skills/x/SKILL.md"), "real").unwrap();
        std::fs::create_dir_all(root.join("t/fixture/.claude/skills/x")).unwrap();
        std::fs::write(root.join("t/fixture/.claude/skills/x/SKILL.md"), "stale").unwrap();
        std::fs::write(root.join("t/fixture/CLAUDE.md"), "c").unwrap();
        let path = root.join("t/t.aptitude.yaml");
        std::fs::write(
            &path,
            "name: t\nprompt: p\nfixture: fixture\ncontext: [{path: .claude/skills/x, from: ../skills/x}, CLAUDE.md]\nassertions: []\n",
        )
        .unwrap();
        let (_, topts) = crate::yaml::load_test_with_options(&path).unwrap();
        let test_dir = root.join("t");
        let fx = test_dir.join("fixture");
        let prep = |opts: &RunOptions| {
            let mut w = Vec::new();
            let ts = workspace_transforms(&topts, &test_dir, true, opts, &mut w).unwrap();
            workspace::prepare(&fx, &ts, &prepare_options(&path, &topts, &test_dir, opts)).unwrap()
        };

        // With context: the repo's skill replaces the fixture's copy.
        let ws = prep(&RunOptions::new());
        let skill = ws.path().join(".claude/skills/x/SKILL.md");
        assert_eq!(std::fs::read_to_string(&skill).unwrap(), "real");

        // Extra transforms run after the copy-in, so they edit the real content.
        let opts = RunOptions {
            extra_transforms: vec![Transform::Replace(".claude/skills/x/SKILL.md".into(), "variant".into())],
            ..RunOptions::new()
        };
        let ws = prep(&opts);
        assert_eq!(std::fs::read_to_string(ws.path().join(".claude/skills/x/SKILL.md")).unwrap(), "variant");
        assert!(ws.path().join("CLAUDE.md").is_file());

        // Without context: the copied-in skill and CLAUDE.md are removed.
        let opts = RunOptions { without_context: true, ..RunOptions::new() };
        let ws = prep(&opts);
        assert!(!ws.path().join(".claude/skills/x").exists());
        assert!(!ws.path().join("CLAUDE.md").exists());

        // No fixture: from: and extra transforms are errors.
        let mut w = Vec::new();
        assert!(workspace_transforms(&topts, &test_dir, false, &RunOptions::new(), &mut w).is_err());
        let opts = RunOptions {
            extra_transforms: vec![Transform::Remove("x".into())],
            ..RunOptions::new()
        };
        assert!(workspace_transforms(&TestOptions::default(), &test_dir, false, &opts, &mut w).is_err());
    }

    #[test]
    fn without_context_requires_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_test(dir.path(), "");
        let (test, topts) = crate::yaml::load_test_with_options(&path).unwrap();
        let opts = RunOptions { without_context: true, ..RunOptions::new() };
        let err = execute_test_with_options(&test, &topts, &path, &opts).unwrap_err();
        assert!(err.to_string().contains("requires a fixture"), "{err}");
    }

    #[test]
    fn missing_fixture_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_test(dir.path(), "fixture: nope\n");
        let (test, topts) = crate::yaml::load_test_with_options(&path).unwrap();
        let err = execute_test_with_options(&test, &topts, &path, &RunOptions::new()).unwrap_err();
        assert!(err.to_string().contains("Fixture directory not found"), "{err}");
    }

    #[test]
    fn unknown_test_agent_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_test(dir.path(), "agent: nope\n");
        let (test, topts) = crate::yaml::load_test_with_options(&path).unwrap();
        let err = execute_test_with_options(&test, &topts, &path, &RunOptions::new()).unwrap_err();
        assert!(err.to_string().contains("Unknown agent"), "{err}");
    }

    #[test]
    fn json_report_round_trip() {
        let report = TestReport {
            name: "t".into(),
            assertions: assertion_reports(vec![ev("Read called", TestResult::Pass)]),
            session_id: Some("id".into()),
            session_log_path: Some("/x/id.jsonl".into()),
            workdir: Some("/private/var/aptitude-x".into()),
            change_set: Some(Default::default()),
            stdout: None,
            warnings: vec![TEST_FILE_IN_WORKDIR_WARNING.into()],
            evidence: Some(Default::default()),
            usage: Some(crate::ledger::Usage { input: 1, ..Default::default() }),
            model_id: Some("claude-sonnet-5-5".into()),
            weighted_tokens: Some(1),
        };
        let reports = vec![report.clone(), report];
        let json = serde_json::to_string_pretty(&reports).unwrap();
        let back: Vec<TestReport> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, reports);
    }
}
