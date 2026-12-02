use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

use aptitude::agents::ToolNameMapping;
use aptitude::agents::{AgentHarness, AgentOptions, AgentType, ExecutionConfig};
use aptitude::output::{paint, paint_err, OutputConfig, OutputFormatter};
use aptitude::parser::ToolCall;
use aptitude::streaming::{StreamEvent, StreamHandle};

#[cfg(feature = "yaml")]
use aptitude::cli::{self, lint::LintArgs, profile::ProfileArgs};

#[derive(Parser)]
#[command(name = "aptitude", version)]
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

        /// Session JSONL file, or a session id (looked up under ~/.claude/projects)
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
        let status = if available { paint("32", "available") } else { paint("31", "not found") };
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
            println!("  {}", paint("2", &format!("[session: {formatted}]")));
        }
        StreamEvent::Error(msg) => {
            eprintln!("  {}", paint_err("33", &format!("[stream error: {msg}]")));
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
    use aptitude::ledger::LedgerTarget;
    use aptitude::execute::{assertion_reports, execute_test_with_options, RunEvent, RunOptions};
    use aptitude::output::{paint, OutputConfig, OutputFormatter};
    use aptitude::report::{AssertionReport, TestReport};
    use aptitude::run::triggers::{self, LiveTriggerRunner, TriggerContext, TriggerFile, TriggerOutcome, TriggerSettings};
    use aptitude::run::plan::{self, Limits, PlanRow, RunPlan};
    use aptitude::run::{changed, variant};
    use aptitude::yaml::{load_test_with_options, run_yaml_test_for_agent};

    /// Arguments of `aptitude run`.
    #[derive(clap::Args, Debug, Default)]
    pub struct RunArgs {
        /// Test files, trigger files or directories (default: the current directory)
        pub path: Vec<PathBuf>,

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

        /// Print the plan (runs, reused runs, estimated tokens and their basis) and stop
        #[arg(long, help_heading = "Test selection")]
        pub list_tests: bool,

        /// Most new agent runs this invocation may start (default: `run.max_runs`, 60). Over
        /// it, print the plan, run nothing and exit 2
        #[arg(long, value_name = "N", help_heading = "Test selection")]
        pub max_runs: Option<u32>,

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

        /// Print the as-is runs per steering version (pass, calls, denials, API calls, tokens;
        /// current assertions evaluated on stored logs) and assertion discrimination (as-is
        /// vs --without-context) from the run ledger; run nothing
        #[arg(long, help_heading = "Steering variants")]
        pub stats: bool,

        /// With --stats: one table per test (default), or per group of tests sharing a
        /// context hash, their runs pooled
        #[arg(long, value_enum, value_name = "test|context", requires = "stats", help_heading = "Steering variants")]
        pub by: Option<aptitude::stats::By>,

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

        /// The PATH arguments, deduplicated (default: the current directory).
        fn paths(&self) -> Vec<PathBuf> {
            let mut out: Vec<PathBuf> = Vec::new();
            let mut seen = Vec::new();
            for p in &self.path {
                let key = p.canonicalize().unwrap_or_else(|_| p.clone());
                if !seen.contains(&key) {
                    seen.push(key);
                    out.push(p.clone());
                }
            }
            if out.is_empty() {
                out.push(PathBuf::from("."));
            }
            out
        }

        /// The one PATH of a mode that takes at most one (`--stats`, `--without`,
        /// `--changed`).
        fn single_path(&self, flag: &str) -> Result<PathBuf> {
            let mut paths = self.paths();
            if paths.len() > 1 {
                anyhow::bail!("{flag} takes at most one PATH (got {}); run it once per path", paths.len());
            }
            Ok(paths.remove(0))
        }
    }

    /// Everything a plain run needs to execute and render tests.
    struct RunContext<'a> {
        args: &'a RunArgs,
        agent: Option<AgentType>,
        config: Config,
    }

    /// The trigger files of one project.
    struct TriggerGroup {
        ctx: TriggerContext,
        files: Vec<TriggerFile>,
        config: Config,
    }

    /// What one `run` runs: test files (absolute, each with the config that applies to it)
    /// and trigger files grouped by project.
    #[derive(Default)]
    struct Selected {
        tests: Vec<(PathBuf, Config)>,
        triggers: Vec<TriggerGroup>,
        /// `Some(false)`: one test file was named; `Some(true)`: one trigger file; `None`:
        /// anything else (keeps the single-file output and JSON shapes).
        single: Option<bool>,
        /// Where tests were looked for, for the "no test files" message.
        searched: Vec<(String, PathBuf)>,
    }

    impl Selected {
        fn add_test(&mut self, path: PathBuf, config: &Config) {
            let key = path.canonicalize().unwrap_or(path);
            if !self.tests.iter().any(|(p, _)| *p == key) {
                self.tests.push((key, config.clone()));
            }
        }

        /// The group of project `root`, loading its trigger context on first use.
        fn group(&mut self, root: &Path, config: &Config) -> Option<&mut TriggerGroup> {
            let i = match self.triggers.iter().position(|g| g.ctx.root == root) {
                Some(i) => i,
                None => {
                    let ctx = trigger_context(root)?;
                    self.triggers.push(TriggerGroup { ctx, files: Vec::new(), config: config.clone() });
                    self.triggers.len() - 1
                }
            };
            self.triggers.get_mut(i)
        }

        /// Add the trigger files `files` picks from the context of `root`.
        fn add_triggers(&mut self, root: &Path, config: &Config, files: impl FnOnce(&TriggerContext) -> Vec<TriggerFile>) {
            if let Some(g) = self.group(root, config) {
                for f in files(&g.ctx) {
                    if !g.files.iter().any(|h| h.path == f.path) {
                        g.files.push(f);
                    }
                }
            }
        }

        /// Drop the projects that ended up with no trigger files.
        fn prune(&mut self) {
            self.triggers.retain(|g| !g.files.is_empty());
        }

        fn is_empty(&self) -> bool {
            self.tests.is_empty() && self.triggers.is_empty()
        }
    }

    /// Run `aptitude run`; returns the exit code.
    pub fn run(args: &RunArgs) -> Result<i32> {
        let agent = parse_agent_type(args.agent.as_deref())?;
        if args.runs == Some(0) {
            anyhow::bail!("--runs must be at least 1");
        }
        if args.stats {
            return print_stats(args, &args.single_path("--stats")?);
        }
        if let Some(target) = &args.without {
            args.single_path("--without")?;
            return run_without(args, target);
        }
        if let Some(base) = &args.changed {
            let path = args.single_path("--changed")?;
            return run_changed(args, &path, base, agent);
        }
        let paths = args.paths();
        let mut sel = Selected::default();
        for path in &paths {
            select_path(args, path, &mut sel)?;
        }
        sel.prune();
        if paths.len() == 1 && paths[0].is_file() {
            sel.single = Some(!sel.triggers.is_empty());
        }
        if sel.is_empty() && !args.list_tests {
            println!();
            for (pattern, dir) in &sel.searched {
                println!("No test files found matching pattern '{}' in {:?}", pattern, dir);
            }
            return Ok(0);
        }
        let first = sel.tests.first().map(|(_, c)| c.clone()).or_else(|| sel.triggers.first().map(|g| g.config.clone()));
        let config = match first {
            Some(c) => c,
            None => load_or_discover_config(&paths[0], args.config.as_deref())?.0,
        };
        let ctx = RunContext { args, agent, config };
        execute_selection(&ctx, sel, None)
    }

    /// Add what `path` selects: a test file, a trigger file, or the tests and trigger files
    /// under a directory.
    fn select_path(args: &RunArgs, path: &Path, sel: &mut Selected) -> Result<()> {
        if path.is_file() {
            let start = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let (config, _) = load_or_discover_config(start, args.config.as_deref())?;
            let root = project_root_of(path);
            let is_trigger = sel.group(&root, &config).and_then(|g| g.ctx.file_at(path)).is_some();
            if is_trigger {
                sel.add_triggers(&root, &config, |c| c.file_at(path).into_iter().collect());
            } else {
                sel.add_test(path.to_path_buf(), &config);
            }
            return Ok(());
        }
        if !path.exists() {
            anyhow::bail!("{}: no such file or directory", path.display());
        }
        let (config, config_dir) = load_or_discover_config(path, args.config.as_deref())?;
        let config = config.with_overrides(args.pattern.clone(), args.root.clone(), args.no_recursive);
        let search_root = config.search_dir(path, config_dir.as_deref());
        for t in discover_tests(&search_root, &config)? {
            sel.add_test(t, &config);
        }
        sel.searched.push((config.test_pattern.clone(), search_root.clone()));
        if args.pattern.is_none() {
            sel.add_triggers(&project_root_of(&search_root), &config, |c| c.files_under(&search_root));
        }
        Ok(())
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

    /// The trigger settings of the CLI and `config`.
    fn trigger_settings(args: &RunArgs, config: &Config, root: &Path) -> TriggerSettings {
        TriggerSettings {
            runs: args.runs,
            model: args.model.clone(),
            allow_mcp: config.defaults.mcp == Some(McpMode::Allow),
            ledger: config.ledger.then(|| LedgerTarget { root: root.to_path_buf(), source: "run".into() }),
        }
    }

    /// The plan of `sel`: one row per test and trigger file, held to the caps of the run's
    /// config (or `--max-runs`).
    fn build_plan(ctx: &RunContext, sel: &Selected) -> Result<RunPlan> {
        let args = ctx.args;
        let mut ledgers: std::collections::HashMap<PathBuf, Vec<aptitude::ledger::RunRecord>> = Default::default();
        let mut rows: Vec<PlanRow> = Vec::new();
        let runs = args.runs.unwrap_or(1);
        for (test, config) in &sel.tests {
            let root = project_root_of(test);
            let records = ledgers.entry(root.clone()).or_insert_with(|| aptitude::ledger::read(&root));
            rows.push(plan::test_row(&root, records, config, &args.settings(), test, runs, args.without_context));
        }
        for g in &sel.triggers {
            let root = &g.ctx.root;
            let records = ledgers.entry(root.clone()).or_insert_with(|| aptitude::ledger::read(root));
            let settings = trigger_settings(args, &g.config, root);
            let tplan = triggers::plan(&g.ctx, &g.files, &settings)?;
            let reuse = aptitude::trigger::run::Reuse::find(&tplan, &triggers::run_options(&g.ctx, &settings)?);
            for (i, (f, (skill, prompts))) in g.files.iter().zip(&tplan.skills).enumerate() {
                let reused: u64 = reuse
                    .by_prompt
                    .iter()
                    .filter(|((si, _, _), _)| *si == i)
                    .map(|(_, v)| v.len().min(tplan.runs as usize) as u64)
                    .sum();
                let mut row = plan::trigger_row(
                    root,
                    records,
                    &g.config,
                    &f.path,
                    &skill.name,
                    prompts.len(),
                    tplan.runs,
                    g.ctx.cfg.confirm_runs,
                    args.model.as_deref(),
                );
                row.reused = reused;
                row.runs = row.runs.saturating_sub(reused);
                row.est_tokens = row.runs * row.tokens_per_run;
                rows.push(row);
            }
        }
        // Show paths as the user would type them: relative to the current directory.
        let cwd = std::env::current_dir().and_then(|c| c.canonicalize()).unwrap_or_default();
        let shown = |abs: &Path| abs.strip_prefix(&cwd).map(Path::to_path_buf).unwrap_or_else(|_| abs.to_path_buf());
        let abs: Vec<PathBuf> = sel
            .tests
            .iter()
            .map(|(t, _)| t.clone())
            .chain(sel.triggers.iter().flat_map(|g| g.files.iter().map(|f| f.path.clone())))
            .collect();
        for (row, abs) in rows.iter_mut().zip(&abs) {
            row.path = shown(abs);
        }
        let mut plan = RunPlan::new(rows, Limits::new(&ctx.config, args.max_runs));
        plan.test_pattern = Some(args.pattern.clone().unwrap_or_else(|| ctx.config.test_pattern.clone()));
        Ok(plan)
    }

    /// Plan, then (unless `--list-tests`, or the plan is over a cap) run the selection and
    /// report. `header` goes above the plan (the `--changed` selection).
    fn execute_selection(ctx: &RunContext, mut sel: Selected, header: Option<String>) -> Result<i32> {
        let args = ctx.args;
        let plan = build_plan(ctx, &sel)?;
        let text = format!("{}{}", header.unwrap_or_default(), plan.render_text());
        if args.list_tests {
            if args.json {
                print_json(&serde_json::json!({ "plan": plan }))?;
            } else {
                print!("{text}");
            }
            return Ok(0);
        }
        eprint!("{text}");
        if plan.over() {
            if args.json {
                print_json(&serde_json::json!({ "plan": plan }))?;
            }
            return Ok(2);
        }
        let tests = std::mem::take(&mut sel.tests);
        let mut reports = Vec::new();
        for (path, config) in &tests {
            let tctx = RunContext { args, agent: ctx.agent, config: config.clone() };
            reports.extend(run_tests(&tctx, std::slice::from_ref(path), tests.len() > 1)?);
        }
        // Trigger confirmation reruns may use what the plan leaves under the cap.
        let left = plan.runs_left();
        let mut outcome: Option<TriggerOutcome> = None;
        for g in &mut sel.triggers {
            let first: u64 = plan
                .rows
                .iter()
                .filter(|r| r.kind == plan::RowKind::Trigger)
                .filter(|r| g.files.iter().any(|f| f.skill.name == r.name))
                .map(|r| r.runs)
                .sum();
            g.ctx.cfg.max_runs = u32::try_from(first + left).unwrap_or(u32::MAX);
            let settings = trigger_settings(args, &g.config, &g.ctx.root);
            let o = triggers::run(&g.ctx, &g.files, &settings, &LiveTriggerRunner)?;
            outcome = Some(match outcome {
                None => o,
                Some(mut acc) => {
                    acc.report.skills.extend(o.report.skills);
                    acc.report.tokens += o.report.tokens;
                    acc.report.usage.add(&o.report.usage);
                    acc.report.model_id = acc.report.model_id.or(o.report.model_id);
                    acc.report.confirm_skipped += o.report.confirm_skipped;
                    acc.report.reused += o.report.reused;
                    acc.passed &= o.passed;
                    acc
                }
            });
        }
        finish(ctx, reports, outcome, sel.single, &plan)
    }

    /// Print the summary (or JSON, with the plan) and return the exit code. `single`:
    /// `Some(false)` for one test file, `Some(true)` for one trigger file, `None` otherwise.
    fn finish(
        ctx: &RunContext,
        reports: Vec<TestReport>,
        triggers: Option<TriggerOutcome>,
        single: Option<bool>,
        plan: &RunPlan,
    ) -> Result<i32> {
        let tests_ok = reports.iter().all(TestReport::passed);
        let triggers_ok = triggers.as_ref().is_none_or(|t| t.passed);
        if ctx.args.json {
            let with_plan = |v: serde_json::Value| match v {
                serde_json::Value::Object(mut m) => {
                    m.insert("plan".into(), serde_json::to_value(plan).unwrap_or_default());
                    serde_json::Value::Object(m)
                }
                other => other,
            };
            let value = match (single, &triggers) {
                (Some(false), _) if reports.len() == 1 => with_plan(serde_json::to_value(&reports[0])?),
                (Some(true), Some(t)) => with_plan(serde_json::to_value(t)?),
                (_, Some(t)) => serde_json::json!({ "plan": plan, "tests": reports, "triggers": t }),
                (_, None) => serde_json::json!({ "plan": plan, "tests": reports }),
            };
            print_json(&value)?;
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
    /// errors becomes a failing report. `rule`: print a separator after each test.
    fn run_tests(ctx: &RunContext, tests: &[PathBuf], rule: bool) -> Result<Vec<TestReport>> {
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
                            println!("{}", paint("31", &format!("Error running {:?}: {:#}", path, e)));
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
            if rule && !ctx.args.json {
                println!();
                println!("{}", "─".repeat(60));
            }
        }
        Ok(out)
    }

    /// `--changed[=<ref>]`: the covering tests and trigger files of changed steering.
    fn run_changed(args: &RunArgs, path: &Path, base: &str, agent: Option<AgentType>) -> Result<i32> {
        let root = project_root_of(path);
        let cplan = changed::plan(&root, Some(base).filter(|b| !b.is_empty()))?;
        let (config, _) = load_or_discover_config(&root, args.config.as_deref())?;
        let mut sel = Selected::default();
        for t in &cplan.selection.tests {
            sel.add_test(root.join(&t.test), &config);
        }
        let names: Vec<&str> = cplan.selection.skills.iter().map(|c| c.skill.name.as_str()).collect();
        if !names.is_empty() {
            sel.add_triggers(&root, &config, |c| c.files_of(&names));
        }
        sel.prune();
        let ctx = RunContext { args, agent, config };
        execute_selection(&ctx, sel, Some(changed::render(&cplan)))
    }

    /// `--without <item>`: the three-arm comparison (or its plan with `--list-tests`).
    fn run_without(args: &RunArgs, target: &str) -> Result<i32> {
        let cwd = std::env::current_dir()?;
        let start = args.path.first().map(|p| cwd.join(p)).unwrap_or_else(|| cwd.clone());
        let root = project_root_of(&start);
        let (lint_cfg, cfg_path) = aptitude::lint::LintConfig::discover(&root)?;
        let (config, _) = load_or_discover_config(&root, args.config.as_deref())?;
        let model = aptitude::steering::build(&root, &aptitude::cli::steering_config(&root, &lint_cfg.steering))?;
        let item = variant::resolve_target(&model, &root, &cwd, target)?;
        let selection = match args.path.first() {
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
        // The plan, with the run totals and caps of every selection kind.
        let vplan = variant::plan(&model, &root, &item.id, &opts)?;
        let totals = RunPlan::new(plan::without_rows(&aptitude::ledger::read(&root), &config, &vplan), Limits::new(&config, args.max_runs));
        let text = format!("{}{}", variant::render_plan_text(&vplan), totals.render_totals());
        let plan_json = || -> Result<serde_json::Value> {
            let mut v = serde_json::to_value(&vplan)?;
            if let serde_json::Value::Object(m) = &mut v {
                m.insert("run_plan".into(), serde_json::to_value(&totals)?);
            }
            Ok(v)
        };
        if args.list_tests {
            if args.json {
                print_json(&plan_json()?)?;
            } else {
                print!("{text}");
            }
            return Ok(0);
        }
        eprint!("{text}");
        if totals.over() {
            if args.json {
                print_json(&plan_json()?)?;
            }
            return Ok(2);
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

    /// `aptitude run --stats`: versions and discrimination for the tests at `path`, from the
    /// ledger.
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
        let by = args.by.unwrap_or_default();
        let stats = aptitude::stats::report(&project, &aptitude::ledger::read(&project), Some(&rel), &cfg, by);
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
                println!("  {} {}", paint("32", "✓"), r.description);
                passed += 1;
            } else {
                println!("  {} {}", paint("31", "✗"), r.description);
                println!("    └─ {}", r.message.as_deref().unwrap_or("unknown error"));
                failed += 1;
            }
        }
        let color = if failed == 0 { "32" } else { "31" };
        println!();
        println!("{}", paint(color, &format!("Results: {}/{} passed", passed, passed + failed)));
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
            println!("  {} {}", paint("33", "•"), n);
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
            println!("{}", paint("33", &format!("Warning: {}", warning)));
        }
        if !report.warnings.is_empty() {
            println!();
        }
        if let Some(ev) = &report.evidence {
            print_evidence(ev, report.passed());
        }
        if let Some(u) = &report.usage {
            println!("tokens: {}", u.describe(report.model_id.as_deref()));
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

    /// A session log path as given, or for a bare session id (no `/`, no `.jsonl`) the
    /// `<id>.jsonl` under `~/.claude/projects/*/`.
    fn resolve_session(arg: &Path) -> Result<PathBuf> {
        let s = arg.to_string_lossy();
        if arg.exists() || s.contains('/') || s.ends_with(".jsonl") {
            return Ok(arg.to_path_buf());
        }
        let projects = aptitude::profile::session::default_projects_dir()?;
        let name = format!("{s}.jsonl");
        let found: Vec<PathBuf> = std::fs::read_dir(&projects)
            .with_context(|| format!("reading {}", projects.display()))?
            .flatten()
            .map(|e| e.path().join(&name))
            .filter(|p| p.is_file())
            .collect();
        match found.as_slice() {
            [one] => Ok(one.clone()),
            [] => anyhow::bail!("no session log {name} under {}", projects.display()),
            many => anyhow::bail!("session id {s} is in {} projects; pass the path", many.len()),
        }
    }

    /// `aptitude analyze`: evaluate a test against an existing session log.
    pub fn analyze_session(
        harness: &AgentHarness,
        test_path: &Path,
        session_path: &Path,
        cli_agent: Option<AgentType>,
    ) -> Result<i32> {
        let resolved = resolve_session(session_path)?;
        let session_path = resolved.as_path();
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
            let params_preview = call.target();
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
