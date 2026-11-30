//! `skill-repo-path`: a skill that refers to its own files (or another skill's) by their
//! repo-relative path. A skill is installed elsewhere (a plugin dir, `~/.claude/skills`), so
//! those paths won't exist there; paths must be relative to the skill dir or qualified with
//! `$SKILL_DIR` / `${CLAUDE_PLUGIN_ROOT}`.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use super::{skill_dir, strip_prefixes, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Edit, Layer, Rule, Severity};
use crate::steering::{Item, RefKind, SourceKind, SteeringModel};

const NAME: &str = "skill-repo-path";

/// Reports unfenced, unqualified path/script refs in a skill's files (`SKILL.md` or any other
/// file of the skill) whose value starts with:
///
/// - the skill's own repo-relative directory (`skills/x/references/a.md` inside
///   `skills/x/SKILL.md`): fixable by rewriting it to the skill-relative `references/a.md`;
/// - a folder that holds skills (`skills/other/...`): it points into another skill's folder,
///   which may not be installed alongside this one. No fix.
pub struct SkillRepoPath;

impl Rule for SkillRepoPath {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Fact
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "A skill refers to a file by its path in this repo, which won't exist once the skill is installed"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let model = ctx.model;
        let containers = containers(model);
        let mut out = Vec::new();
        for item in &model.items {
            let Some(source) = model.source(&item.source) else {
                continue;
            };
            if !matches!(source.kind, SourceKind::Skill | SourceKind::SkillFile) {
                continue;
            }
            let own = source
                .skill
                .as_deref()
                .and_then(|s| skill_dir(model, s))
                .filter(|d| !d.as_os_str().is_empty());
            let mut reported = HashSet::new();
            let mut fix_text: Option<String> = None;
            for r in &item.refs {
                if !matches!(r.kind, RefKind::Path | RefKind::Script)
                    || r.in_fence
                    || r.qualifier.is_some()
                {
                    continue;
                }
                let value = strip_prefixes(&r.value);
                if !reported.insert(value) {
                    continue;
                }
                if let Some(rel) = own.as_deref().and_then(|d| under(value, d)) {
                    let mut d = if rel.is_empty() {
                        ctx.diag(
                            NAME,
                            Layer::Fact,
                            &item.source,
                            r.line,
                            format!(
                                "`{value}` is a path in this repo; once the skill is installed it won't exist — use `$SKILL_DIR`"
                            ),
                        )
                    } else {
                        let text = fix_text
                            .get_or_insert_with(|| own_rewritten(item, own.as_deref().unwrap()));
                        let mut d = ctx.diag(
                            NAME,
                            Layer::Fact,
                            &item.source,
                            r.line,
                            format!(
                                "`{value}` is a path in this repo; once the skill is installed it won't exist — use `{rel}`"
                            ),
                        );
                        d.fixes.push(Edit::Replace {
                            item: item.id.clone(),
                            text: text.clone(),
                        });
                        d
                    };
                    d.item_id = Some(item.id.clone());
                    out.push(d);
                } else if let Some(c) = containers
                    .iter()
                    .find(|c| under(value, c).is_some_and(|r| !r.is_empty()))
                {
                    let mut d = ctx.diag(
                        NAME,
                        Layer::Fact,
                        &item.source,
                        r.line,
                        format!(
                            "`{value}` points into another skill's folder (`{}/`) by its path in this repo; once installed, that skill may not be there",
                            c.display()
                        ),
                    );
                    d.item_id = Some(item.id.clone());
                    out.push(d);
                }
            }
        }
        out
    }
}

/// Non-empty repo-relative folders that directly hold a skill dir (e.g. `skills`,
/// `.claude/skills`).
fn containers(model: &SteeringModel) -> BTreeSet<PathBuf> {
    model
        .sources
        .iter()
        .filter(|s| s.kind == SourceKind::Skill)
        .filter_map(|s| s.path.parent()?.parent())
        .filter(|c| !c.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .collect()
}

/// `value` relative to `dir` if it is `dir` or inside it (component-wise; a trailing `/` is
/// tolerated), else `None`.
fn under<'v>(value: &'v str, dir: &Path) -> Option<&'v str> {
    let dir = dir.to_str()?;
    let rest = value.strip_prefix(dir)?;
    if rest.is_empty() {
        return Some("");
    }
    rest.strip_prefix('/')
}

/// The item's text with every `<own dir>/` prefix (not preceded by a path character) removed.
fn own_rewritten(item: &Item, own: &Path) -> String {
    let prefix = format!("{}/", own.display());
    let mut out = String::with_capacity(item.text.len());
    let mut rest = item.text.as_str();
    while let Some(at) = rest.find(&prefix) {
        let before = rest[..at].chars().next_back();
        let path_char = before.is_some_and(|c| c.is_alphanumeric() || "/._-$}".contains(c));
        out.push_str(&rest[..at]);
        if path_char {
            out.push_str(&prefix);
        }
        rest = &rest[at + prefix.len()..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::steering::{ItemKind, Qualifier, Resolved};

    fn model(text: &str, refs: Vec<crate::steering::Ref>) -> SteeringModel {
        ModelBuilder::new(Path::new("/nonexistent"))
            .skill("skills/other")
            .skill("skills/keyboard-sounds")
            .item_refs(ItemKind::Bullet, 5, text, refs)
            .build()
    }

    #[test]
    fn own_skill_path_with_fix() {
        let text = "- Mix per `skills/keyboard-sounds/references/mixing.md`, run skills/keyboard-sounds/scripts/play.sh";
        let m = model(
            text,
            vec![
                rf(
                    RefKind::Path,
                    "skills/keyboard-sounds/references/mixing.md",
                    5,
                    Resolved::Exists,
                ),
                rf(
                    RefKind::Script,
                    "skills/keyboard-sounds/scripts/play.sh",
                    5,
                    Resolved::Exists,
                ),
            ],
        );
        let d = run(&SkillRepoPath, &m, "");
        assert_eq!(d.len(), 2, "{d:?}");
        assert_eq!(
            d[0].message,
            "`skills/keyboard-sounds/references/mixing.md` is a path in this repo; once the skill is installed it won't exist — use `references/mixing.md`"
        );
        assert_eq!((d[0].severity, d[0].line), (Severity::Warning, 5));
        assert_eq!(d[0].path, Path::new("skills/keyboard-sounds/SKILL.md"));
        let want = Edit::Replace {
            item: m.items[0].id.clone(),
            text: "- Mix per `references/mixing.md`, run scripts/play.sh".into(),
        };
        assert_eq!(d[0].fixes, vec![want.clone()]);
        assert_eq!(d[1].fixes, vec![want]);
    }

    #[test]
    fn other_skill_path_no_fix_and_skill_file_checked() {
        let m = ModelBuilder::new(Path::new("/nonexistent"))
            .skill("skills/other")
            .skill("skills/keyboard-sounds")
            .skill_file("skills/keyboard-sounds", "references/mixing.md")
            .item_refs(
                ItemKind::Paragraph,
                2,
                "See skills/other/SKILL.md and ./skills/gone/x.md",
                vec![
                    rf(RefKind::Path, "skills/other/SKILL.md", 2, Resolved::Exists),
                    rf(RefKind::Path, "./skills/gone/x.md", 2, Resolved::Missing),
                ],
            )
            .build();
        let d = run(&SkillRepoPath, &m, "");
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(
            d[0].message.contains("another skill's folder (`skills/`)"),
            "{}",
            d[0].message
        );
        assert!(
            d[1].message.starts_with("`skills/gone/x.md`"),
            "{}",
            d[1].message
        );
        assert!(d.iter().all(|d| d.fixes.is_empty()));
        assert_eq!(
            d[0].path,
            Path::new("skills/keyboard-sounds/references/mixing.md")
        );
    }

    #[test]
    fn skipped_refs() {
        let mut fenced = rf(
            RefKind::Path,
            "skills/keyboard-sounds/a.md",
            5,
            Resolved::Exists,
        );
        fenced.in_fence = true;
        let mut qualified = rf(
            RefKind::Script,
            "skills/keyboard-sounds/s.sh",
            5,
            Resolved::Unknown,
        );
        qualified.qualifier = Some(Qualifier::PluginRoot);
        let m = model(
            "- x",
            vec![
                fenced,
                qualified,
                rf(RefKind::Path, "references/a.md", 5, Resolved::Exists),
                rf(RefKind::Path, "skillsets/x.md", 5, Resolved::Missing),
                rf(RefKind::Path, "skills", 5, Resolved::Exists),
                rf(
                    RefKind::Url,
                    "skills/keyboard-sounds/x",
                    5,
                    Resolved::Unknown,
                ),
            ],
        );
        assert!(run(&SkillRepoPath, &m, "").is_empty());

        // Not a skill source: CLAUDE.md may use repo paths.
        let m = ModelBuilder::new(Path::new("/nonexistent"))
            .skill("skills/keyboard-sounds")
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                1,
                "- skills/keyboard-sounds/SKILL.md",
                vec![rf(
                    RefKind::Path,
                    "skills/keyboard-sounds/SKILL.md",
                    1,
                    Resolved::Exists,
                )],
            )
            .build();
        assert!(run(&SkillRepoPath, &m, "").is_empty());
    }

    #[test]
    fn own_dir_itself_and_rewrite_boundaries() {
        let m = model(
            "- in skills/keyboard-sounds",
            vec![rf(
                RefKind::Path,
                "skills/keyboard-sounds",
                5,
                Resolved::Exists,
            )],
        );
        let d = run(&SkillRepoPath, &m, "");
        assert_eq!(d.len(), 1);
        assert!(d[0].message.ends_with("use `$SKILL_DIR`"));
        assert!(d[0].fixes.is_empty());

        let item = &model(
            "a skills/keyboard-sounds/x and my-skills/keyboard-sounds/y",
            vec![],
        )
        .items[0];
        assert_eq!(
            own_rewritten(item, Path::new("skills/keyboard-sounds")),
            "a x and my-skills/keyboard-sounds/y"
        );
    }
}
