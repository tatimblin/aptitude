//! Print the parsed tool calls of a Claude session log, with outcomes and
//! subagent attribution.
//!
//! ```bash
//! cargo run --example session-summary -- ~/.claude/projects/<project>/<session>.jsonl
//! ```

use aptitude::{AgentHarness, AgentType};
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let path: PathBuf = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: session-summary <session.jsonl>"))?
        .into();

    let calls = AgentHarness::new().parse_session_file(Some(AgentType::Claude), &path)?;
    for call in &calls {
        let agent = match &call.agent {
            Some(a) => format!("{}#{}@{}", a.agent_type, &a.id[..a.id.len().min(8)], a.depth),
            None => "main".to_string(),
        };
        let outcome = call
            .outcome
            .map(|o| format!("{:?}", o))
            .unwrap_or_else(|| "-".to_string());
        println!("{:<24} {:<28} {:<8} {}", call.timestamp, agent, outcome, call.name);
    }
    println!("{} call(s)", calls.len());
    Ok(())
}
