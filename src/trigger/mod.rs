//! Skill trigger rates: how often a skill is invoked for prompts that should and shouldn't
//! trigger it. `aptitude run` discovers the prompts files (`tests/<skill>/triggers.yaml` by
//! default) as a test kind; see [`crate::run::triggers`].
//!
//! - [`skills`]: find skills and read their `SKILL.md` frontmatter.
//! - [`prompts`]: the prompts file.
//! - [`detect`]: per-run evidence from the session log (Skill calls, listing, tokens).
//! - [`run`]: plan, budget and parallel execution in fresh workspaces.
//! - [`report`]: rates, threshold breaches and text rendering.

pub mod detect;
pub mod prompts;
pub mod report;
pub mod run;
pub mod skills;

pub use detect::{analyze, session_tokens, skill_matches, RunEvidence, BUILTIN_SKILLS};
pub use prompts::{load_file, load_prompts, parse_prompts, PromptsLocation, TriggerPrompts};
pub use report::{render_text, PromptKind, PromptReport, Rate, SkillReport, Thresholds, TriggerReport};
pub use run::{execute, TriggerPlan, TriggerRunOptions};
pub use skills::{find_skills, load_skill, TriggerSkill};

/// `~/.claude/projects`, where Claude Code keeps session logs.
pub fn default_projects_dir() -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;
    let home = dirs::home_dir().context("could not determine the home directory")?;
    Ok(home.join(".claude").join("projects"))
}
