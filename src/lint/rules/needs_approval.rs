//! `needs-approval`: a command in a fenced shell block of steering that Claude Code asks
//! approval for whatever the allow rules say, so an agent following the steering stops (or,
//! headless, is denied). The constructs and Claude Code's reason strings are in
//! [`crate::steering::shell::AskKind`] and `tests/fixtures/claude-2.1.332/FACTS.md` §8.

use std::path::Path;

use super::{is_md, read, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::shell::{self, Ask, AskKind, CLAUDE_VERSION};
use crate::steering::SourceKind;

const NAME: &str = "needs-approval";

/// Scans fenced `bash` / `sh` / `zsh` / `shell` / `console` / unlabeled blocks of CLAUDE.md,
/// `.claude/rules`, `SKILL.md` and a skill's other `.md` files (comments, heredoc bodies and
/// console output skipped). Reports, per command line: a variable set and then used (in the
/// line or a later line of the block), two `cd`s, `cd` with a file write or an output
/// redirect, process substitution. A `"$SKILL_DIR"` placeholder that nothing assigns is not
/// reported.
pub struct NeedsApproval;

impl Rule for NeedsApproval {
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
        "A command in a fenced shell block that Claude Code always asks approval for, whatever the allow rules"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let mut out = Vec::new();
        for src in &ctx.model.sources {
            let scanned = matches!(
                src.kind,
                SourceKind::ClaudeMd | SourceKind::ClaudeRules | SourceKind::Skill | SourceKind::SkillFile
            );
            if !scanned || !is_md(src) {
                continue;
            }
            let Some(text) = read(ctx, &src.path) else { continue };
            let lines: Vec<&str> = text.lines().collect();
            // Variables set in one fenced block are one finding: (block, first line, asks).
            let block_of: std::collections::HashMap<usize, usize> =
                shell::fenced_lines(&text).into_iter().map(|l| (l.line, l.block)).collect();
            let mut groups: Vec<(Option<usize>, usize, Vec<Ask>)> = Vec::new();
            for (line, ask) in shell::doc_asks(&text) {
                let block = block_of.get(&line).copied();
                let open = groups.iter_mut().find(|g| {
                    ask.kind == AskKind::AssignedVariable && g.0 == block && g.2[0].kind == AskKind::AssignedVariable
                });
                match open {
                    Some(g) if !g.2.iter().any(|a| a.subject == ask.subject) => g.2.push(ask),
                    Some(_) => {}
                    None => groups.push((block, line, vec![ask])),
                }
            }
            for (_, line, asks) in groups {
                let text = lines.get(line - 1).copied().unwrap_or("");
                let mut d = diag(ctx, &src.path, line, &asks, text);
                d.item_id = ctx.model.item_at(&src.path, line as u32).map(|i| i.id.clone());
                out.push(d);
            }
        }
        out
    }
}

/// One finding for `asks` (several only for variables set in the same block).
fn diag(ctx: &Ctx, path: &Path, line: usize, asks: &[Ask], text: &str) -> Diagnostic {
    let ask = &asks[0];
    let what = match ask.kind {
        AskKind::AssignedVariable => {
            let mut names = format!("`{}`", ask.subject);
            match asks.len() {
                1 => {}
                2 => names.push_str(&format!(" and `{}`", asks[1].subject)),
                n => names.push_str(&format!(", `{}` and {} more", asks[1].subject, n - 2)),
            }
            match ask.used_on.first() {
                Some(u) => format!("sets {names} (used on line {u})"),
                None => format!("sets {names}"),
            }
        }
        AskKind::MultiCd => format!("{} `cd`s in one command", ask.subject),
        AskKind::CdCompoundWrite => format!("`cd` and `{}` in one command", ask.subject),
        AskKind::CdCompoundRedirect => format!("`cd` and a redirect to `{}` in one command", ask.subject),
        AskKind::ProcessSubstitution => format!("process substitution `{}`", ask.subject),
    };
    let mut d = ctx.diag(
        NAME,
        Layer::Fact,
        path,
        line as u32,
        format!(
            "{what}; Claude Code asks: \"{}\" ({}, claude {CLAUDE_VERSION})",
            ask.kind.reason(),
            ask.kind.code()
        ),
    );
    let shown: String = text.trim().chars().take(120).collect();
    d.evidence.push(format!("command: {shown}"));
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::rules::testutil::{run, ModelBuilder};

    #[test]
    fn reports_always_ask_kinds_not_placeholders() {
        let d = tempfile::tempdir().unwrap();
        let skill = d.path().join("skills/cal");
        std::fs::create_dir_all(skill.join("references")).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "# Cal\n\n```bash\n# SKILL_DIR=/x; python3 \"$SKILL_DIR\"/a.py\npython3 \"$SKILL_DIR\"/scripts/terminus.py --tz UTC\nSKILL_DIR=/abs/path; python3 \"$SKILL_DIR\"/scripts/terminus.py\n```\n",
        )
        .unwrap();
        std::fs::write(
            skill.join("references/more.md"),
            "```sh\ncd /tmp && mkdir -p t && cd t\ncat > x <<'EOF'\nA=1; echo $A\nEOF\ndiff <(sort a) b\n```\n\n```python\nA=1; print(f\"{A}\")\n```\n",
        )
        .unwrap();
        std::fs::write(d.path().join("CLAUDE.md"), "```\nD=$(mktemp -d)\ncd \"$D\" && ls > files.txt\n```\n\n```bash\nA=1\nB=2\nC=3\necho $A $B $C\n```\n").unwrap();
        let model = ModelBuilder::new(d.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .skill("skills/cal")
            .skill_file("skills/cal", "references/more.md")
            .build();
        let diags = run(&NeedsApproval, &model, "");
        let got: Vec<(String, u32, &str)> =
            diags.iter().map(|d| (d.path.to_string_lossy().into_owned(), d.line, d.message.as_str())).collect();
        let at = |p: &str, l: u32| got.iter().filter(|g| g.0 == p && g.1 == l).map(|g| g.2).collect::<Vec<_>>();
        assert_eq!(
            at("skills/cal/SKILL.md", 6),
            [format!(
                "sets `SKILL_DIR`; Claude Code asks: \"A variable set in this command can't be checked before it runs\" (assigned-variable, claude {CLAUDE_VERSION})"
            )]
        );
        let more = "skills/cal/references/more.md";
        assert_eq!(at(more, 2).len(), 2, "{got:?}"); // multi-cd + cd with mkdir
        assert!(at(more, 2)[0].starts_with("2 `cd`s in one command; Claude Code asks: \"Multiple directory changes"));
        assert!(at(more, 2)[1].starts_with("`cd` and `mkdir` in one command"));
        assert!(at(more, 6)[0].starts_with("process substitution `<(`"));
        assert!(at("CLAUDE.md", 2)[0].starts_with("sets `D` (used on line 3)"), "{got:?}");
        assert!(at("CLAUDE.md", 3)[0].starts_with("`cd` and a redirect to `files.txt`"), "{got:?}");
        // Variables set in one block: one finding.
        assert!(at("CLAUDE.md", 7)[0].starts_with("sets `A`, `B` and 1 more (used on line 10)"), "{got:?}");
        // Placeholder (line 5), comment (4), heredoc body, python block: nothing.
        assert_eq!(got.len(), 7, "{got:?}");
        assert!(diags.iter().all(|d| d.severity == Severity::Warning && d.layer == Layer::Fact));
        assert!(diags[0].evidence[0].starts_with("command: "));
    }
}
