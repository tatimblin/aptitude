//! The trigger report: rates, misbehaving prompts, text rendering and lint diagnostics.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::lint::diagnostic::{Diagnostic, Layer, Severity};

/// Rule name of trigger diagnostics.
pub const RULE: &str = "skill-trigger";
/// Origin of trigger diagnostics.
pub const ORIGIN: &str = "aptitude trigger";
/// Warn when the should-trigger rate is below this.
pub const MIN_SHOULD_RATE: f64 = 0.8;
/// Warn when the should-not-trigger rate is above this.
pub const MAX_SHOULD_NOT_RATE: f64 = 0.2;

/// Whether a prompt should or should not trigger the skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptKind {
    /// Should trigger.
    Should,
    /// Should not trigger.
    ShouldNot,
}

/// `triggered` out of `runs` completed runs (runs that errored are not counted).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rate {
    /// Runs in which the skill was invoked.
    pub triggered: u32,
    /// Completed runs.
    pub runs: u32,
}

impl Rate {
    /// `triggered / runs`, or `None` with no completed runs.
    pub fn rate(&self) -> Option<f64> {
        (self.runs > 0).then(|| self.triggered as f64 / self.runs as f64)
    }

    fn add(&mut self, other: Rate) {
        self.triggered += other.triggered;
        self.runs += other.runs;
    }
}

impl std::fmt::Display for Rate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.rate() {
            Some(r) => write!(f, "{}/{} ({}%)", self.triggered, self.runs, (r * 100.0).round()),
            None => write!(f, "0/0 (n/a)"),
        }
    }
}

/// Results for one prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptReport {
    /// Should or should not trigger.
    pub kind: PromptKind,
    /// The prompt text.
    pub prompt: String,
    /// Trigger count over completed runs.
    pub rate: Rate,
    /// Runs that failed to execute (not counted in `rate`).
    pub errors: u32,
    /// First error message, if any run failed.
    pub error: Option<String>,
    /// Other skills invoked, with the number of runs each appeared in.
    pub competitors: BTreeMap<String, u32>,
    /// Of the runs above, how many were confirmation reruns (the prompt disagreed with its
    /// expectation in the first pass).
    #[serde(default)]
    pub confirm_runs: u32,
}

impl PromptReport {
    /// The prompt did not behave: a should prompt that sometimes did not trigger, or a
    /// should-not prompt that sometimes did.
    pub fn misbehaved(&self) -> bool {
        match self.kind {
            PromptKind::Should => self.rate.triggered < self.rate.runs,
            PromptKind::ShouldNot => self.rate.triggered > 0,
        }
    }

    /// The prompt misbehaved in the majority of its completed runs (first pass plus
    /// confirmation runs): a miss that is not noise.
    pub fn confirmed_miss(&self) -> bool {
        let bad = match self.kind {
            PromptKind::Should => self.rate.runs - self.rate.triggered,
            PromptKind::ShouldNot => self.rate.triggered,
        };
        bad * 2 > self.rate.runs
    }
}

/// Results for one skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillReport {
    /// Skill name.
    pub name: String,
    /// Repo-relative path of its SKILL.md.
    pub skill_md: PathBuf,
    /// 1-based line of `description:` (0 if missing).
    pub description_line: u32,
    /// Aggregate over should prompts.
    pub should: Rate,
    /// Aggregate over should-not prompts.
    pub should_not: Rate,
    /// Per-prompt results, should prompts first, in file order.
    pub prompts: Vec<PromptReport>,
    /// Tokens used by this skill's runs.
    pub tokens: u64,
    /// Skill names seen in `skill_listing` attachments across runs.
    pub listed: Vec<String>,
    /// Which of `listed` are Claude Code built-ins.
    pub builtins_listed: Vec<String>,
    /// Runs that hit `--max-turns` (a normal stop).
    pub max_turns_reached: u32,
}

impl SkillReport {
    /// Whether the skill itself appeared in a skill listing (it was installed correctly).
    pub fn was_listed(&self) -> bool {
        self.listed.iter().any(|n| super::detect::skill_matches(n, &self.name))
    }

    /// Prompts of `kind` that misbehaved in the majority of their runs.
    pub fn confirmed_misses(&self, kind: PromptKind) -> usize {
        self.prompts.iter().filter(|p| p.kind == kind && p.confirmed_miss()).count()
    }

    /// Runs that failed to execute.
    pub fn errors(&self) -> u32 {
        self.prompts.iter().map(|p| p.errors).sum()
    }

    pub(crate) fn recompute_totals(&mut self) {
        let (mut s, mut n) = (Rate::default(), Rate::default());
        for p in &self.prompts {
            match p.kind {
                PromptKind::Should => s.add(p.rate),
                PromptKind::ShouldNot => n.add(p.rate),
            }
        }
        self.should = s;
        self.should_not = n;
    }
}

/// The result of `aptitude trigger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerReport {
    /// Runs per prompt.
    pub runs_per_prompt: u32,
    /// Confirmation reruns per disagreeing prompt (0 = disabled).
    #[serde(default)]
    pub confirm_runs: u32,
    /// Disagreeing prompts not rerun because of the spend cap.
    #[serde(default)]
    pub confirm_skipped: u32,
    /// Model used, if overridden.
    pub model: Option<String>,
    /// Whether sibling skills were installed alongside.
    pub with_siblings: bool,
    /// Per-skill results.
    pub skills: Vec<SkillReport>,
    /// Total tokens across all runs.
    pub tokens: u64,
}

/// Lint diagnostics for a report: a warning per skill whose should rate is below
/// [`MIN_SHOULD_RATE`] or whose should-not rate is above [`MAX_SHOULD_NOT_RATE`].
pub fn to_diagnostics(report: &TriggerReport) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for s in &report.skills {
        let diag = |message: String, kind: PromptKind| {
            let mut evidence: Vec<String> = s
                .prompts
                .iter()
                .filter(|p| p.kind == kind && p.misbehaved())
                .map(|p| format!("{}  {:?}{}", p.rate, p.prompt, competitors_suffix(p)))
                .collect();
            if !s.was_listed() {
                evidence.push(format!("`{}` never appeared in the skill listing", s.name));
            }
            Diagnostic {
                rule: RULE.to_string(),
                severity: Severity::Warning,
                layer: Layer::Threshold,
                origin: ORIGIN.to_string(),
                path: s.skill_md.clone(),
                line: s.description_line,
                item_id: None,
                message,
                evidence,
                fixes: Vec::new(),
            }
        };
        if let Some(r) = s.should.rate() {
            if r < MIN_SHOULD_RATE {
                out.push(diag(
                    format!(
                        "`{}` triggered on {} of should-trigger runs (below {:.0}%)",
                        s.name,
                        s.should,
                        MIN_SHOULD_RATE * 100.0
                    ),
                    PromptKind::Should,
                ));
            }
        }
        if let Some(r) = s.should_not.rate() {
            if r > MAX_SHOULD_NOT_RATE {
                out.push(diag(
                    format!(
                        "`{}` triggered on {} of should-not-trigger runs (above {:.0}%)",
                        s.name,
                        s.should_not,
                        MAX_SHOULD_NOT_RATE * 100.0
                    ),
                    PromptKind::ShouldNot,
                ));
            }
        }
    }
    out
}

fn competitors_suffix(p: &PromptReport) -> String {
    if p.competitors.is_empty() {
        return String::new();
    }
    let list: Vec<String> = p.competitors.iter().map(|(n, c)| format!("{n} ×{c}")).collect();
    format!("  (invoked instead: {})", list.join(", "))
}

/// ` (2 confirmed misses)`, or nothing for none.
fn confirmed_suffix(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => " (1 confirmed miss)".to_string(),
        n => format!(" ({n} confirmed misses)"),
    }
}

/// Group digits: 1234567 -> "1,234,567".
fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Render the report as text.
pub fn render_text(report: &TriggerReport) -> String {
    let mut o = String::new();
    for s in &report.skills {
        let _ = writeln!(o, "{}  ({})", s.name, s.skill_md.display());
        let _ = writeln!(o, "  should trigger: {}{}", s.should, confirmed_suffix(s.confirmed_misses(PromptKind::Should)));
        let _ = writeln!(o, "  should not:     {}{}", s.should_not, confirmed_suffix(s.confirmed_misses(PromptKind::ShouldNot)));
        let bad: Vec<&PromptReport> = s.prompts.iter().filter(|p| p.misbehaved()).collect();
        if !bad.is_empty() {
            let _ = writeln!(o, "  misbehaving prompts:");
            for p in bad {
                let label = match p.kind {
                    PromptKind::Should => "should    ",
                    PromptKind::ShouldNot => "should not",
                };
                let tag = match (p.confirmed_miss(), p.confirm_runs) {
                    (true, _) => "  [confirmed miss]",
                    (false, n) if n > 0 => "  [not confirmed]",
                    _ => "",
                };
                let _ = writeln!(o, "    {label}  {}  {:?}{}{tag}", p.rate, p.prompt, competitors_suffix(p));
            }
        }
        if !s.was_listed() && s.prompts.iter().any(|p| p.rate.runs > 0) {
            let _ = writeln!(o, "  note: `{}` never appeared in the skill listing", s.name);
        }
        let errors = s.errors();
        if errors > 0 {
            let first = s.prompts.iter().find_map(|p| p.error.as_deref()).unwrap_or("");
            let _ = writeln!(o, "  errors: {errors} run(s) failed, e.g. {first}");
        }
        let _ = writeln!(o, "  tokens: {}", thousands(s.tokens));
        let _ = writeln!(o);
    }
    if report.confirm_skipped > 0 {
        let _ = writeln!(
            o,
            "note: {} prompt(s) were not rerun to confirm a miss: the spend cap was reached",
            report.confirm_skipped
        );
    }
    let _ = writeln!(o, "total tokens: {}", thousands(report.tokens));
    for d in to_diagnostics(report) {
        let _ = writeln!(o, "warning: {}:{}  {}", d.path.display(), d.line, d.message);
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(kind: PromptKind, triggered: u32, runs: u32) -> PromptReport {
        PromptReport {
            kind,
            prompt: format!("{kind:?} {triggered}/{runs}"),
            rate: Rate { triggered, runs },
            errors: 0,
            error: None,
            competitors: BTreeMap::new(),
            confirm_runs: 0,
        }
    }

    fn skill(prompts: Vec<PromptReport>) -> SkillReport {
        let mut s = SkillReport {
            name: "greeter".into(),
            skill_md: ".claude/skills/greeter/SKILL.md".into(),
            description_line: 3,
            should: Rate::default(),
            should_not: Rate::default(),
            prompts,
            tokens: 1234567,
            listed: vec!["greeter".into()],
            builtins_listed: vec![],
            max_turns_reached: 0,
        };
        s.recompute_totals();
        s
    }

    fn report(s: SkillReport) -> TriggerReport {
        TriggerReport {
            runs_per_prompt: 3,
            confirm_runs: 2,
            confirm_skipped: 0,
            model: None,
            with_siblings: false,
            tokens: s.tokens,
            skills: vec![s],
        }
    }

    #[test]
    fn rate_math_and_display() {
        assert_eq!(Rate { triggered: 21, runs: 24 }.to_string(), "21/24 (88%)");
        assert_eq!(Rate { triggered: 2, runs: 24 }.to_string(), "2/24 (8%)");
        assert_eq!(Rate::default().rate(), None);
        let s = skill(vec![
            prompt(PromptKind::Should, 3, 3),
            prompt(PromptKind::Should, 1, 3),
            prompt(PromptKind::ShouldNot, 0, 3),
            prompt(PromptKind::ShouldNot, 1, 2),
        ]);
        assert_eq!(s.should, Rate { triggered: 4, runs: 6 });
        assert_eq!(s.should_not, Rate { triggered: 1, runs: 5 });
        let bad: Vec<_> = s.prompts.iter().filter(|p| p.misbehaved()).map(|p| p.rate).collect();
        assert_eq!(bad, vec![Rate { triggered: 1, runs: 3 }, Rate { triggered: 1, runs: 2 }]);
    }

    #[test]
    fn diagnostics_thresholds() {
        // 4/5 = 80% should (ok), 1/5 = 20% should-not (ok).
        let ok = skill(vec![prompt(PromptKind::Should, 4, 5), prompt(PromptKind::ShouldNot, 1, 5)]);
        assert!(to_diagnostics(&report(ok)).is_empty());

        let mut bad = skill(vec![prompt(PromptKind::Should, 3, 5), prompt(PromptKind::ShouldNot, 2, 5)]);
        bad.prompts[0].competitors.insert("other".into(), 2);
        let d = to_diagnostics(&report(bad));
        assert_eq!(d.len(), 2);
        assert!(d.iter().all(|d| d.rule == RULE
            && d.layer == Layer::Threshold
            && d.severity == Severity::Warning
            && d.origin == ORIGIN
            && d.line == 3
            && d.path == std::path::Path::new(".claude/skills/greeter/SKILL.md")));
        assert!(d[0].evidence[0].contains("other ×2"), "{:?}", d[0].evidence);
    }

    #[test]
    fn renders_text() {
        let mut s = skill(vec![prompt(PromptKind::Should, 2, 3), prompt(PromptKind::ShouldNot, 0, 3)]);
        s.prompts[0].competitors.insert("rival".into(), 1);
        let text = render_text(&report(s));
        assert!(text.contains("should trigger: 2/3 (67%)"), "{text}");
        assert!(text.contains("should not:     0/3 (0%)"));
        assert!(text.contains("invoked instead: rival ×1"));
        assert!(text.contains("tokens: 1,234,567"));
        assert!(text.contains("warning: .claude/skills/greeter/SKILL.md:3"));
        assert!(!text.contains("confirmed"), "{text}");
    }

    #[test]
    fn renders_confirmed_misses() {
        let mut s = skill(vec![
            prompt(PromptKind::Should, 1, 3),
            prompt(PromptKind::Should, 4, 5),
            prompt(PromptKind::ShouldNot, 3, 5),
        ]);
        s.prompts[1].confirm_runs = 2;
        s.prompts[2].confirm_runs = 2;
        assert!(s.prompts[0].confirmed_miss() && !s.prompts[1].confirmed_miss());
        let mut r = report(s);
        r.confirm_skipped = 1;
        let text = render_text(&r);
        assert!(text.contains("should trigger: 5/8 (63%) (1 confirmed miss)"), "{text}");
        assert!(text.contains("should not:     3/5 (60%) (1 confirmed miss)"), "{text}");
        assert!(text.contains("[not confirmed]") && text.contains("[confirmed miss]"), "{text}");
        assert!(text.contains("1 prompt(s) were not rerun"), "{text}");
        // Exactly half is not a majority.
        assert!(!prompt(PromptKind::Should, 1, 2).confirmed_miss());
    }
}
