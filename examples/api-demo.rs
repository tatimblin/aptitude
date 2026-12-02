//! Demo of the tiered fluent API for LLM-graded stdout assertions.

use aptitude::{AgentHarness, AgentType, fluent::StdoutAssertion};

fn main() -> anyhow::Result<()> {
    let harness = AgentHarness::new();
    let agent = harness.get_agent(AgentType::Claude).unwrap().clone();

    // Example 1: Simple API for 90% of use cases
    println!("=== Simple API Example ===");
    let simple_assertion = StdoutAssertion::with_review(
        Some("Task completed successfully".to_string()),
        "should confirm task completion"
    ).with_grader(agent.clone());

    let result = simple_assertion.evaluate();
    println!("Simple assertion result: {}", if result.passed { "PASS" } else { "FAIL" });

    // Example 2: Advanced builder for complex configurations
    println!("\n=== Advanced Builder Example ===");
    let advanced_assertion = StdoutAssertion::builder()
        .stdout(Some("The file has been created successfully with 142 bytes".to_string()))
        .review("should confirm file creation and mention the file size")
        .with_threshold(8)  // Higher threshold
        .with_model("claude-sonnet-4-20250514")  // Specific model
        .with_grader(agent.clone())
        .build();

    let result = advanced_assertion.evaluate();
    println!("Advanced assertion result: {}", if result.passed { "PASS" } else { "FAIL" });

    Ok(())
}