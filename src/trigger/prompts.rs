//! The prompts file (default `tests/<skill>/triggers.yaml`, set by `trigger.prompts`) and
//! `--generate`. The old in-skill location `<skill dir>/aptitude.triggers.yaml` is still read,
//! with a deprecation note.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use super::skills::TriggerSkill;
use crate::agents::{AgentHarness, AgentType};

/// File name of the deprecated in-skill prompts file (it shipped with every install of the
/// skill). Still read as a fallback; never written.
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

/// Where prompts files live: `template` (with `{skill}`) resolved against `root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptsLocation {
    /// The directory the template is relative to (the config file's directory).
    pub root: PathBuf,
    /// `trigger.prompts`, e.g. `tests/{skill}/triggers.yaml`.
    pub template: String,
}

impl PromptsLocation {
    /// A location with the default template.
    pub fn new(root: impl Into<PathBuf>, template: impl Into<String>) -> Self {
        Self { root: root.into(), template: template.into() }
    }

    /// The location set by `trigger.prompts` in the config file at `cfg_path` (relative to
    /// its directory), or relative to `root` without a config file.
    pub fn from_config(cfg_path: Option<&Path>, root: &Path, template: &str) -> Self {
        Self::new(cfg_path.and_then(Path::parent).unwrap_or(root), template)
    }

    /// The configured prompts file for `skill` (where `--generate` / `--from-logs` write).
    pub fn path(&self, skill: &TriggerSkill) -> PathBuf {
        self.root.join(self.template.replace("{skill}", &skill.name))
    }

    /// The file to read for `skill`: the configured one, else the deprecated in-skill
    /// file. `None` if neither exists.
    pub fn existing(&self, skill: &TriggerSkill) -> Option<PathBuf> {
        let configured = self.path(skill);
        if configured.is_file() {
            return Some(configured);
        }
        let legacy = legacy_prompts_path(&skill.dir);
        legacy.is_file().then_some(legacy)
    }
}

/// Path of the deprecated in-skill prompts file for a skill directory.
pub fn legacy_prompts_path(skill_dir: &Path) -> PathBuf {
    skill_dir.join(PROMPTS_FILE)
}

/// The deprecation note for a prompts file found inside the skill.
pub fn legacy_note(legacy: &Path, configured: &Path) -> String {
    format!(
        "note: reading {} from inside the skill (deprecated: it ships with every install). \
         Move it to {}.",
        legacy.display(),
        configured.display()
    )
}

/// Load a skill's prompts file from `loc` (falling back to the deprecated in-skill file,
/// with a note on stderr). A missing file is an error that says how to create it.
pub fn load_prompts(skill: &TriggerSkill, loc: &PromptsLocation) -> anyhow::Result<TriggerPrompts> {
    let configured = loc.path(skill);
    let Some(path) = loc.existing(skill) else {
        bail!(
            "no prompts for skill `{}`: {} does not exist.\n  Run `aptitude trigger {} --generate` \
             to draft one, or write it yourself as `should: [..]` / `should_not: [..]`.",
            skill.name,
            configured.display(),
            skill.name
        );
    };
    if path != configured {
        eprintln!("{}", legacy_note(&path, &configured));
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
         These prompts test recall: whether the skill still fires when a real user describes \
         their need in their own words. Prompts that reuse the description's words only test \
         string matching, so write them the way a real user would phrase the need:\n\
         - Describe the situation or goal, not the skill. Be indirect: say what is going wrong \
         or what they want done, as someone who has never read the description.\n\
         - Use no product jargon or terms of art from the description; use the plain words a \
         user would.\n\
         - Never copy any sequence of 3 or more words from the description.\n\
         - Mix lengths: some terse (under 10 words), some long with context, details or a \
         pasted error.\n\
         \n\
         - \"should\": 8 such requests that should make the agent use this skill. Do not name \
         the skill.\n\
         - \"should_not\": 8 near-misses that sit in sibling or adjacent territory: they share \
         the domain, tools or vocabulary of this skill, but the task is one a neighbouring \
         skill or plain coding would handle, so this skill should NOT be used.\n\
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

/// Length of the word sequence that marks a should-prompt as copied from the description.
pub const ECHO_WORDS: usize = 4;

/// Drop the should-prompts that share a sequence of [`ECHO_WORDS`] words (lowercase,
/// punctuation ignored) with `description`: they test string matching, not whether the skill
/// fires for a need phrased in the user's own words. Returns the kept prompts and how many
/// were dropped. `should_not` is left alone.
pub fn drop_description_echoes(p: TriggerPrompts, description: &str) -> (TriggerPrompts, usize) {
    let grams = |text: &str| -> std::collections::HashSet<Vec<String>> {
        let words: Vec<String> = text
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect();
        words.windows(ECHO_WORDS).map(<[String]>::to_vec).collect()
    };
    let desc = grams(description);
    let before = p.should.len();
    let should: Vec<String> =
        p.should.into_iter().filter(|s| grams(s).is_disjoint(&desc)).collect();
    let dropped = before - should.len();
    (TriggerPrompts { should, should_not: p.should_not }, dropped)
}

/// Render a prompts file with the generated header.
pub fn render_prompts_file(p: &TriggerPrompts) -> anyhow::Result<String> {
    Ok(format!("{GENERATED_HEADER}{}", serde_yaml::to_string(p)?))
}

/// Write a new prompts file, creating its parent directories.
pub fn write_new(path: &Path, text: &str) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    std::fs::write(path, text).with_context(|| format!("Failed to write {}", path.display()))
}

/// What [`generate`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generated {
    /// The prompts file written.
    pub path: PathBuf,
    /// Should-prompts dropped for copying the description (see [`drop_description_echoes`]).
    pub dropped: usize,
}

/// Draft a prompts file for `skill` with the model and write it to `loc`, after dropping
/// should-prompts that copy the description. Refuses to overwrite an existing file (at the
/// configured or the deprecated in-skill location).
pub fn generate(skill: &TriggerSkill, model: Option<&str>, loc: &PromptsLocation) -> anyhow::Result<Generated> {
    let path = loc.path(skill);
    if let Some(existing) = loc.existing(skill) {
        bail!(
            "{} already exists; aptitude never overwrites it. Edit it, or delete it and run \
             --generate again.",
            existing.display()
        );
    }
    let reply = AgentHarness::new()
        .grade(Some(AgentType::Claude), &generation_prompt(skill), model)
        .context("prompt generation failed")?;
    let prompts = parse_generated(&reply)
        .with_context(|| format!("could not parse the generated prompts:\n{reply}"))?;
    let (prompts, dropped) = drop_description_echoes(prompts, &skill.description);
    if prompts.should.is_empty() {
        bail!(
            "all {dropped} generated should-prompts copied {ECHO_WORDS}+ words from the \
             description; nothing written. Run --generate again or write them by hand."
        );
    }
    write_new(&path, &render_prompts_file(&prompts)?)?;
    Ok(Generated { path, dropped })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_loc(root: &Path) -> PromptsLocation {
        PromptsLocation::new(root, crate::lint::config::DEFAULT_PROMPTS_TEMPLATE)
    }

    #[test]
    fn parses_legacy_in_skill_prompts_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo");
        let skill = super::super::skills::load_skill(
            &root.join(".claude/skills/demo-greeter"),
            &root,
        )
        .unwrap();
        let loc = default_loc(&root);
        assert_eq!(loc.existing(&skill), Some(legacy_prompts_path(&skill.dir)));
        let p = load_prompts(&skill, &loc).unwrap();
        assert_eq!(p.should.len(), 2);
        assert_eq!(p.should_not, vec!["Translate \"hello\" into French"]);
    }

    #[test]
    fn configured_location_wins_over_legacy() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo");
        let skill = super::super::skills::load_skill(
            &root.join(".claude/skills/demo-greeter"),
            &root,
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let loc = PromptsLocation::new(tmp.path(), "t/{skill}/p.yaml");
        assert_eq!(loc.path(&skill), tmp.path().join("t/greeter/p.yaml"));
        write_new(&loc.path(&skill), "should: [x]\nshould_not: [y]\n").unwrap();
        assert_eq!(loc.existing(&skill), Some(loc.path(&skill)));
        let p = load_prompts(&skill, &loc).unwrap();
        assert_eq!(p.should, vec!["x"]);
        let note = legacy_note(Path::new("a"), Path::new("b"));
        assert!(note.contains("deprecated") && note.contains("Move it to b"), "{note}");
    }

    #[test]
    fn missing_prompts_file_mentions_generate_and_new_path() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trigger/repo");
        let skill = super::super::skills::load_skill(&root.join("skills/dir-named"), &root).unwrap();
        let err = load_prompts(&skill, &default_loc(&root)).unwrap_err().to_string();
        assert!(err.contains("--generate"), "{err}");
        assert!(err.contains("tests/dir-named/triggers.yaml"), "{err}");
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
    fn drops_should_prompts_that_copy_the_description() {
        let desc = "Use when the user asks for a formal greeting, e.g. a letter opening.";
        let p = TriggerPrompts {
            should: vec![
                "Write something for a formal greeting card".into(), // "for a formal greeting"
                "The user ASKS for a Formal... greeting please".into(),  // case/punct ignored
                "how do I open a letter to my landlord politely".into(), // 3-word overlaps only
                "greet Ada".into(),
            ],
            should_not: vec!["the user asks for a formal greeting".into()],
        };
        let (kept, dropped) = drop_description_echoes(p, desc);
        assert_eq!(dropped, 2);
        assert_eq!(kept.should, ["how do I open a letter to my landlord politely", "greet Ada"]);
        assert_eq!(kept.should_not.len(), 1, "should_not is never filtered");

        let p = TriggerPrompts { should: vec!["a b c".into()], should_not: vec![] };
        assert_eq!(drop_description_echoes(p.clone(), "").1, 0);
        assert_eq!(drop_description_echoes(p, "a b c").1, 0, "shorter than 4 words");
    }

    #[test]
    fn generation_prompt_asks_for_user_phrasing() {
        let skill = TriggerSkill {
            name: "n".into(),
            dir: PathBuf::new(),
            skill_md: PathBuf::new(),
            description: "desc".into(),
            description_line: 3,
            body: String::new(),
        };
        let p = generation_prompt(&skill);
        assert!(p.contains("3 or more words from the description"), "{p}");
        assert!(p.contains("jargon") && p.contains("indirect") && p.contains("terse"), "{p}");
        assert!(p.contains("sibling or adjacent territory"), "{p}");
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
