//! Built-in lint rules. Each rule lives in its own module and implements the same public
//! [`Rule`] trait that user rules use. See `docs/design/steering-lint.md` section 6.1.

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;

use super::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::{Item, Qualifier, Ref, Source, SourceKind, SteeringModel};

mod budget;
mod coverage;
mod duplicate;
mod filler;
mod misplaced;
mod orphan_file;
mod overlong;
mod prose_deny;
mod skill_frontmatter;
mod skill_repo_path;
mod stale_ref;

#[cfg(test)]
pub(crate) mod testutil;

pub use budget::Budget;
pub use coverage::CoverageRule;
pub use duplicate::Duplicate;
pub use filler::Filler;
pub use misplaced::Misplaced;
pub use orphan_file::OrphanFile;
pub use overlong::Overlong;
pub use prose_deny::ProseDeny;
pub use skill_frontmatter::SkillFrontmatter;
pub use skill_repo_path::SkillRepoPath;
pub use stale_ref::StaleRef;

/// Preset enabling the fact and threshold rules (on by default).
pub const FACTS: &[&str] = &["aptitude:facts"];
/// Opt-in preset enabling the opinion rules.
pub const SUGGESTED: &[&str] = &["aptitude:suggested"];

/// Every built-in rule.
pub fn builtin() -> Vec<Box<dyn Rule>> {
    vec![
        Box::new(StaleRef),
        Box::new(OrphanFile),
        Box::new(SkillFrontmatter),
        Box::new(SkillRepoPath),
        Box::new(CoverageRule),
        Box::new(Duplicate),
        Box::new(Budget),
        Box::new(Misplaced),
        Box::new(ProseDeny),
        Box::new(Overlong),
        Box::new(Filler),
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

/// Read a repo-relative file from disk; `None` if unreadable.
pub(crate) fn read(ctx: &Ctx, path: &Path) -> Option<String> {
    std::fs::read_to_string(ctx.root.join(path)).ok()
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

/// `a` raised to at least `b`.
pub(crate) fn at_least(a: Severity, b: Severity) -> Severity {
    a.max(b)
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
        assert_eq!(rules.len(), 11);
        for r in &rules {
            assert!(!r.description().is_empty());
            assert_eq!(r.presets().len(), 1);
            match r.layer() {
                Layer::Opinion => assert_eq!(r.presets(), SUGGESTED, "{}", r.name()),
                _ => assert_eq!(r.presets(), FACTS, "{}", r.name()),
            }
        }
    }

    #[test]
    fn strips_prefixes() {
        assert_eq!(strip_prefixes("$SKILL_DIR/scripts/x.sh"), "scripts/x.sh");
        assert_eq!(strip_prefixes("${CLAUDE_SKILL_DIR}/./a.md"), "a.md");
        assert_eq!(strip_prefixes("a/b"), "a/b");
    }
}
