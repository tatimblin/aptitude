use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::cell::RefCell;
use std::path::{Path, PathBuf};

use aptitude::agents::{AgentHarness, AgentOptions, AgentType, ExecutionConfig};
use aptitude::config::{Config, RunSettings};
use aptitude::discovery::discover_tests;
use aptitude::output::{OutputConfig, OutputFormatter};
use aptitude::parser::ToolCall;
use aptitude::agents::ToolNameMapping;
use aptitude::cli::{
    self, check::CheckArgs, hook::HookArgs, lint::LintArgs, model::ModelArgs, profile::ProfileArgs, prune::PruneArgs, trigger::TriggerArgs,
};
use aptitude::report::{AssertionReport, TestReport};
use aptitude::streaming::{StreamEvent, StreamHandle};

#[cfg(feature = "yaml")]
use aptitude::execute::{assertion_reports, execute_test_with_options, RunEvent, RunOptions};
#[cfg(feature = "yaml")]
use aptitude::yaml::{load_test_with_options, run_yaml_test_for_agent};

#[derive(Parser)]
#[command(name = "aptitude")]
#[command(about = "Test harness for AI agent steering guides", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

/// Agent run options for `run` (override the test file and config defaults).
#[derive(clap::Args, Debug, Default)]
struct RunFlags {
    /// Agent permission mode (e.g. acceptEdits)
    #[arg(long)]
    permission_mode: Option<String>,

    /// Tools the agent may use without prompting (comma-separated or repeatable)
    #[arg(long, value_delimiter = ',')]
    allowed_tools: Vec<String>,

    /// Tools the agent may not use (comma-separated or repeatable)
    #[arg(long, value_delimiter = ',')]
    disallowed_tools: Vec<String>,

    /// Model for the agent
    #[arg(short, long)]
    model: Option<String>,

    /// Extra raw argument for the agent CLI (repeatable; appended)
    #[arg(long = "agent-arg", allow_hyphen_values = true)]
    agent_args: Vec<String>,

    /// Fixture directory to copy into the temp workdir (overrides the test's `fixture:`)
    #[arg(long)]
    fixture: Option<PathBuf>,

    /// Remove/replace the test's `context:` paths in the workspace before running
    #[arg(long)]
    without_context: bool,

    /// Keep the temp workdir after the run
    #[arg(long)]
    keep_workdir: bool,

    /// Print the TestReport (an array for a directory) as JSON; no other stdout output
    #[arg(long)]
    json: bool,

    /// Don't run: print assertion discrimination (as-is vs --without-context pass rates)
    /// for these tests from the run ledger (.aptitude/runs.jsonl)
    #[arg(long)]
    stats: bool,
}

impl RunFlags {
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
}

#[derive(Subcommand)]
enum Commands {
    /// Run a test file (executes an agent with the prompt and asserts on results)
    Run {
        /// Path to test YAML file or directory
        path: PathBuf,

        /// Verbose output (show tool calls as they happen)
        #[arg(short, long)]
        verbose: bool,

        /// Working directory for agent execution (when the test has no fixture)
        #[arg(short, long)]
        workdir: Option<PathBuf>,

        /// Agent to use (overrides test file setting)
        #[arg(short, long)]
        agent: Option<String>,

        /// Test file pattern (overrides config)
        #[arg(short, long)]
        pattern: Option<String>,

        /// Root directory for test discovery (overrides config)
        #[arg(short, long)]
        root: Option<PathBuf>,

        /// Disable recursive directory scanning
        #[arg(long)]
        no_recursive: bool,

        /// Path to config file (default: auto-discover)
        #[arg(short, long)]
        config: Option<PathBuf>,

        /// List matched test files without running them
        #[arg(long)]
        list_tests: bool,

        #[command(flatten)]
        flags: Box<RunFlags>,
    },

    /// Analyze an existing session log file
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

    /// Execute Claude with a prompt and display tool calls (no assertions)
    Log {
        /// The prompt to send to Claude
        prompt: String,

        /// Working directory for agent execution
        #[arg(short, long)]
        workdir: Option<PathBuf>,

        /// Agent to use (default: claude)
        #[arg(short, long)]
        agent: Option<String>,

        /// Model to use (passed to Claude via --model)
        #[arg(short, long)]
        model: Option<String>,
    },

    /// Print the steering model (sources, items, load rules, costs, refs)
    Model(ModelArgs),

    /// Lint steering files with static and cost rules (no agent runs)
    Lint(LintArgs),

    /// Check whether removing a steering item changes agent behavior
    Prune(PruneArgs),

    /// Measure how reliably a skill triggers on should / shouldn't prompts
    Trigger(TriggerArgs),

    /// Profile how steering is actually used, from session logs (measurements only)
    Profile(ProfileArgs),

    /// CI / pre-push: lint, then run the tests and trigger prompts for changed steering
    Check(CheckArgs),

    /// Install or remove the PostToolUse hook that lints steering on write
    Hook(HookArgs),
}

/// Everything `run` needs to execute and render tests.
struct RunContext {
    verbose: bool,
    workdir: Option<PathBuf>,
    agent: Option<AgentType>,
    flags: Box<RunFlags>,
    config: Config,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let harness = AgentHarness::new();

    match cli.command {
        Commands::Run {
            path,
            verbose,
            workdir,
            agent,
            pattern,
            root,
            no_recursive,
            config: config_path,
            list_tests,
            flags,
        } => {
            let agent_type = parse_agent_type(agent.as_deref())?;

            if flags.stats {
                exit_with(print_stats(&path, flags.json, pattern, root, no_recursive, config_path.as_deref())?);
            } else if path.is_file() && list_tests {
                println!("{}", path.display());
            } else if path.is_file() {
                // Single file mode: discover config from the test file's directory.
                let start = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
                let (config, _) = load_or_discover_config(start, config_path.as_deref())?;
                let ctx = RunContext { verbose, workdir, agent: agent_type, flags, config };
                let passed = if ctx.flags.json {
                    let report = execute_one(&ctx, &path)?;
                    print_json(&report)?;
                    report.passed()
                } else {
                    run_single_test(&ctx, &path)?
                };
                if !passed {
                    std::process::exit(1);
                }
            } else {
                // Directory mode - use discovery
                let (config, config_dir) = load_or_discover_config(&path, config_path.as_deref())?;
                let config = config.with_overrides(pattern, root, no_recursive);
                let search_root = config.search_dir(&path, config_dir.as_deref());

                if list_tests {
                    list_discovered_tests(&search_root, &config)?;
                } else {
                    let ctx = RunContext { verbose, workdir, agent: agent_type, flags, config };
                    run_tests_in_directory(&ctx, &search_root)?;
                }
            }
        }
        Commands::Analyze { test, session, agent } => {
            let agent_type = parse_agent_type(agent.as_deref())?;
            analyze_session(&harness, &test, &session, agent_type)?;
        }
        Commands::Agents => {
            list_agents(&harness);
        }
        Commands::Log {
            prompt,
            workdir,
            agent,
            model,
        } => {
            let agent_type = parse_agent_type(agent.as_deref())?;
            log_command(&harness, &prompt, workdir.as_deref(), agent_type, model.as_deref())?;
        }
        Commands::Model(args) => exit_with(cli::model::run(&args)?),
        Commands::Lint(args) => exit_with(cli::lint::run(&args)?),
        Commands::Prune(args) => exit_with(cli::prune::run(&args)?),
        Commands::Trigger(args) => exit_with(cli::trigger::run(&args)?),
        Commands::Profile(args) => exit_with(cli::profile::run(&args)?),
        Commands::Check(args) => exit_with(cli::check::run(&args)?),
        Commands::Hook(args) => exit_with(cli::hook::run(&args)?),
    }

    Ok(())
}

/// Exit the process with `code` unless it is 0.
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

/// Load config from explicit path or discover from directory.
///
/// A config file that exists but can't be parsed is an error.
fn load_or_discover_config(
    start_dir: &Path,
    explicit_path: Option<&Path>,
) -> Result<(Config, Option<PathBuf>)> {
    match explicit_path {
        Some(path) => Config::load(path).map(|(c, d)| (c, Some(d))),
        None => Ok(Config::try_discover(start_dir)?
            .map(|(c, d)| (c, Some(d)))
            .unwrap_or_else(|| (Config::default(), None))),
    }
}

/// List discovered test files without running them.
fn list_discovered_tests(dir: &Path, config: &Config) -> Result<()> {
    let tests = discover_tests(dir, config)?;

    println!();
    println!("Discovered {} test file(s):", tests.len());
    println!();

    for path in &tests {
        println!("  {}", path.display());
    }

    println!();
    Ok(())
}

fn list_agents(harness: &AgentHarness) {
    println!();
    println!("Registered agents:");
    for name in harness.registered_agents() {
        let available = harness
            .get_agent(AgentType::from_str(name).unwrap())
            .map(|a| a.is_available())
            .unwrap_or(false);
        let status = if available { "\x1b[32mavailable\x1b[0m" } else { "\x1b[31mnot found\x1b[0m" };
        println!("  - {} ({})", name, status);
    }
    println!();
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

    let all_passed = failed == 0;
    println!();
    if all_passed {
        println!("\x1b[32mResults: {}/{} passed\x1b[0m", passed, passed + failed);
    } else {
        println!("\x1b[31mResults: {}/{} passed\x1b[0m", passed, passed + failed);
    }
    all_passed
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

fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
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
            let normalized = ToolCall {
                name: mapping.to_canonical(&tc.name),
                ..tc.clone()
            };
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
    let agent = harness.get_agent(resolved)
        .ok_or_else(|| anyhow::anyhow!("Agent not found: {:?}", resolved))?;
    Ok(agent.tool_mapping().clone())
}

/// The project root a test belongs to (where its runs are recorded).
fn project_root_of(test_path: &Path) -> PathBuf {
    let abs = test_path.canonicalize().unwrap_or_else(|_| test_path.to_path_buf());
    let dir = if abs.is_dir() { abs.as_path() } else { abs.parent().unwrap_or(Path::new(".")) };
    cli::lint::project_root(dir)
}

/// `aptitude run --stats`: discrimination for the tests at `path`, from the ledger.
fn print_stats(
    path: &Path,
    json: bool,
    pattern: Option<String>,
    root: Option<PathBuf>,
    no_recursive: bool,
    config_path: Option<&Path>,
) -> Result<i32> {
    let project = project_root_of(path);
    let tests: Vec<PathBuf> = if path.is_file() {
        vec![path.to_path_buf()]
    } else {
        let (config, config_dir) = load_or_discover_config(path, config_path)?;
        let config = config.with_overrides(pattern, root, no_recursive);
        discover_tests(&config.search_dir(path, config_dir.as_deref()), &config)?
    };
    let rel: Vec<PathBuf> = tests.iter().map(|t| aptitude::evidence::rel_to(&project, t)).collect();
    let cfg_file = config_path.map(Path::to_path_buf).or_else(|| aptitude::config::find_config_file(&project));
    let cfg = aptitude::stats::StatsConfig::load(cfg_file.as_deref())?;
    let stats = aptitude::stats::compute(&project, &aptitude::ledger::read(&project), Some(&rel), &cfg);
    if json {
        print_json(&stats)?;
    } else {
        print!("{}", aptitude::stats::render_text(&stats, &cfg));
    }
    Ok(0)
}

/// Build the library run options for one test from the CLI context.
fn run_options<'a>(ctx: &RunContext, test_path: &Path) -> RunOptions<'a> {
    RunOptions {
        agent: ctx.agent,
        workdir: ctx.workdir.clone(),
        cli: ctx.flags.settings(),
        config: ctx.config.clone(),
        fixture: ctx.flags.fixture.clone(),
        without_context: ctx.flags.without_context,
        keep_workdir: ctx.flags.keep_workdir,
        needs_snapshot: false,
        on_event: None,
        extra_transforms: Vec::new(),
        ledger: Some(aptitude::evidence::LedgerTarget { root: project_root_of(test_path), source: "run".into() }),
        ledger_test_path: None,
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
                self.formatter = OutputFormatter::new(OutputConfig::verbose())
                    .with_workdir(Some(workdir.to_path_buf()));
                println!("Agent: {}", agent);
                if *isolated {
                    println!("Workdir: {}", workdir.display());
                }
                println!();
                println!("Executing {}...", agent);
                println!();
                if *streaming {
                    println!("Tool calls (live):");
                } else {
                    println!("Tool calls:");
                }
                println!("{}", "─".repeat(40));
            }
            RunEvent::Stream(ev) => print_stream_event(ev, &self.formatter, self.verbose),
            RunEvent::Finished { session_log_path } => {
                println!("{}", "─".repeat(40));
                println!();
                println!("{} finished. Evaluating assertions...", self.agent_name);
                if let Some(log_path) = session_log_path {
                    println!(
                        "Session log: {}",
                        self.formatter.format_session_path(log_path, self.verbose)
                    );
                }
                println!();
            }
        }
    }
}

/// Run one test with the live text display. Returns true if it passed.
fn run_single_test(ctx: &RunContext, test_path: &Path) -> Result<bool> {
    let (test, test_opts) = load_test_with_options(test_path).context("Failed to load test file")?;

    println!();
    println!("Running: \"{}\"", test.name);
    println!("Prompt: \"{}\"", test.prompt);

    let display = RefCell::new(LiveDisplay {
        verbose: ctx.verbose,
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

    if let (true, Some(dir)) = (ctx.flags.keep_workdir, &report.workdir) {
        println!("Workdir kept: {}", dir.display());
    }

    // Show response if verbose or failed
    let output_config = if ctx.verbose {
        OutputConfig::verbose()
    } else {
        OutputConfig::new()
    };
    let out_formatter = OutputFormatter::new(output_config).with_workdir(report.workdir.clone());
    out_formatter.print_response(report.stdout.as_deref(), test_passed);

    Ok(test_passed)
}

/// A failing report standing in for a test that errored (for `--json`).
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

fn run_tests_in_directory(ctx: &RunContext, dir: &Path) -> Result<()> {
    let config = &ctx.config;
    let test_files = discover_tests(dir, config)?;

    if ctx.flags.json {
        let reports: Vec<TestReport> = test_files
            .iter()
            .map(|path| execute_one(ctx, path).unwrap_or_else(|e| error_report(path, &e)))
            .collect();
        print_json(&reports)?;
        if reports.iter().any(|r| !r.passed()) {
            std::process::exit(1);
        }
        return Ok(());
    }

    if test_files.is_empty() {
        println!();
        println!(
            "No test files found matching pattern '{}' in {:?}",
            config.test_pattern, dir
        );
        return Ok(());
    }

    println!();
    println!(
        "Found {} test file(s) matching '{}'",
        test_files.len(),
        config.test_pattern
    );

    let mut total_passed = 0;
    let mut total_failed = 0;

    for path in test_files {
        match run_single_test(ctx, &path) {
            Ok(passed) => {
                if passed {
                    total_passed += 1;
                } else {
                    total_failed += 1;
                }
            }
            Err(e) => {
                println!("\x1b[31mError running {:?}: {:#}\x1b[0m", path, e);
                total_failed += 1;
            }
        }
        println!();
        println!("{}", "─".repeat(60));
    }

    println!();
    println!("Total: {} passed, {} failed", total_passed, total_failed);

    if total_failed > 0 {
        std::process::exit(1);
    }

    Ok(())
}

fn analyze_session(
    harness: &AgentHarness,
    test_path: &Path,
    session_path: &Path,
    cli_agent: Option<AgentType>,
) -> Result<()> {
    let (test, test_opts) = load_test_with_options(test_path).context("Failed to load test file")?;

    // Determine agent for tool name normalization
    let agent_type = cli_agent
        .or_else(|| test.agent.as_ref().and_then(|s| AgentType::from_str(s)))
        .unwrap_or(AgentType::Claude);

    let formatter = OutputFormatter::with_defaults();
    println!();
    println!("Analyzing: \"{}\"", test.name);
    println!("Session: {}", formatter.format_session_path(session_path, false));
    println!("Agent: {}", agent_type.as_str());
    println!();

    // Parse the session log (outcomes + subagent transcripts), normalized
    let tool_calls = harness.parse_session_file(Some(agent_type), session_path)?;

    println!("Found {} tool calls", tool_calls.len());
    println!();

    for call in &tool_calls {
        let params_preview = call
            .params
            .get("file_path")
            .or_else(|| call.params.get("command"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let time = call.timestamp.get(11..19).unwrap_or("??:??:??");
        println!(
            "[{}] {}: {}",
            time,
            call.name,
            params_preview
        );
    }

    println!();
    println!("Evaluating assertions...");
    println!();

    // Evaluate assertions (stdout and the change set are not available in
    // analyze mode; the workdir comes from the session's `cwd`).
    let workdir = session_cwd(session_path);
    let grading_agent = harness.get_agent(agent_type);
    // Outcome filters fail for a resolved agent that reports no outcomes.
    let results = run_yaml_test_for_agent(
        &test,
        &tool_calls,
        &None,
        grading_agent,
        workdir.as_deref(),
        None,
        grading_agent.map(|a| a.as_ref()),
    );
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
    let all_passed = print_results(&reports);

    if !all_passed {
        std::process::exit(1);
    }

    Ok(())
}

/// The `cwd` of the first JSONL line in a session log that has one.
fn session_cwd(session_path: &Path) -> Option<PathBuf> {
    use std::io::BufRead;
    let file = std::fs::File::open(session_path).ok()?;
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|line| line.contains("\"cwd\""))
        .find_map(|line| {
            let value: serde_json::Value = serde_json::from_str(&line).ok()?;
            value.get("cwd")?.as_str().map(PathBuf::from)
        })
}

fn log_command(
    harness: &AgentHarness,
    prompt: &str,
    workdir: Option<&Path>,
    cli_agent: Option<AgentType>,
    model: Option<&str>,
) -> Result<()> {
    let agent_name = cli_agent
        .map(|a| a.as_str())
        .unwrap_or("claude");

    println!();
    println!("Executing Claude with prompt: \"{}\"", prompt);
    println!("Agent: {}", agent_name);
    println!();

    // Build execution config
    let mut config = ExecutionConfig::new().with_options(AgentOptions {
        model: model.map(str::to_string),
        ..Default::default()
    });
    if let Some(dir) = workdir {
        config = config.with_working_dir(dir.to_path_buf());
    }

    let mapping = get_mapping(harness, cli_agent)?;
    let canonical_workdir = workdir.and_then(|d| d.canonicalize().ok());
    let formatter = OutputFormatter::new(OutputConfig::verbose())
        .with_workdir(canonical_workdir);

    // Dispatch based on agent capability
    let resolved_type = cli_agent.unwrap_or(AgentType::Claude);
    let agent = harness.get_agent(resolved_type)
        .ok_or_else(|| anyhow::anyhow!("Agent not found: {:?}", resolved_type))?;

    let (tool_calls, stdout, session_log_path) = if agent.supports_streaming() {
        println!("Tool calls (live):");
        println!("{}", "─".repeat(60));

        let handle = harness.execute_streaming(cli_agent, prompt, config)?;
        let tool_calls = drain_stream_events(&handle, &mapping, &formatter, false);

        println!("{}", "─".repeat(60));

        let raw_result = handle.wait()?;
        // Live tail is display-only; report the authoritative re-parse.
        let tool_calls = harness
            .collect_tool_calls(cli_agent, &raw_result)
            .unwrap_or(tool_calls);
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
