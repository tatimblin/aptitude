//! `overlong`: a SKILL.md or root CLAUDE.md longer than a line limit.

use std::path::Path;

use serde::Deserialize;

use super::{params, read, SUGGESTED};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::SourceKind;

const NAME: &str = "overlong";

/// Counts lines on disk of every `SKILL.md` (limit `skill_lines`, default 500) and of the
/// root `CLAUDE.md` (limit `root_lines`, default 200). The finding points at the first line
/// over the limit.
pub struct Overlong;

/// Parameters of [`Overlong`].
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct OverlongParams {
    /// Max lines of a SKILL.md. Default 500.
    pub skill_lines: u32,
    /// Max lines of the root CLAUDE.md. Default 200.
    pub root_lines: u32,
}

impl Default for OverlongParams {
    fn default() -> Self {
        Self {
            skill_lines: 500,
            root_lines: 200,
        }
    }
}

impl Rule for Overlong {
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
        "A SKILL.md or root CLAUDE.md over a line limit"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: OverlongParams = match params(ctx, NAME, Layer::Opinion) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let mut out = Vec::new();
        for s in &ctx.model.sources {
            let limit = match s.kind {
                SourceKind::Skill => p.skill_lines,
                SourceKind::ClaudeMd if s.path == Path::new("CLAUDE.md") => p.root_lines,
                _ => continue,
            };
            let Some(text) = read(ctx, &s.path) else {
                continue;
            };
            let n = text.lines().count() as u32;
            if n > limit {
                out.push(ctx.diag(
                    NAME,
                    Layer::Opinion,
                    &s.path,
                    limit + 1,
                    format!("{n} lines (limit {limit})"),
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

    #[test]
    fn over_and_under_limits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "CLAUDE.md", &"x\n".repeat(201));
        write(root, "db/CLAUDE.md", &"x\n".repeat(900));
        write(root, "skills/a/SKILL.md", &"x\n".repeat(500));
        write(root, "skills/b/SKILL.md", &"x\n".repeat(501));
        let m = ModelBuilder::new(root)
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .source("db/CLAUDE.md", SourceKind::ClaudeMd)
            .skill("skills/a")
            .skill("skills/b")
            .build();
        let d = run(&Overlong, &m, "");
        let got: Vec<_> = d
            .iter()
            .map(|d| (d.path.to_string_lossy().to_string(), d.line))
            .collect();
        assert_eq!(
            got,
            vec![("CLAUDE.md".into(), 201), ("skills/b/SKILL.md".into(), 501)]
        );
        assert_eq!(d[0].message, "201 lines (limit 200)");
        assert!(run(&Overlong, &m, "root_lines: 300\nskill_lines: 600").is_empty());
    }
}
