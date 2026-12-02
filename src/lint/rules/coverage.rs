//! `coverage`: a steering file that no aptitude test lists in its `context:`.

use super::FACTS;
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::SourceKind;

const NAME: &str = "coverage";

/// One finding per CLAUDE.md, `.claude/rules` file or `SKILL.md` that no test covers.
/// Reports nothing when coverage was not computed (`ctx.coverage` is `None`) or when no test
/// in the repo covers any steering (a repo without aptitude tests). Coverage is per
/// file, so the finding points at `aptitude run --without` to check individual items.
pub struct CoverageRule;

impl Rule for CoverageRule {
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
        "A steering file that no aptitude test covers through its context: paths"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        // No tests in the repo cover anything: "uncovered" would be true of every file and
        // tell the user nothing.
        let Some(cov) = ctx.coverage.filter(|c| c.has_tests()) else {
            return Vec::new();
        };
        ctx.model
            .sources
            .iter()
            .filter(|s| {
                matches!(
                    s.kind,
                    SourceKind::ClaudeMd | SourceKind::ClaudeRules | SourceKind::Skill
                )
            })
            .filter(|s| cov.covers(&s.path).is_empty())
            .map(|s| {
                ctx.diag(
                    NAME,
                    Layer::Fact,
                    &s.path,
                    1,
                    format!(
                        "no aptitude test covers this file (coverage is per file); check an item \
                         with `aptitude run --without {}:<line>`",
                        s.path.display()
                    ),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::steering::{Coverage, TestRef};

    #[test]
    fn reports_uncovered_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .source(".claude/rules/db.md", SourceKind::ClaudeRules)
            .skill("skills/s")
            .skill_file("skills/s", "references/a.md")
            .source(".claude/settings.json", SourceKind::Settings)
            .build();
        let mut cov = Coverage::default();
        cov.by_source.insert(
            "CLAUDE.md".into(),
            vec![TestRef {
                test_path: "t.aptitude.yaml".into(),
                name: "t".into(),
            }],
        );
        let d = run_cov(&CoverageRule, &m, "", Some(&cov));
        let paths: Vec<_> = d
            .iter()
            .map(|d| d.path.to_string_lossy().to_string())
            .collect();
        assert_eq!(paths, vec![".claude/rules/db.md", "skills/s/SKILL.md"]);
        assert_eq!(d[0].line, 1);
        assert!(d[0]
            .message
            .contains("aptitude run --without .claude/rules/db.md:<line>"));
    }

    #[test]
    fn no_coverage_no_findings() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .build();
        assert!(run(&CoverageRule, &m, "").is_empty());
    }

    #[test]
    fn no_tests_in_repo_no_findings() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .skill("skills/s")
            .build();
        let empty = Coverage::default();
        assert!(run_cov(&CoverageRule, &m, "", Some(&empty)).is_empty());
    }
}
