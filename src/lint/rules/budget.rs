//! `budget`: what steering costs in tokens, against user-set limits.

use serde::Deserialize;

use super::{at_least, items_of, params, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::{ItemKind, Load, Source, SourceKind};

const NAME: &str = "budget";

/// With no limits set, reports the cost of each always-loaded source and each skill (at the
/// rule severity, `info` by default). With any limit set, reports only what goes over a limit,
/// at `warning` or higher. Limits mirror `.aptitude.yaml`'s `budget:` block.
pub struct Budget;

/// Parameters of [`Budget`] (the engine mirrors `LintConfig.budget` here). `None` = no limit.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BudgetParams {
    /// Max total tokens of all always-loaded steering.
    pub always_loaded: Option<u32>,
    /// Max tokens of any single source.
    pub per_file: Option<u32>,
    /// Max tokens of a skill's SKILL.md body (without frontmatter).
    pub skill_body: Option<u32>,
    /// Max tokens of a skill's listing entry.
    pub skill_listing: Option<u32>,
}

impl Rule for Budget {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Threshold
    }
    fn default_severity(&self) -> Severity {
        Severity::Info
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "Token cost of steering, and sources or totals over a configured budget"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: BudgetParams = match params(ctx, NAME, Layer::Threshold) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let model = ctx.model;
        let always: Vec<&Source> = model
            .sources
            .iter()
            .filter(|s| s.load == Load::Always)
            .collect();
        let skills: Vec<&Source> = model
            .sources
            .iter()
            .filter(|s| s.kind == SourceKind::Skill)
            .collect();
        let body = |s: &Source| {
            let fm: u32 = items_of(model, &s.path)
                .filter(|i| i.kind == ItemKind::Frontmatter)
                .map(|i| i.tokens)
                .sum();
            s.tokens.saturating_sub(fm)
        };
        let listing = |s: &Source| match s.load {
            Load::OnInvoke { listed_tokens } => listed_tokens,
            _ => 0,
        };

        let mut out = Vec::new();
        let none_set = p.always_loaded.is_none()
            && p.per_file.is_none()
            && p.skill_body.is_none()
            && p.skill_listing.is_none();
        if none_set {
            for s in &always {
                out.push(ctx.diag(
                    NAME,
                    Layer::Threshold,
                    &s.path,
                    0,
                    format!("costs ~{} tokens per session (always loaded)", s.tokens),
                ));
            }
            for s in &skills {
                out.push(ctx.diag(
                    NAME,
                    Layer::Threshold,
                    &s.path,
                    0,
                    format!(
                        "listing ~{} tokens; body ~{} tokens when invoked",
                        listing(s),
                        body(s)
                    ),
                ));
            }
            return out;
        }

        let over = |path: &std::path::Path, msg: String| {
            let mut d = ctx.diag(NAME, Layer::Threshold, path, 0, msg);
            d.severity = at_least(d.severity, Severity::Warning);
            d
        };
        if let (Some(limit), Some(first)) = (p.always_loaded, always.first()) {
            let total: u32 = always.iter().map(|s| s.tokens).sum();
            if total > limit {
                let mut d = over(
                    &first.path,
                    format!(
                        "always-loaded steering costs ~{total} tokens per session (limit {limit})"
                    ),
                );
                d.evidence = always
                    .iter()
                    .map(|s| format!("{}: ~{} tokens", s.path.display(), s.tokens))
                    .collect();
                out.push(d);
            }
        }
        if let Some(limit) = p.per_file {
            for s in model.sources.iter().filter(|s| s.tokens > limit) {
                out.push(over(
                    &s.path,
                    format!("costs ~{} tokens (per-file limit {limit})", s.tokens),
                ));
            }
        }
        for s in &skills {
            if let Some(limit) = p.skill_body.filter(|l| body(s) > *l) {
                out.push(over(
                    &s.path,
                    format!("body ~{} tokens when invoked (limit {limit})", body(s)),
                ));
            }
            if let Some(limit) = p.skill_listing.filter(|l| listing(s) > *l) {
                out.push(over(
                    &s.path,
                    format!(
                        "listing ~{} tokens in every session (limit {limit})",
                        listing(s)
                    ),
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    fn model(root: &std::path::Path) -> crate::steering::SteeringModel {
        ModelBuilder::new(root)
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .tokens(1500)
            .source(".claude/rules/a.md", SourceKind::ClaudeRules)
            .tokens(700)
            .source("db/CLAUDE.md", SourceKind::ClaudeMd)
            .load(Load::OnRead { dir: "db".into() })
            .tokens(300)
            .skill("skills/s")
            .load(Load::OnInvoke { listed_tokens: 40 })
            .tokens(900)
            .item(ItemKind::Frontmatter, 1, &"x".repeat(400))
            .build()
    }

    #[test]
    fn no_limits_reports_costs_as_info() {
        let dir = tempfile::tempdir().unwrap();
        let d = run(&Budget, &model(dir.path()), "");
        let msgs: Vec<_> = d.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            msgs,
            vec![
                "costs ~1500 tokens per session (always loaded)",
                "costs ~700 tokens per session (always loaded)",
                "listing ~40 tokens; body ~800 tokens when invoked",
            ]
        );
        assert!(d.iter().all(|d| d.severity == Severity::Info));
    }

    #[test]
    fn over_limits_warn() {
        let dir = tempfile::tempdir().unwrap();
        let m = model(dir.path());
        let d = run(
            &Budget,
            &m,
            "always_loaded: 2000\nper_file: 1000\nskill_body: 500\nskill_listing: 30",
        );
        let msgs: Vec<_> = d.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            msgs,
            vec![
                "always-loaded steering costs ~2200 tokens per session (limit 2000)",
                "costs ~1500 tokens (per-file limit 1000)",
                "body ~800 tokens when invoked (limit 500)",
                "listing ~40 tokens in every session (limit 30)",
            ]
        );
        assert!(d.iter().all(|d| d.severity == Severity::Warning));
        assert_eq!(d[0].evidence.len(), 2);
    }

    #[test]
    fn under_limits_silent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(run(&Budget, &model(dir.path()), "always_loaded: 5000").is_empty());
    }
}
