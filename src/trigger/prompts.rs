//! The prompts file (`<skill dir>/aptitude.triggers.yaml`) and `--generate`.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use super::skills::TriggerSkill;
use crate::agents::{AgentHarness, AgentType};

/// File name of the prompts file inside a skill directory.
pub const PROMPTS_FILE: &str = "aptitude.triggers.yaml";

/// Header written at the top of a generated prompts file.
pub const GENERATED_HEADER: &str =
    "# Drafted by aptitude trigger --generate; edit freely — you own these prompts.\n";

/// Body lines of SKILL.md included in the generation prompt.
const GENERATE_BODY_LINES: usize = 60;

/// Prompts that should and should not trigger a skill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerPrompts {
    /// Requests that should use the skill.
    #[serde(default)]
    pub should: Vec<String>,
    /// Near-miss requests that should not use it.
    #[serde(default)]
    pub should_not: Vec<String>,
}

impl TriggerPrompts {
    /// Total number of prompts.
    pub fn len(&self) -> usize {
        self.should.len() + self.should_not.len()
    }

    /// Whether there are no prompts at all.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Path of the prompts file for a skill directory.
pub fn prompts_path(skill_dir: &Path) -> PathBuf {
    skill_dir.join(PROMPTS_FILE)
}

/// Load a skill's prompts file. A missing file is an error that says how to create it.
pub fn load_prompts(skill: &TriggerSkill) -> anyhow::Result<TriggerPrompts> {
    let path = prompts_path(&skill.dir);
    if !path.is_file() {
        bail!(
            "no prompts for skill `{}`: {} does not exist.\n  Run `aptitude trigger {} --generate` \
             to draft one, or write it yourself as `should: [..]` / `should_not: [..]`.",
            skill.name,
            path.display(),
            skill.name
        );
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let prompts = parse_prompts(&text).with_context(|| format!("Invalid {}", path.display()))?;
    if prompts.is_empty() {
        bail!("{} has no prompts", path.display());
    }
    Ok(prompts)
}

/// Parse the YAML of a prompts file.
pub fn parse_prompts(text: &str) -> anyhow::Result<TriggerPrompts> {
    if text.trim().is_empty() {
        return Ok(TriggerPrompts::default());
    }
    let p: TriggerPrompts = serde_yaml::from_str(text)?;
    Ok(p)
}

/// The prompt sent to the model by `--generate`.
pub fn generation_prompt(skill: &TriggerSkill) -> String {
    let body: Vec<&str> = skill.body.lines().take(GENERATE_BODY_LINES).collect();
    format!(
        "You are helping test when an AI coding agent decides to use a skill.\n\
         \n\
         Skill name: {name}\n\
         Skill description: {desc}\n\
         Skill body (first {n} lines):\n\
         <<<\n{body}\n>>>\n\
         \n\
         Write test prompts as a user would type them to the agent:\n\
         - \"should\": 8 realistic, varied user requests that should make the agent use this skill. \
         Vary wording, length and directness; most should not name the skill.\n\
         - \"should_not\": 8 near-miss requests in the same domain that should NOT use this skill.\n\
         \n\
         Reply with only a JSON object, no prose: {{\"should\": [...], \"should_not\": [...]}}",
        name = skill.name,
        desc = skill.description,
        n = GENERATE_BODY_LINES,
        body = body.join("\n"),
    )
}

/// Parse the model's reply to [`generation_prompt`]. Tolerates ```json fences and prose
/// around the object.
pub fn parse_generated(reply: &str) -> anyhow::Result<TriggerPrompts> {
    let start = reply.find('{').context("no JSON object in the reply")?;
    let end = reply.rfind('}').context("no JSON object in the reply")?;
    if end < start {
        bail!("no JSON object in the reply");
    }
    let p: TriggerPrompts = serde_json::from_str(&reply[start..=end])
        .context("reply is not a {\"should\": [..], \"should_not\": [..]} object")?;
    let clean = |v: Vec<String>| -> Vec<String> {
        v.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    };
    let p = TriggerPrompts { should: clean(p.should), should_not: clean(p.should_not) };
    if p.should.is_empty() || p.should_not.is_empty() {
        bail!("reply has an empty `should` or `should_not` list");
    }
    Ok(p)
}

/// Render a prompts file with the generated header.
pub fn render_prompts_file(p: &TriggerPrompts) -> anyhow::Result<String> {
    Ok(format!("{GENERATED_HEADER}{}", serde_yaml::to_string(p)?))
}

/// Draft a prompts file for `skill` with the model and write it. Refuses to overwrite an
/// existing file. Returns the path written.
pub fn generate(skill: &TriggerSkill, model: Option<&str>) -> anyhow::Result<PathBuf> {
    let path = prompts_path(&skill.dir);
    if path.exists() {
        bail!(
            "{} already exists; aptitude never overwrites it. Edit it, or delete it and run \
             --generate again.",
            path.display()
        );
    }
    let reply = AgentHarness::new()
        .grade(Some(AgentType::Claude), &generation_prompt(skill), model)
        .context("prompt generation failed")?;
    let prompts = parse_generated(&reply)
        .with_context(|| format!("could not parse the generated prompts:\n{reply}"))?;
    std::fs::write(&path, render_prompts_file(&prompts)?)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prompts_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo");
        let skill = super::super::skills::load_skill(
            &root.join(".claude/skills/demo-greeter"),
            &root,
        )
        .unwrap();
        let p = load_prompts(&skill).unwrap();
        assert_eq!(p.should.len(), 2);
        assert_eq!(p.should_not, vec!["Translate \"hello\" into French"]);
    }

    #[test]
    fn missing_prompts_file_mentions_generate() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo");
        let skill = super::super::skills::load_skill(&root.join("skills/dir-named"), &root).unwrap();
        let err = load_prompts(&skill).unwrap_err().to_string();
        assert!(err.contains("--generate"), "{err}");
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(parse_prompts("should: [a]\nshouldnt: [b]\n").is_err());
    }

    #[test]
    fn parses_generated_plain_and_fenced() {
        let plain = r#"{"should": ["a", " b "], "should_not": ["c"]}"#;
        let fenced = format!("Here you go:\n```json\n{plain}\n```\n");
        for reply in [plain.to_string(), fenced] {
            let p = parse_generated(&reply).unwrap();
            assert_eq!(p.should, vec!["a", "b"]);
            assert_eq!(p.should_not, vec!["c"]);
        }
        assert!(parse_generated("no json").is_err());
        assert!(parse_generated(r#"{"should": [], "should_not": ["c"]}"#).is_err());
    }

    #[test]
    fn rendered_file_round_trips() {
        let p = TriggerPrompts { should: vec!["a: b".into()], should_not: vec!["c".into()] };
        let text = render_prompts_file(&p).unwrap();
        assert!(text.starts_with("# Drafted by aptitude trigger --generate"));
        assert_eq!(parse_prompts(&text).unwrap(), p);
    }

    #[test]
    fn generation_prompt_has_skill() {
        let skill = TriggerSkill {
            name: "n".into(),
            dir: PathBuf::new(),
            skill_md: PathBuf::new(),
            description: "desc".into(),
            description_line: 3,
            body: (0..100).map(|i| format!("line{i}")).collect::<Vec<_>>().join("\n"),
        };
        let p = generation_prompt(&skill);
        assert!(p.contains("Skill name: n") && p.contains("desc") && p.contains("line59"));
        assert!(!p.contains("line60"));
    }
}
