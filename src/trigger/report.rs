//! The trigger report: rates, misbehaving prompts, threshold breaches and text rendering.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::ledger::Usage;

/// `trigger.min_should` / `trigger.max_should_not`: the rates a skill must stay within.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Thresholds {
    /// A should-trigger rate below this is a breach.
    pub min_should: f64,
    /// A should-not-trigger rate above this is a breach.
    pub max_should_not: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self { min_should: 0.8, max_should_not: 0.2 }
    }
}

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
    /// Raw tokens (all kinds summed) of this skill's new runs; reused runs cost nothing.
    pub tokens: u64,
    /// Token usage of this skill's new runs, by kind.
    #[serde(default)]
    pub usage: Usage,
    /// The model id of the new runs (from their session logs): `usage` is priced at it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Runs taken from the ledger instead of run (unchanged prompts).
    #[serde(default)]
    pub reused: u32,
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

    /// Runs made this time: completed and failed runs minus reused ones.
    pub fn new_runs(&self) -> u32 {
        (self.should.runs + self.should_not.runs + self.errors()).saturating_sub(self.reused)
    }

    /// The thresholds this skill's rates are outside of, as sentences.
    pub fn breaches(&self, t: &Thresholds) -> Vec<String> {
        let mut out = Vec::new();
        if self.should.rate().is_some_and(|r| r < t.min_should) {
            out.push(format!("should rate {} is below trigger.min_should {}", self.should, t.min_should));
        }
        if self.should_not.rate().is_some_and(|r| r > t.max_should_not) {
            out.push(format!("should-not rate {} is above trigger.max_should_not {}", self.should_not, t.max_should_not));
        }
        out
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

/// The result of running trigger files.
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
    /// Raw tokens (all kinds summed) across all new runs.
    pub tokens: u64,
    /// Token usage across all new runs, by kind.
    #[serde(default)]
    pub usage: Usage,
    /// The model id of the new runs: `usage` is priced at it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Runs taken from the ledger instead of run.
    #[serde(default)]
    pub reused: u32,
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

/// `tokens: <weighted at the model, and split>`, the reused runs, and the per-run average.
fn tokens_line(usage: &Usage, model_id: Option<&str>, new_runs: u32, reused: u32) -> String {
    let mut s = format!("tokens: {}", usage.describe(model_id));
    if new_runs > 0 {
        let per_run = usage.weighted(model_id) / new_runs as u64;
        s.push_str(&format!("; {}/run over {new_runs} new run(s)", crate::ledger::thousands(per_run)));
    }
    if reused > 0 {
        s.push_str(&format!("; {reused} run(s) reused from the ledger"));
    }
    s
}

/// Render the report as text, with each skill's breaches of `thresholds`.
pub fn render_text(report: &TriggerReport, thresholds: &Thresholds) -> String {
    let mut o = String::new();
    for s in &report.skills {
        let breaches = s.breaches(thresholds);
        let status = if breaches.is_empty() { "ok" } else { "FAIL" };
        let _ = writeln!(o, "{status}  {}  ({})", s.name, s.skill_md.display());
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
        for b in &breaches {
            let _ = writeln!(o, "  {}:{}  {b}", s.skill_md.display(), s.description_line);
        }
        let _ = writeln!(o, "  {}", tokens_line(&s.usage, s.model_id.as_deref(), s.new_runs(), s.reused));
        let _ = writeln!(o);
    }
    if report.confirm_skipped > 0 {
        let _ = writeln!(
            o,
            "note: {} prompt(s) were not rerun to confirm a miss: the spend cap was reached",
            report.confirm_skipped
        );
    }
    let new_runs = report.skills.iter().map(SkillReport::new_runs).sum();
    let _ = writeln!(o, "total {}", tokens_line(&report.usage, report.model_id.as_deref(), new_runs, report.reused));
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
            usage: Usage { input: 7, cache_read: 1_000_000, cache_write_5m: 200_000, cache_write_1h: 0, output: 34_560 },
            model_id: Some("claude-sonnet-5-5".into()),
            reused: 2,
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
            usage: s.usage,
            model_id: s.model_id.clone(),
            reused: s.reused,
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
    fn threshold_breaches() {
        let t = Thresholds::default();
        // 4/5 = 80% should (ok), 1/5 = 20% should-not (ok): the bounds are inclusive.
        let ok = skill(vec![prompt(PromptKind::Should, 4, 5), prompt(PromptKind::ShouldNot, 1, 5)]);
        assert!(ok.breaches(&t).is_empty());

        let bad = skill(vec![prompt(PromptKind::Should, 3, 5), prompt(PromptKind::ShouldNot, 2, 5)]);
        let b = bad.breaches(&t);
        assert_eq!(b.len(), 2);
        assert!(b[0].contains("below trigger.min_should 0.8"), "{b:?}");
        assert!(b[1].contains("above trigger.max_should_not 0.2"), "{b:?}");
        // Looser thresholds: no breach.
        assert!(bad.breaches(&Thresholds { min_should: 0.5, max_should_not: 0.5 }).is_empty());
        // No completed runs: nothing to breach.
        assert!(skill(vec![prompt(PromptKind::Should, 0, 0)]).breaches(&t).is_empty());
    }

    #[test]
    fn renders_text() {
        let mut s = skill(vec![prompt(PromptKind::Should, 2, 3), prompt(PromptKind::ShouldNot, 0, 3)]);
        s.prompts[0].competitors.insert("rival".into(), 1);
        let text = render_text(&report(s), &Thresholds::default());
        assert!(text.starts_with("FAIL  greeter"), "{text}");
        assert!(text.contains("should trigger: 2/3 (67%)"), "{text}");
        assert!(text.contains("should not:     0/3 (0%)"));
        assert!(text.contains("invoked instead: rival ×1"));
        // At Sonnet 5.5 (cache reads 0.05): 7 + 50,000 + 250,000 + 172,800 = 472,807 weighted
        // over 6 - 2 reused = 4 new runs.
        assert!(
            text.contains(
                "  tokens: 472,807 weighted at claude-sonnet-5-5 (input 7, cache read 1,000,000 ×0.05, \
                 cache write 200,000 5m + 0 1h, output 34,560); 118,201/run over 4 new run(s); \
                 2 run(s) reused from the ledger"
            ),
            "{text}"
        );
        assert!(text.contains("total tokens: 472,807 weighted at claude-sonnet-5-5"), "{text}");
        assert!(!text.contains("1,234,567"), "raw sums only in --json");
        assert!(text.contains(".claude/skills/greeter/SKILL.md:3  should rate 2/3 (67%) is below trigger.min_should 0.8"), "{text}");
        assert!(!text.contains("confirmed"), "{text}");
        let lax = Thresholds { min_should: 0.5, max_should_not: 0.2 };
        let s = skill(vec![prompt(PromptKind::Should, 2, 3)]);
        assert!(render_text(&report(s), &lax).starts_with("ok  greeter"));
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
        let text = render_text(&r, &Thresholds::default());
        assert!(text.contains("should trigger: 5/8 (63%) (1 confirmed miss)"), "{text}");
        assert!(text.contains("should not:     3/5 (60%) (1 confirmed miss)"), "{text}");
        assert!(text.contains("[not confirmed]") && text.contains("[confirmed miss]"), "{text}");
        assert!(text.contains("1 prompt(s) were not rerun"), "{text}");
        // Exactly half is not a majority.
        assert!(!prompt(PromptKind::Should, 1, 2).confirmed_miss());
    }
}
