//! `budget`: what steering costs in tokens, against user-set limits.

use serde::Deserialize;

use super::{items_of, params, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::{ItemKind, Load, Source, SourceKind};

const NAME: &str = "budget";

/// Reports only what goes over a limit the user configured, at `info` by default (raise it
/// with `rules: budget: warning`). With no limits set it reports nothing: cost is already
/// shown by `aptitude profile`, and how much steering is too much is the user's call. Limits
/// are the rule's params: `rules: budget: { always_loaded: 2000 }`.
pub struct Budget;

/// Parameters of [`Budget`] (`rules: budget:` in `.aptitude.yaml`). `None` = no limit.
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
        "Sources or totals over a token budget you configured"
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

        // With no limits set there is nothing to report: cost is a fact `aptitude profile`
        // already shows, and how much is too much is the user's call, not ours.
        let mut out = Vec::new();
        let over = |path: &std::path::Path, what: String, limit: u32| {
            ctx.diag(NAME, Layer::Threshold, path, 0, over_message(&what, limit))
        };
        if let (Some(limit), Some(first)) = (p.always_loaded, always.first()) {
            let total: u32 = always.iter().map(|s| s.tokens).sum();
            if total > limit {
                let mut d = over(
                    &first.path,
                    format!("always-loaded steering ~{total} tokens per session"),
                    limit,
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
                    format!("file ~{} tokens (per-file budget)", s.tokens),
                    limit,
                ));
            }
        }
        for s in &skills {
            if let Some(limit) = p.skill_body.filter(|l| body(s) > *l) {
                out.push(over(
                    &s.path,
                    format!("body ~{} tokens when invoked", body(s)),
                    limit,
                ));
            }
            if let Some(limit) = p.skill_listing.filter(|l| listing(s) > *l) {
                out.push(over(
                    &s.path,
                    format!("listing ~{} tokens per session", listing(s)),
                    limit,
                ));
            }
        }
        out
    }
}

/// `"<what>, over your budget of <limit> (...)"`: worded so a budget finding reads as the
/// user's own threshold, not a defect to fix.
fn over_message(what: &str, limit: u32) -> String {
    format!(
        "{what}, over your budget of {limit} (a threshold you set, not a defect — trim only if \
         the content isn't needed)"
    )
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
    fn no_limits_reports_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(run(&Budget, &model(dir.path()), "").is_empty());
    }

    #[test]
    fn over_limits_are_info_and_framed_as_the_users_threshold() {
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
                over_message("always-loaded steering ~2200 tokens per session", 2000),
                over_message("file ~1500 tokens (per-file budget)", 1000),
                over_message("body ~800 tokens when invoked", 500),
                over_message("listing ~40 tokens per session", 30),
            ]
        );
        assert_eq!(
            msgs[3],
            "listing ~40 tokens per session, over your budget of 30 (a threshold you set, not \
             a defect — trim only if the content isn't needed)"
        );
        assert!(d.iter().all(|d| d.severity == Severity::Info));
        assert_eq!(d[0].evidence.len(), 2);
    }

    #[test]
    fn severity_can_be_raised_by_config() {
        let dir = tempfile::tempdir().unwrap();
        let d = run_sev(&Budget, &model(dir.path()), "always_loaded: 100", Severity::Warning);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].severity, Severity::Warning);
    }

    #[test]
    fn under_limits_silent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(run(&Budget, &model(dir.path()), "always_loaded: 5000").is_empty());
    }
}
