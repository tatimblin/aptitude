//! Built-in lint rules. Each rule lives in its own module and implements the same public
//! [`Rule`] trait that user rules use. See `docs/design/steering-lint.md` section 6.1.

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;

use super::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::{Item, Qualifier, Ref, Source, SourceKind, SteeringModel};

mod budget;
mod coverage;
mod duplicate;
mod env_undocumented;
mod filler;
mod flag_drift;
mod literal_vanished;
mod modality_weakened;
pub(crate) mod moved_to_reference;
mod misplaced;
mod orphan_file;
mod overlong;
mod pii;
mod prose_deny;
mod section_removed;
pub(crate) mod script_src;
mod skill_dependency;
mod skill_frontmatter;
mod skill_repo_path;
mod stale_ref;
mod steps_reordered;
mod value_mismatch;

#[cfg(test)]
pub(crate) mod testutil;

pub use budget::Budget;
pub use coverage::CoverageRule;
pub use duplicate::Duplicate;
pub use env_undocumented::EnvUndocumented;
pub use filler::Filler;
pub use flag_drift::FlagDrift;
pub use literal_vanished::LiteralVanished;
pub use modality_weakened::ModalityWeakened;
pub use moved_to_reference::MovedToReference;
pub use misplaced::Misplaced;
pub use orphan_file::OrphanFile;
pub use overlong::Overlong;
pub use pii::Pii;
pub use prose_deny::ProseDeny;
pub use section_removed::SectionRemoved;
pub use skill_dependency::{SkillDependency, SkillMention};
pub use skill_frontmatter::SkillFrontmatter;
pub use skill_repo_path::SkillRepoPath;
pub use stale_ref::StaleRef;
pub use steps_reordered::{RuleBuried, StepsReordered};
pub use value_mismatch::ValueMismatch;

/// Preset enabling the fact and threshold rules (on by default).
pub const FACTS: &[&str] = &["aptitude:facts"];
/// Opt-in preset enabling the opinion rules.
pub const SUGGESTED: &[&str] = &["aptitude:suggested"];
/// No preset: an opinion rule enabled only by name (`rules: <name>: info`).
pub const NO_PRESET: &[&str] = &[];

/// Every built-in rule.
pub fn builtin() -> Vec<Box<dyn Rule>> {
    vec![
        Box::new(StaleRef),
        Box::new(OrphanFile),
        Box::new(SkillFrontmatter),
        Box::new(SkillRepoPath),
        Box::new(FlagDrift),
        Box::new(EnvUndocumented),
        Box::new(SkillDependency),
        Box::new(SkillMention),
        Box::new(CoverageRule),
        Box::new(Duplicate),
        Box::new(Budget),
        Box::new(Misplaced),
        Box::new(ProseDeny),
        Box::new(Overlong),
        Box::new(Filler),
        Box::new(ValueMismatch),
        Box::new(Pii),
        // Diff rules: report only with a base (`lint --base`, `check --changed`).
        Box::new(SectionRemoved),
        Box::new(MovedToReference),
        Box::new(StepsReordered),
        Box::new(ModalityWeakened),
        Box::new(LiteralVanished),
        Box::new(RuleBuried),
    ]
}

/// Deserialize the rule's params, or a single diagnostic explaining why they are invalid.
pub(crate) fn params<T: DeserializeOwned + Default>(
    ctx: &Ctx,
    rule: &str,
    layer: Layer,
) -> Result<T, Vec<Diagnostic>> {
    ctx.rule.params::<T>().map_err(|e| {
        let mut d = ctx.diag(
            rule,
            layer,
            ".aptitude.yaml",
            0,
            format!("invalid params: {e}"),
        );
        d.severity = Severity::Error;
        vec![d]
    })
}

/// The directory of skill `name` (the parent of its `SKILL.md`), repo-relative.
pub(crate) fn skill_dir(model: &SteeringModel, name: &str) -> Option<PathBuf> {
    model
        .sources
        .iter()
        .find(|s| s.kind == SourceKind::Skill && s.skill.as_deref() == Some(name))
        .map(|s| s.path.parent().unwrap_or(Path::new("")).to_path_buf())
}

/// Items of the source at `path`, in model order.
pub(crate) fn items_of<'m>(
    model: &'m SteeringModel,
    path: &'m Path,
) -> impl Iterator<Item = &'m Item> {
    model.items.iter().filter(move |i| i.source == path)
}

/// Bullets and paragraphs of `.md` sources, grouped by what loads together: all
/// always-loaded sources form one group, and each skill's files (SKILL.md and its other md
/// files) another. Each group is sorted by (source, line). On-demand sources outside a skill
/// (nested CLAUDE.md, path-scoped rules) are left out.
pub(crate) fn load_groups(model: &SteeringModel) -> Vec<Vec<&Item>> {
    use crate::steering::{ItemKind, Load};
    // Group key: None = always loaded; Some(skill) = that skill's files.
    let mut groups: std::collections::BTreeMap<Option<&str>, Vec<&Item>> = Default::default();
    for item in &model.items {
        if !matches!(item.kind, ItemKind::Bullet | ItemKind::Paragraph) {
            continue;
        }
        let Some(src) = model.source(&item.source) else {
            continue;
        };
        if !is_md(src) {
            continue;
        }
        let key = if let Some(skill) = src.skill.as_deref() {
            Some(skill)
        } else if src.load == Load::Always {
            None
        } else {
            continue;
        };
        groups.entry(key).or_default().push(item);
    }
    groups
        .into_values()
        .map(|mut items| {
            items.sort_by(|a, b| (&a.source, a.lines.0).cmp(&(&b.source, b.lines.0)));
            items
        })
        .collect()
}

/// Read a repo-relative file from disk; `None` if unreadable.
pub(crate) fn read(ctx: &Ctx, path: &Path) -> Option<String> {
    std::fs::read_to_string(ctx.root.join(path)).ok()
}

/// True if `path` has a `.md` extension.
pub(crate) fn is_md_path(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// True if `source` is a markdown file.
pub(crate) fn is_md(source: &Source) -> bool {
    source
        .path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// A ref value with any written base prefix (`$SKILL_DIR/`, `${CLAUDE_SKILL_DIR}/`, `./`, ...)
/// stripped. The parser already strips qualifiers; this tolerates values that still carry one.
pub(crate) fn strip_prefixes(value: &str) -> &str {
    let mut v = value.trim();
    loop {
        let before = v;
        for p in [
            "$SKILL_DIR/",
            "${SKILL_DIR}/",
            "$CLAUDE_SKILL_DIR/",
            "${CLAUDE_SKILL_DIR}/",
            "$CLAUDE_PLUGIN_ROOT/",
            "${CLAUDE_PLUGIN_ROOT}/",
            "./",
        ] {
            if let Some(rest) = v.strip_prefix(p) {
                v = rest;
            }
        }
        if v == before {
            return v;
        }
    }
}

/// Repo-relative candidate locations of a path ref written in `source`.
pub(crate) fn ref_candidates(model: &SteeringModel, source: &Source, r: &Ref) -> Vec<PathBuf> {
    let value = strip_prefixes(&r.value);
    if value.is_empty() || Path::new(value).is_absolute() {
        return Vec::new();
    }
    let mut out = Vec::new();
    match r.qualifier {
        Some(Qualifier::SkillDir) => {
            if let Some(dir) = source.skill.as_deref().and_then(|s| skill_dir(model, s)) {
                out.push(dir.join(value));
            }
        }
        Some(_) => {}
        None => {
            out.push(PathBuf::from(value));
            if let Some(parent) = source.path.parent().filter(|p| !p.as_os_str().is_empty()) {
                out.push(parent.join(value));
            }
            // Inside a skill, a plain path may also be relative to the skill's folder.
            if let Some(dir) = source.skill.as_deref().and_then(|s| skill_dir(model, s)) {
                let p = dir.join(value);
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// Number of words (alphanumeric runs) in `text`.
pub(crate) fn word_count(text: &str) -> usize {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .count()
}

/// 1-based line of byte offset `at` within an item's text.
pub(crate) fn line_at(item: &Item, at: usize) -> u32 {
    item.lines.0 + item.text[..at.min(item.text.len())].matches('\n').count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn builtin_names_unique_and_described() {
        let rules = builtin();
        let names: HashSet<_> = rules.iter().map(|r| r.name()).collect();
        assert_eq!(names.len(), rules.len());
        assert_eq!(rules.len(), 23);
        assert!(!names.contains("conflict"), "removed: 0% precision on real repos");
        for r in &rules {
            assert!(!r.description().is_empty());
            match r.layer() {
                // Opinion rules are opt-in: `aptitude:suggested`, or by name only.
                Layer::Opinion => assert!(
                    r.presets() == SUGGESTED || r.presets() == NO_PRESET,
                    "{}",
                    r.name()
                ),
                // Facts and measurements: on by default, except the opt-in ones named here.
                _ if ["skill-mention", "rule-buried"].contains(&r.name()) => assert_eq!(r.presets(), NO_PRESET),
                _ => assert_eq!(r.presets(), FACTS, "{}", r.name()),
            }
        }
    }

    #[test]
    fn suggested_preset_membership() {
        let suggested: Vec<_> = builtin()
            .iter()
            .filter(|r| r.presets() == SUGGESTED)
            .map(|r| r.name())
            .collect();
        // `misplaced` and `prose-deny` found nothing real on 20 repos: by name only.
        assert!(!suggested.contains(&"misplaced"), "{suggested:?}");
        assert!(!suggested.contains(&"prose-deny"), "{suggested:?}");
        assert!(suggested.contains(&"filler"), "{suggested:?}");
    }

    #[test]
    fn strips_prefixes() {
        assert_eq!(strip_prefixes("$SKILL_DIR/scripts/x.sh"), "scripts/x.sh");
        assert_eq!(strip_prefixes("${CLAUDE_SKILL_DIR}/./a.md"), "a.md");
        assert_eq!(strip_prefixes("a/b"), "a/b");
    }
}
