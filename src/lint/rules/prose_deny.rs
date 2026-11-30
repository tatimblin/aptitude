//! `prose-deny`: a "never run `X`" that a permission deny rule could enforce.

use regex::Regex;
use serde_json::Value;

use super::{line_at, read, SUGGESTED};
use crate::lint::diagnostic::{Ctx, Diagnostic, Edit, Layer, Rule, Severity};
use crate::steering::{ItemKind, SourceKind};

const NAME: &str = "prose-deny";

/// Items saying "never/don't/do not run|use|call|execute `X`" where no `permissions.deny`
/// entry of any settings source mentions `X`. Suggests a `Bash(X:*)` deny rule instead.
/// Settings are read from the source's parsed frontmatter (the settings JSON), else from disk.
pub struct ProseDeny;

impl Rule for ProseDeny {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Opinion
    }
    fn default_severity(&self) -> Severity {
        Severity::Info
    }
    fn presets(&self) -> &'static [&'static str] {
        SUGGESTED
    }
    fn description(&self) -> &'static str {
        "A prose ban on a command that a permission deny rule could enforce"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let re = Regex::new(
            r"(?i)\b(?:never|don't|don’t|do not)\s+(?:run|use|call|execute)\s+`([^`\n]+)`",
        )
        .unwrap();
        let deny = deny_entries(ctx);
        let mut out = Vec::new();
        for item in &ctx.model.items {
            if matches!(item.kind, ItemKind::Code | ItemKind::Frontmatter) {
                continue;
            }
            let Some(src) = ctx.model.source(&item.source) else {
                continue;
            };
            if src.kind == SourceKind::Settings {
                continue;
            }
            for cap in re.captures_iter(&item.text) {
                let cmd = cap[1].trim();
                if cmd.is_empty() || deny.iter().any(|d| d.contains(cmd)) {
                    continue;
                }
                let at = cap.get(0).map_or(0, |m| m.start());
                let mut d = ctx.diag(
                    NAME,
                    Layer::Opinion,
                    &item.source,
                    line_at(item, at),
                    format!("`{cmd}` could be a permission deny rule"),
                );
                d.item_id = Some(item.id.clone());
                d.fixes.push(Edit::ToPermission {
                    item: item.id.clone(),
                    pattern: format!("Bash({cmd}:*)"),
                });
                out.push(d);
            }
        }
        out
    }
}

/// Every `permissions.deny` string of every settings source.
fn deny_entries(ctx: &Ctx) -> Vec<String> {
    let mut out = Vec::new();
    for s in ctx
        .model
        .sources
        .iter()
        .filter(|s| s.kind == SourceKind::Settings)
    {
        let json = s
            .frontmatter
            .clone()
            .or_else(|| read(ctx, &s.path).and_then(|t| serde_json::from_str(&t).ok()));
        if let Some(Value::Array(a)) = json.as_ref().and_then(|j| j.pointer("/permissions/deny")) {
            out.extend(a.iter().filter_map(Value::as_str).map(str::to_string));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use serde_json::json;

    fn model(root: &std::path::Path, deny: &[&str]) -> crate::steering::SteeringModel {
        ModelBuilder::new(root)
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item(
                ItemKind::Bullet,
                3,
                "- Use pnpm.\n  Never run `npm install` here.",
            )
            .item(ItemKind::Paragraph, 5, "Do not use `git push --force`.")
            .item(ItemKind::Paragraph, 7, "Never forget to run `make check`.")
            .item(ItemKind::Code, 9, "```\n# never run `rm -rf /`\n```")
            .source(".claude/settings.json", SourceKind::Settings)
            .frontmatter(json!({"permissions": {"deny": deny}}))
            .build()
    }

    #[test]
    fn suggests_permission_rules() {
        let dir = tempfile::tempdir().unwrap();
        let d = run(&ProseDeny, &model(dir.path(), &[]), "");
        let msgs: Vec<_> = d.iter().map(|d| (d.line, d.message.as_str())).collect();
        assert_eq!(
            msgs,
            vec![
                (4, "`npm install` could be a permission deny rule"),
                (5, "`git push --force` could be a permission deny rule"),
            ]
        );
        assert_eq!(
            d[0].fixes,
            vec![Edit::ToPermission {
                item: d[0].item_id.clone().unwrap(),
                pattern: "Bash(npm install:*)".into()
            }]
        );
    }

    #[test]
    fn existing_deny_rule_suppresses() {
        let dir = tempfile::tempdir().unwrap();
        let d = run(&ProseDeny, &model(dir.path(), &["Bash(npm install:*)"]), "");
        assert_eq!(d.len(), 1);
        assert!(d[0].message.contains("git push --force"));
    }
}
