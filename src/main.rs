use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

use aptitude::agents::ToolNameMapping;
use aptitude::agents::{parse_agent_type, AgentHarness, AgentOptions, AgentType, ExecutionConfig};
use aptitude::output::{paint, print_stream_event, OutputConfig, OutputFormatter};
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
    Run(Box<cli::run::RunArgs>),

    /// What does my steering cost, and what does the agent use? (session logs)
    #[cfg(feature = "yaml")]
    Profile(Box<ProfileArgs>),

    /// Draw a pprof profile (`profile --pprof`), or the diff of two, as an SVG flame graph
    #[cfg(feature = "yaml")]
    Flamegraph(cli::flamegraph::FlamegraphArgs),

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
        Commands::Run(args) => exit_with(cli::run::run(&args)?),
        #[cfg(feature = "yaml")]
        Commands::Profile(args) => exit_with(cli::profile::run(&args)?),
        #[cfg(feature = "yaml")]
        Commands::Flamegraph(args) => exit_with(cli::flamegraph::run(&args)?),
        #[cfg(feature = "yaml")]
        Commands::Analyze { test, session, agent } => {
            let agent_type = parse_agent_type(agent.as_deref())?;
            exit_with(cli::run::analyze_session(&harness, &test, &session, agent_type)?);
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
