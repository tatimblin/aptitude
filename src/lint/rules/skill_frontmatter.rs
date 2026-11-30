//! `skill-frontmatter`: a skill's `SKILL.md` frontmatter breaks the Agent Skills spec.
//!
//! Parity with `scripts/check-skills.mjs` in the `skills` repo
//! (<https://agentskills.io/specification>); every check there is replicated here:
//!
//! - no frontmatter block → error
//! - `name`: required, equal to the skill directory name, `^[a-z0-9]+(-[a-z0-9]+)*$`, ≤ 64 chars
//! - `description`: required and non-empty, ≤ 1024 chars
//! - `compatibility`: optional, ≤ 500 chars
//! - sibling `.claude-plugin/plugin.json` (if present): same `name` (error); a different
//!   `description` is only a warning (a marketplace listing may carry a shorter one)
//!
//! Lengths are counted in UTF-16 code units, as JavaScript's `String.length` does.

use std::path::Path;

use regex::Regex;
use serde_json::Value;

use super::{items_of, read, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::{ItemKind, Source, SourceKind};

const NAME: &str = "skill-frontmatter";

/// Checks `SKILL.md` frontmatter (from [`Source::frontmatter`]) and `plugin.json` agreement.
pub struct SkillFrontmatter;

impl Rule for SkillFrontmatter {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Fact
    }
    fn default_severity(&self) -> Severity {
        Severity::Error
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "A SKILL.md whose name, description or compatibility breaks the Agent Skills spec"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let name_re = Regex::new(r"^[a-z0-9]+(-[a-z0-9]+)*$").unwrap();
        let mut out = Vec::new();
        for src in ctx
            .model
            .sources
            .iter()
            .filter(|s| s.kind == SourceKind::Skill)
        {
            let dir = src.path.parent().unwrap_or(Path::new(""));
            let dir_name = dir
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default();
            let diag = |key: &str, msg: String| {
                ctx.diag(NAME, Layer::Fact, &src.path, key_line(ctx, src, key), msg)
            };

            let Some(fm) = src.frontmatter.as_ref() else {
                out.push(diag("", "SKILL.md has no --- frontmatter --- block".into()));
                continue;
            };
            let name = field(fm, "name");
            let description = field(fm, "description");

            match name.as_deref() {
                None => out.push(diag("name", "no `name`".into())),
                Some(n) => {
                    if n != dir_name {
                        out.push(diag(
                            "name",
                            format!("name \"{n}\" does not match the directory \"{dir_name}\""),
                        ));
                    }
                    if js_len(n) > 64 || !name_re.is_match(n) {
                        out.push(diag(
                            "name",
                            format!("name \"{n}\" is not lowercase-hyphenated or is over 64 chars"),
                        ));
                    }
                }
            }
            match description.as_deref() {
                None => out.push(diag("description", "no `description`".into())),
                Some(d) if js_len(d) > 1024 => out.push(diag(
                    "description",
                    format!("description is {} chars (max 1024)", js_len(d)),
                )),
                Some(_) => {}
            }
            if let Some(c) = field(fm, "compatibility").filter(|c| js_len(c) > 500) {
                out.push(diag(
                    "compatibility",
                    format!("compatibility is {} chars (max 500)", js_len(&c)),
                ));
            }

            let pj = dir.join(".claude-plugin").join("plugin.json");
            let Some(text) = read(ctx, &pj) else { continue };
            let plugin: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    out.push(ctx.diag(
                        NAME,
                        Layer::Fact,
                        &pj,
                        0,
                        format!("invalid plugin.json: {e}"),
                    ));
                    continue;
                }
            };
            let p_name = plugin.get("name").and_then(Value::as_str);
            if p_name != name.as_deref() {
                out.push(ctx.diag(
                    NAME,
                    Layer::Fact,
                    &pj,
                    0,
                    format!(
                        "plugin.json name \"{}\" differs from SKILL.md",
                        p_name.unwrap_or("")
                    ),
                ));
            }
            if let Some(d) = description.as_deref() {
                if plugin.get("description").and_then(Value::as_str) != Some(d) {
                    let mut w = ctx.diag(
                        NAME,
                        Layer::Fact,
                        &pj,
                        0,
                        "plugin.json description differs from SKILL.md",
                    );
                    w.severity = w.severity.min(Severity::Warning);
                    out.push(w);
                }
            }
        }
        out
    }
}

/// A frontmatter field as a non-empty string (`None` when missing or empty, as in JS `!x`).
fn field(fm: &Value, key: &str) -> Option<String> {
    let s = match fm.get(key)? {
        Value::String(s) => s.trim().to_string(),
        Value::Null => return None,
        other => other.to_string(),
    };
    (!s.is_empty()).then_some(s)
}

/// String length in UTF-16 code units.
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The line of `key:` in the source's frontmatter item, else the frontmatter's first line,
/// else 1.
fn key_line(ctx: &Ctx, src: &Source, key: &str) -> u32 {
    let Some(item) = items_of(ctx.model, &src.path).find(|i| i.kind == ItemKind::Frontmatter)
    else {
        return 1;
    };
    if !key.is_empty() {
        let prefix = format!("{key}:");
        if let Some(n) = item.text.lines().position(|l| l.starts_with(&prefix)) {
            return item.lines.0 + n as u32;
        }
    }
    item.lines.0
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use serde_json::json;

    fn model(root: &Path, fm: Option<Value>) -> crate::steering::SteeringModel {
        let mut b = ModelBuilder::new(root).skill("skills/my-skill");
        if let Some(fm) = fm {
            b = b.frontmatter(fm).item(
                ItemKind::Frontmatter,
                1,
                "---\nname: x\ndescription: y\ncompatibility: z\n---",
            );
        }
        b.build()
    }

    fn msgs(d: &[Diagnostic]) -> Vec<String> {
        d.iter().map(|d| d.message.clone()).collect()
    }

    #[test]
    fn valid_skill_passes() {
        let dir = tempfile::tempdir().unwrap();
        let m = model(
            dir.path(),
            Some(json!({"name": "my-skill", "description": "Does a thing."})),
        );
        assert!(run(&SkillFrontmatter, &m, "").is_empty());
    }

    #[test]
    fn missing_frontmatter() {
        let dir = tempfile::tempdir().unwrap();
        let d = run(&SkillFrontmatter, &model(dir.path(), None), "");
        assert_eq!(msgs(&d), vec!["SKILL.md has no --- frontmatter --- block"]);
        assert_eq!(d[0].severity, Severity::Error);
    }

    #[test]
    fn name_and_description_checks() {
        let dir = tempfile::tempdir().unwrap();
        let m = model(
            dir.path(),
            Some(json!({"name": "My_Skill", "description": ""})),
        );
        let d = run(&SkillFrontmatter, &m, "");
        assert_eq!(
            msgs(&d),
            vec![
                "name \"My_Skill\" does not match the directory \"my-skill\"",
                "name \"My_Skill\" is not lowercase-hyphenated or is over 64 chars",
                "no `description`",
            ]
        );
        assert_eq!(d[0].line, 2);
        assert_eq!(d[2].line, 3);

        let m = model(
            dir.path(),
            Some(json!({"description": "x".repeat(1025), "compatibility": "c".repeat(501)})),
        );
        assert_eq!(
            msgs(&run(&SkillFrontmatter, &m, "")),
            vec![
                "no `name`",
                "description is 1025 chars (max 1024)",
                "compatibility is 501 chars (max 500)"
            ]
        );
    }

    #[test]
    fn plugin_json_agreement() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let m = model(
            root,
            Some(json!({"name": "my-skill", "description": "Long description."})),
        );
        write(
            root,
            "skills/my-skill/.claude-plugin/plugin.json",
            r#"{"name": "my-skill", "description": "Short."}"#,
        );
        let d = run(&SkillFrontmatter, &m, "");
        assert_eq!(
            msgs(&d),
            vec!["plugin.json description differs from SKILL.md"]
        );
        assert_eq!(d[0].severity, Severity::Warning);

        write(
            root,
            "skills/my-skill/.claude-plugin/plugin.json",
            r#"{"name": "other", "description": "Long description."}"#,
        );
        let d = run(&SkillFrontmatter, &m, "");
        assert_eq!(
            msgs(&d),
            vec!["plugin.json name \"other\" differs from SKILL.md"]
        );
        assert_eq!(d[0].severity, Severity::Error);
    }
}
