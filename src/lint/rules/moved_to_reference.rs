//! `moved-to-reference` (diff): lines removed from a SKILL.md and added to one of the
//! skill's reference files, so they now load only when the agent opens that file.

use std::collections::BTreeSet;
use std::path::Path;

use super::{params, read, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::lint::diff;
use crate::steering::{ItemKind, Load, RefKind, SourceKind, SteeringModel};

/// Rule name (the CLI adds measured open rates to its findings).
pub const NAME: &str = "moved-to-reference";

/// With a base: per skill, the lines (trimmed, list markers dropped, at least
/// `min_line_chars` long) that SKILL.md had at the base and no longer has, and that one of
/// the skill's on-demand `.md` files did not have and now has. Reported per reference file
/// when at least `min_lines` moved, saying whether a command moved with them. `aptitude
/// lint` / `check` add the file's measured open rate when session data exists
/// (`aptitude profile`).
pub struct MovedToReference;

#[derive(Debug, serde::Deserialize)]
#[serde(default)]
struct P {
    min_lines: usize,
    min_line_chars: usize,
}

impl Default for P {
    fn default() -> Self {
        Self { min_lines: 2, min_line_chars: 20 }
    }
}

impl Rule for MovedToReference {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Fact
    }
    fn default_severity(&self) -> Severity {
        Severity::Info
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "Lines moved from a SKILL.md (loads on invoke) to a reference file (loads on demand)"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let Some(base) = ctx.base else { return Vec::new() };
        let p: P = match params(ctx, NAME, Layer::Fact) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let mut out = Vec::new();
        for skill_src in ctx.model.sources.iter().filter(|s| s.kind == SourceKind::Skill) {
            let skill_md = skill_src.path.as_path();
            let Some(old_md) = read_at(base, skill_md) else { continue };
            let Some(new_md) = read(ctx, skill_md) else { continue };
            let new_set = line_set(&new_md, p.min_line_chars);
            let gone: Vec<String> = norm_lines(&old_md, p.min_line_chars)
                .into_iter()
                .map(|(_, l)| l)
                .filter(|l| !new_set.contains(l))
                .collect();
            if gone.is_empty() {
                continue;
            }
            let refs = ctx.model.sources.iter().filter(|s| {
                s.kind == SourceKind::SkillFile
                    && s.skill == skill_src.skill
                    && s.load == Load::OnDemand
                    && super::is_md(s)
            });
            for r in refs {
                let Some(now) = read(ctx, &r.path) else { continue };
                let before = read_at(base, &r.path).map(|t| line_set(&t, p.min_line_chars)).unwrap_or_default();
                let moved: Vec<(u32, String)> = norm_lines(&now, p.min_line_chars)
                    .into_iter()
                    .filter(|(_, l)| !before.contains(l) && gone.contains(l))
                    .collect();
                if moved.len() < p.min_lines {
                    continue;
                }
                let command = moved_command(base, skill_md, &moved);
                let rel = r.path.strip_prefix(skill_md.parent().unwrap_or(Path::new(""))).unwrap_or(&r.path);
                let mut d = ctx.diag(
                    NAME,
                    Layer::Fact,
                    &r.path,
                    moved[0].0,
                    format!(
                        "{} lines moved from SKILL.md (loads on invoke) to {} (loads only when opened){}",
                        moved.len(),
                        rel.display(),
                        match &command {
                            Some(c) => format!(", including the command `{c}`"),
                            None => String::new(),
                        }
                    ),
                );
                d.item_id = ctx.model.item_at(&r.path, moved[0].0).map(|i| i.id.clone());
                d.evidence.push(format!("e.g. \"{}\"", clip(&moved[0].1, 80)));
                out.push(d);
            }
        }
        out
    }
}

fn read_at(model: &SteeringModel, rel: &Path) -> Option<String> {
    std::fs::read_to_string(model.root.join(rel)).ok()
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

/// `(1-based line, normalized text)` of the lines at least `min` characters long: trimmed,
/// list markers (`-`, `*`, `1.`) dropped, inner whitespace collapsed.
fn norm_lines(text: &str, min: usize) -> Vec<(u32, String)> {
    text.lines()
        .enumerate()
        .filter_map(|(i, l)| {
            let t = l.trim();
            let t = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).unwrap_or(t);
            let t = diff::strip_number(t);
            let n = t.split_whitespace().collect::<Vec<_>>().join(" ");
            (n.chars().count() >= min).then_some((i as u32 + 1, n))
        })
        .collect()
}

fn line_set(text: &str, min: usize) -> BTreeSet<String> {
    norm_lines(text, min).into_iter().map(|(_, l)| l).collect()
}

/// The first moved line that ran a script or command at the base (a code block or a script
/// ref in SKILL.md), shortened.
fn moved_command(base: &SteeringModel, skill_md: &Path, moved: &[(u32, String)]) -> Option<String> {
    let items: Vec<_> = base.items.iter().filter(|i| i.source == skill_md).collect();
    for (_, line) in moved {
        for i in &items {
            let has_cmd = i.kind == ItemKind::Code
                || i.refs.iter().any(|r| matches!(r.kind, RefKind::Script) || (r.kind == RefKind::Command && r.in_fence));
            if has_cmd && i.text.contains(line.as_str()) && looks_like_command(line) {
                return Some(clip(line, 60));
            }
        }
    }
    None
}

fn looks_like_command(line: &str) -> bool {
    let first = line.split_whitespace().next().unwrap_or("");
    !line.starts_with("```")
        && !line.starts_with("//")
        && !line.starts_with('#')
        && !line.starts_with('<')
        && (first.contains('/') || first.contains('.') || crate::steering::refs::is_known_cli(first) || first.starts_with('$'))
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    const FM: &str = "---\nname: chef\ndescription: d\n---\n# Chef\n\n";

    #[test]
    fn reports_moved_lines_and_command() {
        let base = format!("{FM}## Plan\n\n6. Build the list:\n\n   ```bash\n   python3 \"$SKILL_DIR\"/scripts/shopping_list.py --plan week.md\n   ```\n\n   Use `name:2` to pick a choice for every recipe in the plan.\n");
        let head = format!("{FM}## Plan\n\n6. Build the list (details in `references/planning.md`).\n");
        let refb = "# Planning\n\nSome text that stays the same here.\n";
        let refh = "# Planning\n\nSome text that stays the same here.\n\n## Building the list\n\n```bash\npython3 \"$SKILL_DIR\"/scripts/shopping_list.py --plan week.md\n```\n\nUse `name:2` to pick a choice for every recipe in the plan.\n";
        let (_b, _h, bm, hm) = two_trees(
            &[("skills/chef/SKILL.md", &base), ("skills/chef/references/planning.md", refb), ("skills/chef/scripts/shopping_list.py", "x")],
            &[("skills/chef/SKILL.md", &head), ("skills/chef/references/planning.md", refh), ("skills/chef/scripts/shopping_list.py", "x")],
        );
        let d = run_base(&MovedToReference, &bm, &hm, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].path, Path::new("skills/chef/references/planning.md"));
        assert!(d[0].message.starts_with("2 lines moved from SKILL.md (loads on invoke) to references/planning.md"), "{}", d[0].message);
        assert!(d[0].message.contains("including the command `python3"), "{}", d[0].message);
        assert_eq!(d[0].line, 8);
        // Only one line moved: under min_lines.
        assert!(run_base(&MovedToReference, &bm, &hm, "min_lines: 3").is_empty());
    }
}
