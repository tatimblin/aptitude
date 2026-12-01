use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

use aptitude::agents::ToolNameMapping;
use aptitude::agents::{AgentHarness, AgentOptions, AgentType, ExecutionConfig};
use aptitude::output::{OutputConfig, OutputFormatter};
use aptitude::parser::ToolCall;
use aptitude::streaming::{StreamEvent, StreamHandle};

#[cfg(feature = "yaml")]
use aptitude::cli::{self, lint::LintArgs, profile::ProfileArgs};

#[derive(Parser)]
#[command(name = "aptitude")]
#[command(about = "Test harness for AI agent steering: lint it, run tests against it, profile its use", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Is my steering broken? Lint steering files (static, no agent runs)
    #[cfg(feature = "yaml")]
    Lint(LintArgs),

    /// Does my steering work? Run tests and trigger files (executes the agent)
    #[cfg(feature = "yaml")]
    Run(Box<run_cmd::RunArgs>),

    /// What does my steering cost, and what does the agent use? (session logs)
    #[cfg(feature = "yaml")]
    Profile(ProfileArgs),

    /// Analyze an existing session log against a test (no execution)
    #[cfg(feature = "yaml")]
    Analyze {
        /// Path to test YAML file
        test: PathBuf,

        /// Path to session JSONL file
        session: PathBuf,

        /// Agent that produced this session (for tool name normalization)
        #[arg(short, long)]
        agent: Option<String>,
    },

    /// List available agents
    Agents,

    /// Execute an agent with a prompt and display its tool calls (no assertions)
    Log {
        /// The prompt to send to the agent
        prompt: String,

        /// Working directory for agent execution
        #[arg(short, long)]
        workdir: Option<PathBuf>,

        /// Agent to use (default: claude)
        #[arg(short, long)]
        agent: Option<String>,

        /// Model to use (passed to the agent via --model)
        #[arg(short, long)]
        model: Option<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let harness = AgentHarness::new();

    match cli.command {
        #[cfg(feature = "yaml")]
        Commands::Lint(args) => exit_with(cli::lint::run(&args)?),
        #[cfg(feature = "yaml")]
        Commands::Run(args) => exit_with(run_cmd::run(&args)?),
        #[cfg(feature = "yaml")]
        Commands::Profile(args) => exit_with(cli::profile::run(&args)?),
        #[cfg(feature = "yaml")]
        Commands::Analyze { test, session, agent } => {
            let agent_type = parse_agent_type(agent.as_deref())?;
            exit_with(run_cmd::analyze_session(&harness, &test, &session, agent_type)?);
        }
        Commands::Agents => list_agents(&harness),
        Commands::Log { prompt, workdir, agent, model } => {
            let agent_type = parse_agent_type(agent.as_deref())?;
            log_command(&harness, &prompt, workdir.as_deref(), agent_type, model.as_deref())?;
        }
    }
    Ok(())
}

/// Exit the process with `code` unless it is 0.
#[cfg(feature = "yaml")]
fn exit_with(code: i32) {
    if code != 0 {
        std::process::exit(code);
    }
}

fn parse_agent_type(agent: Option<&str>) -> Result<Option<AgentType>> {
    match agent {
        None => Ok(None),
        Some(name) => AgentType::from_str(name)
            .ok_or_else(|| anyhow::anyhow!("Unknown agent: '{}'. Use 'aptitude agents' to list available agents.", name))
            .map(Some),
    }
}

fn list_agents(harness: &AgentHarness) {
    println!();
    println!("Registered agents:");
    for name in harness.registered_agents() {
        let available = harness.get_agent(AgentType::from_str(name).unwrap()).map(|a| a.is_available()).unwrap_or(false);
        let status = if available { "\x1b[32mavailable\x1b[0m" } else { "\x1b[31mnot found\x1b[0m" };
        println!("  - {} ({})", name, status);
    }
    println!();
}

/// Drain all events from a stream handle, normalizing tool names and printing live.
///
/// Returns the collected (normalized) tool calls.
fn drain_stream_events(
    handle: &StreamHandle,
    mapping: &ToolNameMapping,
    formatter: &OutputFormatter,
    verbose: bool,
) -> Vec<ToolCall> {
    let mut tool_calls = Vec::new();
    for event in &handle.receiver {
        if let StreamEvent::ToolCall(tc) = &event {
            let normalized = ToolCall { name: mapping.to_canonical(&tc.name), ..tc.clone() };
            print_stream_event(&StreamEvent::ToolCall(normalized.clone()), formatter, verbose);
            tool_calls.push(normalized);
        } else {
            print_stream_event(&event, formatter, verbose);
        }
    }
    tool_calls
}

fn print_stream_event(event: &StreamEvent, formatter: &OutputFormatter, verbose: bool) {
    match event {
        StreamEvent::ToolCall(tc) => {
            println!("  {}", formatter.format_tool_call(tc));
        }
        StreamEvent::SessionDetected(path) => {
            let formatted = formatter.format_session_path(path, verbose);
            println!("  \x1b[2m[session: {}]\x1b[0m", formatted);
        }
        StreamEvent::Error(msg) => {
            eprintln!("  \x1b[33m[stream error: {}]\x1b[0m", msg);
        }
    }
}

/// Resolve the tool name mapping for a given agent type.
fn get_mapping(harness: &AgentHarness, agent_type: Option<AgentType>) -> Result<ToolNameMapping> {
    let resolved = agent_type.unwrap_or(AgentType::Claude);
    let agent = harness.get_agent(resolved).ok_or_else(|| anyhow::anyhow!("Agent not found: {:?}", resolved))?;
    Ok(agent.tool_mapping().clone())
}

fn log_command(
    harness: &AgentHarness,
    prompt: &str,
    workdir: Option<&Path>,
    cli_agent: Option<AgentType>,
    model: Option<&str>,
) -> Result<()> {
    let agent_name = cli_agent.map(|a| a.as_str()).unwrap_or("claude");

    println!();
    println!("Executing {} with prompt: \"{}\"", agent_name, prompt);
    println!("Agent: {}", agent_name);
    println!();

    let mut config = ExecutionConfig::new().with_options(AgentOptions { model: model.map(str::to_string), ..Default::default() });
    if let Some(dir) = workdir {
        config = config.with_working_dir(dir.to_path_buf());
    }

    let mapping = get_mapping(harness, cli_agent)?;
    let canonical_workdir = workdir.and_then(|d| d.canonicalize().ok());
    let formatter = OutputFormatter::new(OutputConfig::verbose()).with_workdir(canonical_workdir);

    let resolved_type = cli_agent.unwrap_or(AgentType::Claude);
    let agent = harness.get_agent(resolved_type).ok_or_else(|| anyhow::anyhow!("Agent not found: {:?}", resolved_type))?;

    let (tool_calls, stdout, session_log_path) = if agent.supports_streaming() {
        println!("Tool calls (live):");
        println!("{}", "─".repeat(60));
        let handle = harness.execute_streaming(cli_agent, prompt, config)?;
        let tool_calls = drain_stream_events(&handle, &mapping, &formatter, false);
        println!("{}", "─".repeat(60));
        let raw_result = handle.wait()?;
        // Live tail is display-only; report the authoritative re-parse.
        let tool_calls = harness.collect_tool_calls(cli_agent, &raw_result).unwrap_or(tool_calls);
        (tool_calls, raw_result.stdout, raw_result.session_log_path)
    } else {
        println!("Tool calls:");
        println!("{}", "─".repeat(60));
        let output = harness.execute(cli_agent, prompt, config)?;
        let tool_calls = output.result.tool_calls.clone();
        formatter.print_tool_calls(&tool_calls, true);
        println!("{}", "─".repeat(60));
        (tool_calls, output.stdout, output.session_log_path)
    };

    println!();
    println!("Total: {} tool call(s)", tool_calls.len());
    if let Some(stdout) = &stdout {
        if !stdout.trim().is_empty() {
            println!();
            println!("Response:");
            println!("{}", stdout);
        }
    }
    if let Some(log_path) = &session_log_path {
        println!();
        println!("Session log: {}", formatter.format_session_path(log_path, false));
    }
    Ok(())
}

/// `aptitude run` and `aptitude analyze` (the YAML test format).
#[cfg(feature = "yaml")]
mod run_cmd {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};

    use super::{parse_agent_type, print_stream_event};
    use aptitude::agents::{AgentHarness, AgentType};
    use aptitude::config::{Config, McpMode, RunSettings};
    use aptitude::discovery::discover_tests;
    use aptitude::evidence::LedgerTarget;
    use aptitude::execute::{assertion_reports, execute_test_with_options, RunEvent, RunOptions};
    use aptitude::output::{OutputConfig, OutputFormatter};
    use aptitude::report::{AssertionReport, TestReport};
    use aptitude::run::triggers::{self, LiveTriggerRunner, TriggerContext, TriggerFile, TriggerOutcome, TriggerSettings};
    use aptitude::run::{changed, variant};
    use aptitude::yaml::{load_test_with_options, run_yaml_test_for_agent};

    /// Arguments of `aptitude run`.
    #[derive(clap::Args, Debug, Default)]
    pub struct RunArgs {
        /// Test file, trigger file or directory (default: the current directory)
        pub path: Option<PathBuf>,

        /// Test file pattern (overrides config; trigger files are skipped when set)
        #[arg(short, long, help_heading = "Test selection")]
        pub pattern: Option<String>,

        /// Root directory for test discovery (overrides config)
        #[arg(short, long, help_heading = "Test selection")]
        pub root: Option<PathBuf>,

        /// Disable recursive directory scanning
        #[arg(long, help_heading = "Test selection")]
        pub no_recursive: bool,

        /// Path to config file (default: auto-discover)
        #[arg(short, long, help_heading = "Test selection")]
        pub config: Option<PathBuf>,

        /// Only the tests and trigger files covering steering changed since REF (default: the
        /// merge-base with origin/HEAD, main or master)
        #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "REF", help_heading = "Test selection")]
        pub changed: Option<String>,

        /// Print what would run and stop (with --without: tests, cached runs and planned runs)
        #[arg(long, help_heading = "Test selection")]
        pub list_tests: bool,

        /// Remove/replace the tests' `context:` paths in the workspace before running
        #[arg(long, help_heading = "Steering variants")]
        pub without_context: bool,

        /// Measure one steering item (`path:line` or item id): run as-is, without context and
        /// without the item, and compare per assertion. No PATH: the covering tests
        #[arg(long, value_name = "ITEM", conflicts_with_all = ["without_context", "changed"], help_heading = "Steering variants")]
        pub without: Option<String>,

        /// Runs per test (default 1; `prune.runs` with --without; `trigger.runs` for trigger
        /// files). With --without, ledger runs of the same steering count toward N
        #[arg(long, value_name = "N", help_heading = "Steering variants")]
        pub runs: Option<u32>,

        /// Print assertion discrimination (as-is vs --without-context) from the run ledger;
        /// run nothing
        #[arg(long, help_heading = "Steering variants")]
        pub stats: bool,

        /// Agent to use (overrides the test file)
        #[arg(short, long, help_heading = "Agent options")]
        pub agent: Option<String>,

        /// Model for the agent
        #[arg(short, long, help_heading = "Agent options")]
        pub model: Option<String>,

        /// Agent permission mode (e.g. acceptEdits)
        #[arg(long, help_heading = "Agent options")]
        pub permission_mode: Option<String>,

        /// Tools the agent may use without prompting (comma-separated or repeatable)
        #[arg(long, value_delimiter = ',', help_heading = "Agent options")]
        pub allowed_tools: Vec<String>,

        /// Tools the agent may not use (comma-separated or repeatable)
        #[arg(long, value_delimiter = ',', help_heading = "Agent options")]
        pub disallowed_tools: Vec<String>,

        /// Extra raw argument for the agent CLI (repeatable; appended)
        #[arg(long = "agent-arg", allow_hyphen_values = true, help_heading = "Agent options")]
        pub agent_args: Vec<String>,

        /// Working directory for the agent (when the test has no fixture)
        #[arg(short, long, help_heading = "Agent options")]
        pub workdir: Option<PathBuf>,

        /// Fixture directory to copy into the temp workdir (overrides the test's `fixture:`)
        #[arg(long, help_heading = "Agent options")]
        pub fixture: Option<PathBuf>,

        /// Keep the temp workdir after the run
        #[arg(long, help_heading = "Agent options")]
        pub keep_workdir: bool,

        /// Verbose output (show tool calls as they happen)
        #[arg(short, long, help_heading = "Output")]
        pub verbose: bool,

        /// Print the result as JSON; no other stdout output
        #[arg(long, help_heading = "Output")]
        pub json: bool,
    }

    impl RunArgs {
        /// The CLI layer of the run settings.
        fn settings(&self) -> RunSettings {
            let list = |v: &Vec<String>| {
                if v.is_empty() {
                    None
                } else {
                    Some(v.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
                }
            };
            RunSettings {
                permission_mode: self.permission_mode.clone(),
                allowed_tools: list(&self.allowed_tools),
                disallowed_tools: list(&self.disallowed_tools),
                model: self.model.clone(),
                agent_args: self.agent_args.clone(),
                ..Default::default()
            }
        }

        fn path(&self) -> PathBuf {
            self.path.clone().unwrap_or_else(|| PathBuf::from("."))
        }
    }

    /// Everything a plain run needs to execute and render tests.
    struct RunContext<'a> {
        args: &'a RunArgs,
        agent: Option<AgentType>,
        config: Config,
    }

    /// Run `aptitude run`; returns the exit code.
    pub fn run(args: &RunArgs) -> Result<i32> {
        let agent = parse_agent_type(args.agent.as_deref())?;
        if args.runs == Some(0) {
            anyhow::bail!("--runs must be at least 1");
        }
        let path = args.path();
        if args.stats {
            return print_stats(args, &path);
        }
        if let Some(target) = &args.without {
            return run_without(args, target);
        }
        if let Some(base) = &args.changed {
            return run_changed(args, base, agent);
        }
        if path.is_file() {
            let start = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let (config, _) = load_or_discover_config(start, args.config.as_deref())?;
            let tctx = trigger_context(&project_root_of(&path));
            if let Some(file) = tctx.as_ref().and_then(|c| c.file_at(&path)) {
                if args.list_tests {
                    println!("{}", path.display());
                    return Ok(0);
                }
                let ctx = RunContext { args, agent, config };
                let outcome = run_triggers(&ctx, tctx.as_ref().unwrap(), &[file])?;
                return finish(&ctx, Vec::new(), outcome, Some(true));
            }
            if args.list_tests {
                println!("{}", path.display());
                return Ok(0);
            }
            let ctx = RunContext { args, agent, config };
            let reports = run_tests(&ctx, &[path])?;
            return finish(&ctx, reports, None, Some(false));
        }

        let (config, config_dir) = load_or_discover_config(&path, args.config.as_deref())?;
        let config = config.with_overrides(args.pattern.clone(), args.root.clone(), args.no_recursive);
        let search_root = config.search_dir(&path, config_dir.as_deref());
        let tests = discover_tests(&search_root, &config)?;
        let (tctx, tfiles) = if args.pattern.is_some() {
            (None, Vec::new())
        } else {
            let c = trigger_context(&project_root_of(&search_root));
            let files = c.as_ref().map(|c| c.files_under(&search_root)).unwrap_or_default();
            (c, files)
        };
        if args.list_tests {
            println!();
            println!("Discovered {} test file(s):", tests.len());
            for p in &tests {
                println!("  {}", p.display());
            }
            if !tfiles.is_empty() {
                println!("Discovered {} trigger file(s):", tfiles.len());
                let cwd = std::env::current_dir().and_then(|c| c.canonicalize()).unwrap_or_default();
                for f in &tfiles {
                    let shown = f.path.strip_prefix(&cwd).unwrap_or(&f.path);
                    println!("  {}  ({})", shown.display(), f.skill.name);
                }
            }
            println!();
            return Ok(0);
        }
        let ctx = RunContext { args, agent, config };
        if tests.is_empty() && tfiles.is_empty() {
            println!();
            println!("No test files found matching pattern '{}' in {:?}", ctx.config.test_pattern, search_root);
            return Ok(0);
        }
        if !args.json && !tests.is_empty() {
            println!();
            println!("Found {} test file(s) matching '{}'", tests.len(), ctx.config.test_pattern);
        }
        let reports = run_tests(&ctx, &tests)?;
        let outcome = match (&tctx, tfiles.is_empty()) {
            (Some(t), false) => run_triggers(&ctx, t, &tfiles)?,
            _ => None,
        };
        finish(&ctx, reports, outcome, None)
    }

    /// The trigger context of `root`, or `None` (with a note on stderr) when it cannot load.
    fn trigger_context(root: &Path) -> Option<TriggerContext> {
        match TriggerContext::load(root) {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!("note: trigger files skipped: {e:#}");
                None
            }
        }
    }

    /// Print the summary (or JSON) and return the exit code. `single`: `Some(false)` for one
    /// test file, `Some(true)` for one trigger file, `None` for a directory.
    fn finish(ctx: &RunContext, reports: Vec<TestReport>, triggers: Option<TriggerOutcome>, single: Option<bool>) -> Result<i32> {
        let tests_ok = reports.iter().all(TestReport::passed);
        let triggers_ok = triggers.as_ref().is_none_or(|t| t.passed);
        if ctx.args.json {
            match (single, &triggers) {
                (Some(false), _) if reports.len() == 1 => print_json(&reports[0])?,
                (Some(true), Some(t)) => print_json(t)?,
                (_, Some(t)) => print_json(&serde_json::json!({ "tests": reports, "triggers": t }))?,
                (_, None) => print_json(&reports)?,
            }
        } else {
            if let Some(t) = &triggers {
                println!();
                print!("{}", t.render_text());
            }
            if single.is_none() || reports.len() > 1 {
                let passed = reports.iter().filter(|r| r.passed()).count();
                println!();
                println!("Total: {} passed, {} failed", passed, reports.len() - passed);
                if let Some(t) = &triggers {
                    let bad = t.report.skills.iter().filter(|s| !s.breaches(&t.thresholds).is_empty()).count();
                    println!("Trigger files: {} within thresholds, {} not", t.report.skills.len() - bad, bad);
                }
            }
        }
        Ok(i32::from(!(tests_ok && triggers_ok)))
    }

    /// Run each test `--runs` times (with the live display unless `--json`). A test that
    /// errors becomes a failing report.
    fn run_tests(ctx: &RunContext, tests: &[PathBuf]) -> Result<Vec<TestReport>> {
        let n = ctx.args.runs.unwrap_or(1);
        let mut out = Vec::new();
        for path in tests {
            let mut passed = 0;
            for i in 0..n {
                if n > 1 && !ctx.args.json {
                    println!();
                    println!("Run {}/{n} of {}", i + 1, path.display());
                }
                let report = if ctx.args.json {
                    execute_one(ctx, path).unwrap_or_else(|e| error_report(path, &e))
                } else {
                    match run_single_test(ctx, path) {
                        Ok(r) => r,
                        Err(e) => {
                            println!("\x1b[31mError running {:?}: {:#}\x1b[0m", path, e);
                            error_report(path, &e)
                        }
                    }
                };
                passed += u32::from(report.passed());
                out.push(report);
            }
            if n > 1 && !ctx.args.json {
                println!("{}: {passed}/{n} runs passed", path.display());
            }
            if tests.len() > 1 && !ctx.args.json {
                println!();
                println!("{}", "─".repeat(60));
            }
        }
        Ok(out)
    }

    /// Run trigger files with the CLI's `--runs` / `--model`.
    fn run_triggers(ctx: &RunContext, tctx: &TriggerContext, files: &[TriggerFile]) -> Result<Option<TriggerOutcome>> {
        if files.is_empty() {
            return Ok(None);
        }
        let settings = TriggerSettings {
            runs: ctx.args.runs,
            model: ctx.args.model.clone(),
            allow_mcp: ctx.config.defaults.mcp == Some(McpMode::Allow),
            ledger: ctx.config.ledger.then(|| LedgerTarget { root: tctx.root.clone(), source: "run".into() }),
        };
        triggers::run(tctx, files, &settings, &LiveTriggerRunner).map(Some)
    }

    /// `--changed[=<ref>]`: the covering tests and trigger files of changed steering.
    fn run_changed(args: &RunArgs, base: &str, agent: Option<AgentType>) -> Result<i32> {
        let root = project_root_of(&args.path());
        let plan = changed::plan(&root, Some(base).filter(|b| !b.is_empty()))?;
        if args.list_tests {
            print!("{}", changed::render(&plan));
            return Ok(0);
        }
        eprint!("{}", changed::render(&plan));
        let (config, _) = load_or_discover_config(&root, args.config.as_deref())?;
        let ctx = RunContext { args, agent, config };
        let tests: Vec<PathBuf> = plan.selection.tests.iter().map(|t| root.join(&t.test)).collect();
        let reports = run_tests(&ctx, &tests)?;
        let names: Vec<&str> = plan.selection.skills.iter().map(|c| c.skill.name.as_str()).collect();
        let outcome = match names.is_empty() {
            true => None,
            false => {
                let tctx = TriggerContext::load(&root)?;
                let files = tctx.files_of(&names);
                run_triggers(&ctx, &tctx, &files)?
            }
        };
        finish(&ctx, reports, outcome, None)
    }

    /// `--without <item>`: the three-arm comparison (or its plan with `--list-tests`).
    fn run_without(args: &RunArgs, target: &str) -> Result<i32> {
        let cwd = std::env::current_dir()?;
        let start = args.path.as_deref().map(|p| cwd.join(p)).unwrap_or_else(|| cwd.clone());
        let root = project_root_of(&start);
        let (lint_cfg, cfg_path) = aptitude::lint::LintConfig::discover(&root)?;
        let (config, _) = load_or_discover_config(&root, args.config.as_deref())?;
        let model = aptitude::steering::build(&root, &aptitude::cli::steering_config(&root, &lint_cfg.steering))?;
        let item = variant::resolve_target(&model, &root, &cwd, target)?;
        let selection = match &args.path {
            None => variant::Selection::Covering,
            Some(p) => {
                let files = if p.is_file() {
                    vec![p.clone()]
                } else {
                    discover_tests(p, &config.clone().with_overrides(args.pattern.clone(), None, args.no_recursive))?
                };
                let rel: Vec<PathBuf> = files.iter().map(|f| variant::repo_relative(&root, &cwd, f)).collect();
                if let Some(out) = rel.iter().find(|r| r.is_absolute() || r.starts_with("..")) {
                    anyhow::bail!("{}: not inside {}", out.display(), root.display());
                }
                variant::Selection::Tests(rel)
            }
        };
        let opts = variant::VariantOptions {
            runs: args.runs.unwrap_or(lint_cfg.prune.runs),
            cli: args.settings(),
            config: config.clone(),
            stats: aptitude::stats::StatsConfig::load(cfg_path.as_deref())?,
            persist: config.ledger,
            selection,
        };
        if args.list_tests {
            let plan = variant::plan(&model, &root, &item.id, &opts)?;
            if args.json {
                print_json(&plan)?;
            } else {
                print!("{}", variant::render_plan_text(&plan));
            }
            return Ok(0);
        }
        let runner = variant::LiveRunner { config };
        let report = variant::measure(&model, &root, &item.id, &opts, &runner, &|l| eprintln!("  {l}"))?;
        if args.json {
            print_json(&report)?;
        } else {
            print!("{}", variant::render_text(&report));
        }
        Ok(0)
    }

    /// Load config from explicit path or discover from directory. A config file that exists
    /// but can't be parsed is an error.
    fn load_or_discover_config(start_dir: &Path, explicit_path: Option<&Path>) -> Result<(Config, Option<PathBuf>)> {
        match explicit_path {
            Some(path) => Config::load(path).map(|(c, d)| (c, Some(d))),
            None => Ok(Config::try_discover(start_dir)?
                .map(|(c, d)| (c, Some(d)))
                .unwrap_or_else(|| (Config::default(), None))),
        }
    }

    /// The project root a test belongs to (where its runs are recorded).
    fn project_root_of(test_path: &Path) -> PathBuf {
        let abs = test_path.canonicalize().unwrap_or_else(|_| test_path.to_path_buf());
        let dir = if abs.is_dir() { abs.as_path() } else { abs.parent().unwrap_or(Path::new(".")) };
        aptitude::cli::lint::project_root(dir)
    }

    /// `aptitude run --stats`: discrimination for the tests at `path`, from the ledger.
    fn print_stats(args: &RunArgs, path: &Path) -> Result<i32> {
        let project = project_root_of(path);
        let tests: Vec<PathBuf> = if path.is_file() {
            vec![path.to_path_buf()]
        } else {
            let (config, config_dir) = load_or_discover_config(path, args.config.as_deref())?;
            let config = config.with_overrides(args.pattern.clone(), args.root.clone(), args.no_recursive);
            discover_tests(&config.search_dir(path, config_dir.as_deref()), &config)?
        };
        let rel: Vec<PathBuf> = tests.iter().map(|t| aptitude::evidence::rel_to(&project, t)).collect();
        let cfg_file = args.config.clone().or_else(|| aptitude::config::find_config_file(&project));
        let cfg = aptitude::stats::StatsConfig::load(cfg_file.as_deref())?;
        let stats = aptitude::stats::compute(&project, &aptitude::ledger::read(&project), Some(&rel), &cfg);
        if args.json {
            print_json(&stats)?;
        } else {
            print!("{}", aptitude::stats::render_text(&stats, &cfg));
        }
        Ok(0)
    }

    fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
        println!("{}", serde_json::to_string_pretty(value)?);
        Ok(())
    }

    /// Print assertion results and summary. Returns true if all passed.
    fn print_results(results: &[AssertionReport]) -> bool {
        let mut passed = 0;
        let mut failed = 0;
        for r in results {
            if r.passed {
                println!("  \x1b[32m✓\x1b[0m {}", r.description);
                passed += 1;
            } else {
                println!("  \x1b[31m✗\x1b[0m {}", r.description);
                println!("    └─ {}", r.message.as_deref().unwrap_or("unknown error"));
                failed += 1;
            }
        }
        let color = if failed == 0 { "32" } else { "31" };
        println!();
        println!("\x1b[{color}mResults: {}/{} passed\x1b[0m", passed, passed + failed);
        failed == 0
    }

    /// The run-evidence notes, when there are any.
    fn print_evidence(ev: &aptitude::evidence::Evidence, passed: bool) {
        let notes = ev.notes(passed);
        if notes.is_empty() {
            return;
        }
        println!("Run evidence:");
        for n in notes {
            println!("  \x1b[33m•\x1b[0m {}", n);
        }
        println!();
    }

    /// Build the library run options for one test.
    fn run_options<'a>(ctx: &RunContext, test_path: &Path) -> RunOptions<'a> {
        RunOptions {
            agent: ctx.agent,
            workdir: ctx.args.workdir.clone(),
            cli: ctx.args.settings(),
            config: ctx.config.clone(),
            fixture: ctx.args.fixture.clone(),
            without_context: ctx.args.without_context,
            keep_workdir: ctx.args.keep_workdir,
            needs_snapshot: false,
            on_event: None,
            extra_transforms: Vec::new(),
            ledger: ctx.config.ledger.then(|| LedgerTarget { root: project_root_of(test_path), source: "run".into() }),
        }
    }

    /// Execute one test without any terminal output (used by `--json`).
    fn execute_one(ctx: &RunContext, test_path: &Path) -> Result<TestReport> {
        let (test, test_opts) = load_test_with_options(test_path).context("Failed to load test file")?;
        execute_test_with_options(&test, &test_opts, test_path, &run_options(ctx, test_path))
    }

    /// Live terminal display driven by [`RunEvent`]s.
    struct LiveDisplay {
        verbose: bool,
        formatter: OutputFormatter,
        agent_name: String,
    }

    impl LiveDisplay {
        fn on_event(&mut self, event: &RunEvent<'_>) {
            match event {
                RunEvent::Started { agent, workdir, isolated, streaming } => {
                    self.agent_name = agent.to_string();
                    self.formatter = OutputFormatter::new(OutputConfig::verbose()).with_workdir(Some(workdir.to_path_buf()));
                    println!("Agent: {}", agent);
                    if *isolated {
                        println!("Workdir: {}", workdir.display());
                    }
                    println!();
                    println!("Executing {}...", agent);
                    println!();
                    println!("{}", if *streaming { "Tool calls (live):" } else { "Tool calls:" });
                    println!("{}", "─".repeat(40));
                }
                RunEvent::Stream(ev) => print_stream_event(ev, &self.formatter, self.verbose),
                RunEvent::Finished { session_log_path } => {
                    println!("{}", "─".repeat(40));
                    println!();
                    println!("{} finished. Evaluating assertions...", self.agent_name);
                    if let Some(log_path) = session_log_path {
                        println!("Session log: {}", self.formatter.format_session_path(log_path, self.verbose));
                    }
                    println!();
                }
            }
        }
    }

    /// Run one test with the live text display.
    fn run_single_test(ctx: &RunContext, test_path: &Path) -> Result<TestReport> {
        let (test, test_opts) = load_test_with_options(test_path).context("Failed to load test file")?;

        println!();
        println!("Running: \"{}\"", test.name);
        println!("Prompt: \"{}\"", test.prompt);

        let display = RefCell::new(LiveDisplay {
            verbose: ctx.args.verbose,
            formatter: OutputFormatter::new(OutputConfig::verbose()),
            agent_name: String::new(),
        });
        let mut opts = run_options(ctx, test_path);
        opts.on_event = Some(Box::new(|ev: &RunEvent<'_>| display.borrow_mut().on_event(ev)));
        let report = execute_test_with_options(&test, &test_opts, test_path, &opts)?;
        drop(opts);

        for warning in &report.warnings {
            println!("\x1b[33mWarning: {}\x1b[0m", warning);
        }
        if !report.warnings.is_empty() {
            println!();
        }
        if let Some(ev) = &report.evidence {
            print_evidence(ev, report.passed());
        }
        let test_passed = print_results(&report.assertions);
        if let (true, Some(dir)) = (ctx.args.keep_workdir, &report.workdir) {
            println!("Workdir kept: {}", dir.display());
        }
        let output_config = if ctx.args.verbose { OutputConfig::verbose() } else { OutputConfig::new() };
        OutputFormatter::new(output_config)
            .with_workdir(report.workdir.clone())
            .print_response(report.stdout.as_deref(), test_passed);
        Ok(report)
    }

    /// A failing report standing in for a test that errored.
    fn error_report(path: &Path, err: &anyhow::Error) -> TestReport {
        TestReport {
            name: path.display().to_string(),
            assertions: vec![AssertionReport {
                id: "error".to_string(),
                description: "test executed".to_string(),
                passed: false,
                message: Some(format!("{:#}", err)),
            }],
            ..Default::default()
        }
    }

    /// `aptitude analyze`: evaluate a test against an existing session log.
    pub fn analyze_session(
        harness: &AgentHarness,
        test_path: &Path,
        session_path: &Path,
        cli_agent: Option<AgentType>,
    ) -> Result<i32> {
        let (test, test_opts) = load_test_with_options(test_path).context("Failed to load test file")?;
        let agent_type = cli_agent.or_else(|| test.agent.as_ref().and_then(|s| AgentType::from_str(s))).unwrap_or(AgentType::Claude);

        let formatter = OutputFormatter::with_defaults();
        println!();
        println!("Analyzing: \"{}\"", test.name);
        println!("Session: {}", formatter.format_session_path(session_path, false));
        println!("Agent: {}", agent_type.as_str());
        println!();

        let tool_calls = harness.parse_session_file(Some(agent_type), session_path)?;
        println!("Found {} tool calls", tool_calls.len());
        println!();
        for call in &tool_calls {
            let params_preview =
                call.params.get("file_path").or_else(|| call.params.get("command")).and_then(|v| v.as_str()).unwrap_or("");
            let time = call.timestamp.get(11..19).unwrap_or("??:??:??");
            println!("[{}] {}: {}", time, call.name, params_preview);
        }
        println!();
        println!("Evaluating assertions...");
        println!();

        // Stdout and the change set are not available in analyze mode; the workdir comes
        // from the session's `cwd`.
        let workdir = session_cwd(session_path);
        let grading_agent = harness.get_agent(agent_type);
        let results =
            run_yaml_test_for_agent(&test, &tool_calls, &None, grading_agent, workdir.as_deref(), None, grading_agent.map(|a| a.as_ref()));
        let reports = assertion_reports(results);
        let test_dir = test_path.canonicalize()?.parent().map(Path::to_path_buf).unwrap_or_default();
        let fixture = test_opts.fixture.as_ref().map(|f| test_dir.join(f));
        let skills = aptitude::evidence::installed_skills(&test_opts, &test_dir, fixture.as_deref());
        let allowed = test_opts.run_settings().allowed_tools.unwrap_or_default();
        let ev = aptitude::evidence::analyze(aptitude::evidence::EvidenceInput {
            calls: &tool_calls,
            session_log: Some(session_path),
            workdir: workdir.as_deref(),
            skills: &skills,
            allowed_tools: &allowed,
        });
        print_evidence(&ev, reports.iter().all(|r| r.passed));
        Ok(i32::from(!print_results(&reports)))
    }

    /// The `cwd` of the first JSONL line in a session log that has one.
    fn session_cwd(session_path: &Path) -> Option<PathBuf> {
        use std::io::BufRead;
        let file = std::fs::File::open(session_path).ok()?;
        std::io::BufReader::new(file).lines().map_while(Result::ok).filter(|line| line.contains("\"cwd\"")).find_map(|line| {
            let value: serde_json::Value = serde_json::from_str(&line).ok()?;
            value.get("cwd")?.as_str().map(PathBuf::from)
        })
    }
}
