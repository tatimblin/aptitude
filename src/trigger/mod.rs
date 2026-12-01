//! `aptitude trigger`: measure how often a skill is invoked for prompts that should and
//! shouldn't trigger it.
//!
//! - [`skills`]: find skills and read their `SKILL.md` frontmatter.
//! - [`prompts`]: the `aptitude.triggers.yaml` prompts file and `--generate`.
//! - [`mine`]: `--from-logs`, prompts mined from local Claude Code session logs.
//! - [`detect`]: per-run evidence from the session log (Skill calls, listing, tokens).
//! - [`run`]: plan, budget and parallel execution in fresh workspaces.
//! - [`report`]: rates, text rendering and `skill-trigger` lint diagnostics.

pub mod detect;
pub mod mine;
pub mod prompts;
pub mod report;
pub mod run;
pub mod skills;

pub use detect::{analyze, session_tokens, skill_matches, RunEvidence, BUILTIN_SKILLS};
pub use prompts::{
    drop_description_echoes, Generated,
    generate, load_prompts, parse_generated, parse_prompts, prompts_path, TriggerPrompts,
    PROMPTS_FILE,
};
pub use report::{
    render_text, to_diagnostics, PromptKind, PromptReport, Rate, SkillReport, TriggerReport,
};
pub use run::{execute, TriggerPlan, TriggerRunOptions};
pub use skills::{find_skills, load_skill, TriggerSkill};
