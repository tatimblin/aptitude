//! # aptitude
//!
//! A fluent assertion library for testing AI agent tool calls.
//!
//! This library provides a Jest-like API for asserting on tool calls made by AI coding agents.
//! It can be used with Rust's native `#[test]` framework.
//!
//! ## Quick Start
//!
//! ```rust,ignore
//! use aptitude::{prompt, expect, Tool};
//!
//! #[test]
//! fn test_agent_behavior() {
//!     let tool_calls = prompt("Read the config file").run().unwrap();
//!
//!     expect(&tool_calls)
//!         .tool(Tool::Read)
//!         .to_be_called();
//!
//!     expect(&tool_calls)
//!         .tool(Tool::Bash)
//!         .not_to_be_called();
//! }
//! ```
//!
//! ## With Working Directory
//!
//! ```rust,ignore
//! use aptitude::{prompt, expect, Tool};
//!
//! #[test]
//! fn test_in_project_dir() {
//!     let tool_calls = prompt("List files here")
//!         .in_dir("/path/to/project")
//!         .run()
//!         .unwrap();
//!
//!     expect(&tool_calls)
//!         .tool(Tool::Bash)
//!         .to_be_called();
//! }
//! ```
//!
//! ## Analyzing Existing Sessions
//!
//! ```rust,ignore
//! use aptitude::{parse_session, expect, Tool};
//!
//! #[test]
//! fn test_existing_session() {
//!     let tool_calls = parse_session("session.jsonl").unwrap();
//!
//!     expect(&tool_calls)
//!         .tool(Tool::Write)
//!         .after(Tool::Read);
//! }
//! ```

pub mod agents;
#[cfg(feature = "yaml")]
pub mod attribute;
#[cfg(feature = "yaml")]
pub mod cli;
pub mod command;
pub mod config;
pub mod discovery;
#[cfg(feature = "yaml")]
pub mod evidence;
#[cfg(feature = "yaml")]
pub mod execute;
#[cfg(feature = "yaml")]
pub mod experiment;
pub mod fluent;
pub mod fmt;
pub mod ledger;
#[cfg(feature = "yaml")]
pub mod lint;
pub mod output;
pub mod parser;
pub mod paths;
#[cfg(feature = "yaml")]
pub mod profile;
pub mod prompt;
pub mod reasons;
pub mod report;
pub mod review;
#[cfg(feature = "yaml")]
pub mod run;
#[cfg(feature = "yaml")]
pub mod stats;
#[cfg(feature = "yaml")]
pub mod steering;
pub mod streaming;
pub mod template;
pub mod trace;
#[cfg(feature = "yaml")]
pub mod trigger;
pub mod workspace;

#[cfg(feature = "yaml")]
pub mod yaml;

// Core types
pub use fluent::{
    expect, expect_tools, params_match, params_match_in, AgentScope, ExecutionExpectation,
    FileAssertion, FileCheck, OrderRef, OutcomeFilter, Ref, StdoutAssertion, ToolAssertion,
};
pub use parser::{parse_jsonl_file as parse_session, AgentRef, ToolCall, ToolOutcome};

// Tool enum
pub use fluent::{Tool, ToolSel};

// Agent execution
pub use agents::{
    AgentHarness, AgentOptions, AgentType, ExecutionConfig, ExecutionOutput, NormalizedResult,
};

// Test reports
pub use report::{AssertionReport, ChangeSet, TestReport};

// Prompt builder
pub use prompt::{prompt, PromptBuilder};

// Output formatting
pub use output::{OutputConfig, OutputFormatter, OutputMode};

// Review/grading
pub use review::{grade_stdout, ReviewConfig, ReviewResult};

// Streaming
pub use streaming::{StreamEvent, StreamHandle};

// YAML (feature-gated)
#[cfg(feature = "yaml")]
pub use yaml::{
    load_test, load_test_with_options, run_yaml_test, Assertion, ContextEntry, GitMode,
    Test as YamlTest, TestOptions,
};

// Test execution (feature-gated)
#[cfg(feature = "yaml")]
pub use execute::{execute_test, execute_test_with_options, RunEvent, RunOptions};

// Run configuration and workspaces
pub use config::{Config, RunDefaults, RunSettings};
pub use workspace::{PrepareOptions, Snapshot, Transform, Workspace};
