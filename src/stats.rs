//! Assertion discrimination from the run ledger.
//!
//! For each test, over the runs of its latest steering (same `steering_hash` and model):
//! each assertion's pass rate as-is vs `--without-context`, and the test's as-is pass rate
//! over its last N runs. As-is runs of earlier steering are summarized separately and never
//! merged into a label. Labels ([`Label`]) are names for measurements, not verdicts (design
//! doc §6.2); each carries a [`Label::why`] description, printed as a legend.
//!
//! A gap counts as `discriminates` only when it is at least `stats.min_gap`, every arm has
//! `stats.min_runs` runs, and the gap is more than one run or its two-sided Fisher exact p
//! ([`fisher_p`]) is at most `stats.max_p`.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::ledger::{Arm, RunRecord};

/// Below this many runs per arm a measurement is marked "low n".
pub const LOW_N: u32 = 5;

/// `stats:` in `.aptitude.yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsConfig {
    /// Smallest as-is vs without-context rate difference labeled `discriminates`.
    pub min_gap: f64,
    /// Fewest runs per arm for a measured label.
    pub min_runs: u32,
    /// A gap of a single run counts only when its two-sided Fisher exact p is at most this.
    pub max_p: f64,
    /// The as-is pass rate covers this many latest runs.
    pub last: usize,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self { min_gap: 0.5, min_runs: 3, max_p: 0.2, last: 10 }
    }
}

impl StatsConfig {
    /// Read `stats:` from the config file at `path` (other keys are ignored).
    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct File {
            stats: StatsConfig,
        }
        let Some(path) = path else { return Ok(Self::default()) };
        let text = std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let s = serde_yaml::from_str::<File>(&text)
            .with_context(|| format!("Failed to parse {}", path.display()))?
            .stats;
        if !(0.0..=1.0).contains(&s.min_gap) {
            anyhow::bail!("{}: stats.min_gap must be between 0 and 1", path.display());
        }
        if !(0.0..=1.0).contains(&s.max_p) {
            anyhow::bail!("{}: stats.max_p must be between 0 and 1", path.display());
        }
        Ok(s)
    }
}

/// A name for a measurement. Serialized as `{name, why}`; deserialized from either that or
/// the bare name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Label {
    Discriminates,
    Guard,
    FailsInBoth,
    NoGap,
    InsufficientData,
    InvocationProxy,
    /// `run --without` item column: removing the item moved the assertion.
    Changed,
    /// `run --without` item column: removing the item did not move the assertion.
    Unchanged,
}

impl Label {
    /// Every label, in documentation order.
    pub const ALL: [Label; 8] = [
        Label::Discriminates,
        Label::Guard,
        Label::FailsInBoth,
        Label::NoGap,
        Label::InsufficientData,
        Label::InvocationProxy,
        Label::Changed,
        Label::Unchanged,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Label::Discriminates => "discriminates",
            Label::Guard => "guard",
            Label::FailsInBoth => "fails in both",
            Label::NoGap => "no gap",
            Label::InsufficientData => "insufficient data",
            Label::InvocationProxy => "invocation-proxy",
            Label::Changed => "changed",
            Label::Unchanged => "unchanged",
        }
    }

    /// What the label is based on (the legend line; `docs/yaml-api.md` has the same table).
    pub fn why(self) -> &'static str {
        match self {
            Label::Discriminates => {
                "The two pass rates differ by at least `stats.min_gap`, and the gap is more than one run or its two-sided Fisher exact p is at most `stats.max_p`."
            }
            Label::Guard => "Passes in every run of both arms (typically `called: false`).",
            Label::FailsInBoth => "Fails in every run of both arms.",
            Label::NoGap => "The pass rates differ by less than `stats.min_gap`.",
            Label::InsufficientData => {
                "Fewer than `stats.min_runs` runs in an arm, or a gap of a single run whose Fisher p is above `stats.max_p`."
            }
            Label::InvocationProxy => {
                "Static: a positive assertion whose params name a file that only exists inside an installed skill, so it passes only if the skill fired."
            }
            Label::Changed => "`run --without` item column: as-is vs without the item measures as `discriminates`.",
            Label::Unchanged => {
                "`run --without` item column: both arms have enough runs and as-is vs without the item does not measure as `discriminates`."
            }
        }
    }

    pub fn from_name(name: &str) -> Option<Label> {
        Label::ALL.into_iter().find(|l| l.name() == name)
    }
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl Serialize for Label {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("Label", 2)?;
        st.serialize_field("name", self.name())?;
        st.serialize_field("why", self.why())?;
        st.end()
    }
}

impl<'de> Deserialize<'de> for Label {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Name(String),
            Obj { name: String },
        }
        let name = match Repr::deserialize(d)? {
            Repr::Name(n) | Repr::Obj { name: n } => n,
        };
        Label::from_name(&name).ok_or_else(|| serde::de::Error::custom(format!("unknown label `{name}`")))
    }
}

/// A legend for the labels that appear, in first-appearance order (duplicates dropped):
/// `  labels:` then one `    <name>  <why>` line each. Empty when there are none.
pub fn legend(labels: impl IntoIterator<Item = Label>) -> String {
    let mut seen: Vec<Label> = Vec::new();
    for l in labels {
        if !seen.contains(&l) {
            seen.push(l);
        }
    }
    if seen.is_empty() {
        return String::new();
    }
    let w = seen.iter().map(|l| l.name().len()).max().unwrap_or(0);
    let mut s = String::from("  labels:\n");
    for l in seen {
        s.push_str(&format!("    {:<w$}  {}\n", l.name(), l.why()));
    }
    s
}

/// Passes out of runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tally {
    pub passed: u32,
    pub runs: u32,
}

impl Tally {
    fn add(&mut self, passed: bool) {
        self.runs += 1;
        self.passed += passed as u32;
    }

    /// `passed / runs`, `None` without runs.
    pub fn rate(&self) -> Option<f64> {
        (self.runs > 0).then(|| self.passed as f64 / self.runs as f64)
    }
}

impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.runs == 0 {
            write!(f, "-")
        } else {
            write!(f, "{}/{}", self.passed, self.runs)
        }
    }
}

/// Two-sided Fisher exact p for the 2x2 table of `a` vs `b` (passes and failures): the
/// summed probability of every table with the same margins that is at most as likely as the
/// observed one. 1 when an arm has no runs.
pub fn fisher_p(a: Tally, b: Tally) -> f64 {
    let (x1, n1, x2, n2) = (a.passed.min(a.runs), a.runs, b.passed.min(b.runs), b.runs);
    if n1 == 0 || n2 == 0 {
        return 1.0;
    }
    let n = (n1 + n2) as usize;
    let k = x1 + x2;
    let mut lf = vec![0.0f64; n + 1];
    for i in 1..=n {
        lf[i] = lf[i - 1] + (i as f64).ln();
    }
    let ln_c = |n: u32, r: u32| lf[n as usize] - lf[r as usize] - lf[(n - r) as usize];
    let prob = |x: u32| (ln_c(n1, x) + ln_c(n2, k - x) - ln_c(n1 + n2, k)).exp();
    let obs = prob(x1);
    let lo = k.saturating_sub(n2);
    let hi = k.min(n1);
    let p: f64 = (lo..=hi).map(prob).filter(|&p| p <= obs * (1.0 + 1e-7)).sum();
    p.min(1.0)
}

/// `n=3/arm` (or `n=3 vs 2` when the arms differ), with `, low n` below [`LOW_N`].
pub fn n_phrase(a: u32, b: u32) -> String {
    let mut s = if a == b { format!("n={a}/arm") } else { format!("n={a} vs {b}") };
    if a.min(b) < LOW_N {
        s.push_str(", low n");
    }
    s
}

/// The measured label for two tallies (as-is first).
pub fn measured_label(as_is: Tally, other: Tally, cfg: &StatsConfig) -> Label {
    let (Some(a), Some(w)) = (as_is.rate(), other.rate()) else { return Label::InsufficientData };
    if as_is.runs < cfg.min_runs || other.runs < cfg.min_runs {
        return Label::InsufficientData;
    }
    if (a - w).abs() + 1e-9 >= cfg.min_gap {
        if as_is.passed.abs_diff(other.passed) >= 2 || fisher_p(as_is, other) <= cfg.max_p + 1e-9 {
            Label::Discriminates
        } else {
            Label::InsufficientData
        }
    } else if a == 1.0 && w == 1.0 {
        Label::Guard
    } else if a == 0.0 && w == 0.0 {
        Label::FailsInBoth
    } else {
        Label::NoGap
    }
}

/// One assertion's rates and labels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssertionStats {
    pub id: String,
    pub as_is: Tally,
    pub without_context: Tally,
    /// Two-sided Fisher exact p of as-is vs without context (`None` when an arm has no runs).
    #[serde(default)]
    pub p: Option<f64>,
    /// Measured label first, then static ones.
    pub labels: Vec<Label>,
}

/// As-is runs of earlier steering (same test and model), summarized apart from the labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Earlier {
    /// Whole-test passes over every earlier as-is run.
    pub as_is: Tally,
    /// Distinct earlier steering hashes.
    pub versions: u32,
    /// The most recent earlier steering hash.
    pub latest_hash: String,
    /// When its last run finished (Unix seconds).
    pub latest_ts: i64,
}

/// One test's stats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestStats {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    pub steering_hash: String,
    pub model: Option<String>,
    /// Runs on the current steering, per arm.
    #[serde(default)]
    pub as_is_runs: u32,
    #[serde(default)]
    pub without_context_runs: u32,
    /// Whole-test passes over the last `stats.last` as-is runs.
    pub as_is_recent: Tally,
    /// `0 < as_is_recent < 1`.
    pub flaky: bool,
    /// As-is runs in which an installed skill was invoked (only runs that record it).
    pub skill_invoked: Tally,
    /// As-is runs of earlier steering, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<Earlier>,
    pub assertions: Vec<AssertionStats>,
}

/// Stats for every test in the ledger (or only `tests`, repo-relative), in path order.
pub fn compute(root: &Path, records: &[RunRecord], tests: Option<&[PathBuf]>, cfg: &StatsConfig) -> Vec<TestStats> {
    let relevant = |r: &RunRecord| matches!(r.arm, Arm::AsIs | Arm::WithoutContext);
    let mut paths: Vec<&PathBuf> = records.iter().filter(|r| relevant(r)).map(|r| &r.test_path).collect();
    paths.sort();
    paths.dedup();
    let mut out = Vec::new();
    for path in paths {
        if tests.is_some_and(|t| !t.contains(path)) {
            continue;
        }
        let of_test: Vec<&RunRecord> = records.iter().filter(|r| relevant(r) && &r.test_path == path).collect();
        let Some(latest) = of_test.last() else { continue };
        let group: Vec<&RunRecord> = of_test
            .iter()
            .copied()
            .filter(|r| r.steering_hash == latest.steering_hash && r.model == latest.model)
            .collect();
        let as_is: Vec<&RunRecord> = group.iter().copied().filter(|r| r.arm == Arm::AsIs).collect();
        let without_n = group.iter().filter(|r| r.arm == Arm::WithoutContext).count() as u32;
        let mut recent = Tally::default();
        for r in as_is.iter().rev().take(cfg.last.max(1)) {
            recent.add(r.passed);
        }
        let mut invoked = Tally::default();
        for r in &as_is {
            if let Some(i) = r.skill_invoked {
                invoked.add(i);
            }
        }
        let earlier = earlier_of(&of_test, latest);
        let mut ids: Vec<String> = latest.assertions.iter().map(|a| a.id.clone()).collect();
        for r in &group {
            for a in &r.assertions {
                if !ids.contains(&a.id) {
                    ids.push(a.id.clone());
                }
            }
        }
        let proxies = invocation_proxies(root, path, &ids);
        let assertions = ids
            .iter()
            .map(|id| {
                let mut t = (Tally::default(), Tally::default());
                for r in &group {
                    if let Some(a) = r.assertions.iter().find(|a| &a.id == id) {
                        match r.arm {
                            Arm::AsIs => t.0.add(a.passed),
                            _ => t.1.add(a.passed),
                        }
                    }
                }
                let mut labels = vec![measured_label(t.0, t.1, cfg)];
                if proxies.contains(id) {
                    labels.push(Label::InvocationProxy);
                }
                let p = (t.0.runs > 0 && t.1.runs > 0).then(|| fisher_p(t.0, t.1));
                AssertionStats { id: id.clone(), as_is: t.0, without_context: t.1, p, labels }
            })
            .collect();
        let rate = recent.rate();
        out.push(TestStats {
            test: path.clone(),
            name: latest.test_name.clone(),
            steering_hash: latest.steering_hash.clone(),
            model: latest.model.clone(),
            as_is_runs: as_is.len() as u32,
            without_context_runs: without_n,
            as_is_recent: recent,
            flaky: rate.is_some_and(|r| r > 0.0 && r < 1.0),
            skill_invoked: invoked,
            earlier,
            assertions,
        });
    }
    out
}

/// As-is runs of `of_test` with the latest record's model but another steering hash.
fn earlier_of(of_test: &[&RunRecord], latest: &RunRecord) -> Option<Earlier> {
    let runs: Vec<&RunRecord> = of_test
        .iter()
        .copied()
        .filter(|r| r.arm == Arm::AsIs && r.model == latest.model && r.steering_hash != latest.steering_hash)
        .collect();
    let last = runs.iter().max_by_key(|r| r.ts)?;
    let mut tally = Tally::default();
    let mut hashes: Vec<&str> = Vec::new();
    for r in &runs {
        tally.add(r.passed);
        if !hashes.contains(&r.steering_hash.as_str()) {
            hashes.push(&r.steering_hash);
        }
    }
    Some(Earlier { as_is: tally, versions: hashes.len() as u32, latest_hash: last.steering_hash.clone(), latest_ts: last.ts })
}

/// `3d ago`, `5h ago`, `12m ago`, `just now`.
pub fn ago(ts: i64, now: i64) -> String {
    let s = (now - ts).max(0);
    match s {
        s if s >= 86_400 => format!("{}d ago", s / 86_400),
        s if s >= 3_600 => format!("{}h ago", s / 3_600),
        s if s >= 60 => format!("{}m ago", s / 60),
        _ => "just now".into(),
    }
}

/// Ids (from `ids`, the ledger's ids in assertion order) of the test's positive assertions
/// whose params name a file that exists only inside an installed skill. Assertions are
/// matched by `id:`, else by position when the counts agree.
pub fn invocation_proxies(root: &Path, test: &Path, ids: &[String]) -> Vec<String> {
    let path = root.join(test);
    let Ok((t, topts)) = crate::yaml::load_test_with_options(&path) else { return Vec::new() };
    let test_dir = path.parent().unwrap_or(Path::new("/"));
    let fixture = topts.fixture.as_ref().map(|f| test_dir.join(f));
    let skills = crate::evidence::installed_skills(&topts, test_dir, fixture.as_deref());
    if skills.is_empty() {
        return Vec::new();
    }
    // Files outside the installed skills: the fixture minus `.claude/skills`.
    let mut outside: Vec<String> = Vec::new();
    if let Some(fx) = &fixture {
        for e in walkdir::WalkDir::new(fx).into_iter().filter_map(Result::ok) {
            let rel = e.path().strip_prefix(fx).unwrap_or(e.path());
            if e.file_type().is_file() && !rel.starts_with(".claude/skills") {
                outside.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    let mut skill_only: Vec<String> = Vec::new();
    for s in &skills {
        for f in s.files() {
            let base = f.rsplit('/').next().unwrap_or(&f).to_string();
            if base.contains('.') && base != "SKILL.md" && !outside.contains(&base) && !skill_only.contains(&base) {
                skill_only.push(base);
            }
        }
    }
    let by_position = t.assertions.len() == ids.len();
    let mut out = Vec::new();
    for (i, a) in t.assertions.iter().enumerate() {
        if !a.called {
            continue;
        }
        let id = match (&a.id, by_position) {
            (Some(id), _) => id.clone(),
            (None, true) => ids[i].clone(),
            (None, false) => continue,
        };
        let mut texts: Vec<&str> = Vec::new();
        for m in [&a.params, &a.first_call_params, &a.last_call_params].into_iter().flatten() {
            texts.extend(m.values().map(String::as_str));
        }
        for m in a.nth_call_params.iter().flat_map(|n| n.values()) {
            texts.extend(m.values().map(String::as_str));
        }
        texts.extend(a.file_read.as_deref());
        texts.extend(a.file_changed.as_deref());
        let hit = texts.iter().any(|t| {
            let plain = t.replace('\\', "");
            skill_only.iter().any(|f| crate::evidence::mentions(&plain, f, false))
        });
        if hit && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The discrimination table.
pub fn render_text(stats: &[TestStats], cfg: &StatsConfig) -> String {
    render_text_at(stats, cfg, now())
}

fn render_text_at(stats: &[TestStats], cfg: &StatsConfig, now: i64) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    if stats.is_empty() {
        let _ = writeln!(s, "discrimination: no as-is / without-context runs in the ledger yet");
        return s;
    }
    let _ = writeln!(
        s,
        "discrimination (as-is vs --without-context, same steering; min_gap {}, min_runs {}, max_p {}):",
        cfg.min_gap, cfg.min_runs, cfg.max_p
    );
    for t in stats {
        let _ = writeln!(
            s,
            "  {}  (steering {}, model {}, {})",
            t.test.display(),
            t.steering_hash,
            t.model.as_deref().unwrap_or("default"),
            n_phrase(t.as_is_runs, t.without_context_runs)
        );
        let mut line = format!("    as-is {} on current steering", t.as_is_recent);
        if t.as_is_runs as usize > t.as_is_recent.runs as usize {
            line.push_str(&format!(" (last {})", t.as_is_recent.runs));
        }
        if let Some(e) = &t.earlier {
            line.push_str(&format!(
                "; earlier: {} over {} version{} (latest {}, {})",
                e.as_is,
                e.versions,
                if e.versions == 1 { "" } else { "s" },
                e.latest_hash,
                ago(e.latest_ts, now)
            ));
        }
        if t.flaky {
            line.push_str("  FLAKY");
        }
        if t.skill_invoked.runs > 0 {
            line.push_str(&format!("; skill invoked {}", t.skill_invoked));
        }
        let _ = writeln!(s, "{line}");
        let w = t.assertions.iter().map(|a| a.id.chars().count()).max().unwrap_or(0).max(9);
        let _ = writeln!(s, "    {:<w$}  {:>6}  {:>7}  {:>4}  label", "assertion", "as-is", "without", "p");
        for a in &t.assertions {
            let labels: Vec<&str> = a.labels.iter().map(|l| l.name()).collect();
            let _ = writeln!(
                s,
                "    {:<w$}  {:>6}  {:>7}  {:>4}  {}",
                a.id,
                a.as_is.to_string(),
                a.without_context.to_string(),
                a.p.map(|p| format!("{p:.2}")).unwrap_or_else(|| "-".into()),
                labels.join(", ")
            );
        }
    }
    s.push('\n');
    s.push_str(&legend(stats.iter().flat_map(|t| t.assertions.iter().flat_map(|a| a.labels.iter().copied()))));
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::AssertionResult;

    fn rec(test: &str, arm: Arm, hash: &str, results: &[(&str, bool)]) -> RunRecord {
        RunRecord {
            v: 1,
            ts: 0,
            source: "run".into(),
            test_path: test.into(),
            test_name: "t".into(),
            arm,
            steering_hash: hash.into(),
            model: Some("sonnet".into()),
            session_log: None,
            passed: results.iter().all(|r| r.1),
            assertions: results.iter().map(|(id, p)| AssertionResult { id: id.to_string(), passed: *p }).collect(),
            skill_invoked: Some(true),
            skills_invoked: vec![],
            tokens: None,
            usage: None,
        }
    }

    fn t(p: u32, r: u32) -> Tally {
        Tally { passed: p, runs: r }
    }

    /// Two runs per arm suffice and a single-run gap counts.
    fn lax() -> StatsConfig {
        StatsConfig { min_runs: 2, max_p: 1.0, ..Default::default() }
    }

    #[test]
    fn labels() {
        let c = lax();
        assert_eq!(measured_label(t(2, 2), t(0, 2), &c), Label::Discriminates);
        assert_eq!(measured_label(t(2, 2), t(2, 2), &c), Label::Guard);
        assert_eq!(measured_label(t(0, 2), t(0, 3), &c), Label::FailsInBoth);
        assert_eq!(measured_label(t(2, 3), t(1, 2), &c), Label::NoGap);
        assert_eq!(measured_label(t(2, 2), t(0, 1), &c), Label::InsufficientData);
        assert_eq!(measured_label(t(2, 2), t(0, 0), &c), Label::InsufficientData);
    }

    #[test]
    fn defaults_do_not_call_a_single_flip_a_change() {
        let c = StatsConfig::default();
        assert_eq!((c.min_runs, c.max_p), (3, 0.2));
        // Two runs per arm: never enough.
        assert_eq!(measured_label(t(2, 2), t(0, 2), &c), Label::InsufficientData);
        assert_eq!(measured_label(t(1, 2), t(0, 2), &c), Label::InsufficientData);
        // Three runs: a gap of two or more runs counts (3/3 vs 1/3, p = 0.4); one run is
        // below min_gap anyway.
        assert_eq!(measured_label(t(3, 3), t(1, 3), &c), Label::Discriminates);
        assert_eq!(measured_label(t(1, 3), t(0, 3), &c), Label::NoGap);
        assert_eq!(measured_label(t(3, 3), t(0, 3), &c), Label::Discriminates);
        // A single-run gap counts when p is small enough.
        let one = StatsConfig { min_runs: 1, min_gap: 0.5, max_p: 0.2, last: 10 };
        assert_eq!(measured_label(t(1, 1), t(0, 1), &one), Label::InsufficientData);
        assert_eq!(measured_label(t(1, 1), t(0, 1), &StatsConfig { max_p: 1.0, ..one }), Label::Discriminates);
    }

    #[test]
    fn fisher_exact() {
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(fisher_p(t(3, 3), t(0, 3)), 0.1));
        assert!(close(fisher_p(t(2, 2), t(0, 2)), 1.0 / 3.0));
        assert!(close(fisher_p(t(1, 1), t(0, 1)), 1.0));
        assert!(close(fisher_p(t(3, 3), t(3, 3)), 1.0));
        // R: fisher.test(matrix(c(5,0,1,4),2))$p.value == 0.04761905
        assert!(close(fisher_p(t(5, 5), t(1, 5)), 0.047619047619047616), "{}", fisher_p(t(5, 5), t(1, 5)));
        // R: fisher.test(matrix(c(8,2,1,5),2))$p.value == 0.03496503
        assert!((fisher_p(t(8, 10), t(1, 6)) - 0.034965035).abs() < 1e-6, "{}", fisher_p(t(8, 10), t(1, 6)));
        assert_eq!(fisher_p(t(0, 0), t(1, 1)), 1.0);
        assert_eq!(n_phrase(3, 3), "n=3/arm, low n");
        assert_eq!(n_phrase(5, 5), "n=5/arm");
        assert_eq!(n_phrase(6, 4), "n=6 vs 4, low n");
    }

    #[test]
    fn label_json_and_legend() {
        let v = serde_json::to_value(Label::Guard).unwrap();
        assert_eq!(v["name"], "guard");
        assert_eq!(v["why"], Label::Guard.why());
        let back: Label = serde_json::from_value(v).unwrap();
        assert_eq!(back, Label::Guard);
        let bare: Label = serde_json::from_str("\"no gap\"").unwrap();
        assert_eq!(bare, Label::NoGap);
        let l = legend([Label::Guard, Label::Discriminates, Label::Guard]);
        assert!(l.contains("guard") && l.contains("discriminates") && !l.contains("no gap"), "{l}");
        assert_eq!(l.lines().count(), 3);
        assert!(legend([]).is_empty());
    }

    /// The label table in `docs/yaml-api.md` lists exactly [`Label::ALL`] with their `why()`.
    #[test]
    fn docs_label_table_matches_the_enum() {
        let doc = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/yaml-api.md")).unwrap();
        let mut lines = doc.lines().skip_while(|l| !l.starts_with("| Label | Meaning |")).skip(2);
        let mut rows: Vec<(String, String)> = Vec::new();
        for l in lines.by_ref() {
            let Some(inner) = l.strip_prefix("| ").and_then(|l| l.strip_suffix(" |")) else { break };
            let (name, why) = inner.split_once(" | ").expect("two columns");
            rows.push((name.trim_matches('`').to_string(), why.to_string()));
        }
        let want: Vec<(String, String)> = Label::ALL.iter().map(|l| (l.name().to_string(), l.why().to_string())).collect();
        assert_eq!(rows, want);
    }

    #[test]
    fn groups_by_latest_steering() {
        let x = "tests/x.aptitude.yaml";
        let records = vec![
            rec(x, Arm::AsIs, "old", &[("a", false), ("g", true)]),
            rec(x, Arm::AsIs, "new", &[("a", true), ("g", true)]),
            rec(x, Arm::WithoutContext, "new", &[("a", false), ("g", true)]),
            rec(x, Arm::Variant { item_id: "i".into() }, "new", &[("a", false), ("g", false)]),
            rec(x, Arm::AsIs, "new", &[("a", false), ("g", true)]),
            rec(x, Arm::WithoutContext, "new", &[("a", false), ("g", true)]),
            rec("tests/other.aptitude.yaml", Arm::AsIs, "h", &[("z", true)]),
        ];
        let d = tempfile::tempdir().unwrap();
        let all = compute(d.path(), &records, None, &lax());
        assert_eq!(all.len(), 2);
        let only = compute(d.path(), &records, Some(&[PathBuf::from(x)]), &lax());
        assert_eq!(only.len(), 1);
        let s = &only[0];
        assert_eq!(s.steering_hash, "new");
        assert_eq!(s.as_is_recent, Tally { passed: 1, runs: 2 });
        assert_eq!((s.as_is_runs, s.without_context_runs), (2, 2));
        assert!(s.flaky);
        let a = &s.assertions[0];
        assert_eq!((a.as_is, a.without_context), (Tally { passed: 1, runs: 2 }, Tally { passed: 0, runs: 2 }));
        assert_eq!(a.labels, [Label::Discriminates]);
        assert_eq!(s.assertions[1].labels, [Label::Guard]);
        let text = render_text(&only, &lax());
        assert!(text.contains("FLAKY") && text.contains("discriminates") && text.contains("1/2"), "{text}");
        assert!(text.contains("n=2/arm, low n") && text.contains("1.00"), "{text}");
        // The legend lists only the labels that appear.
        assert!(text.contains("  labels:\n") && text.contains(Label::Guard.why()), "{text}");
        assert!(!text.contains(Label::NoGap.why()), "{text}");
        let json = serde_json::to_value(&only).unwrap();
        assert_eq!(json[0]["assertions"][0]["labels"][0]["name"], "discriminates");
        // The default thresholds call 1/2 vs 0/2 insufficient.
        let strict = compute(d.path(), &records, Some(&[PathBuf::from(x)]), &StatsConfig::default());
        assert_eq!(strict[0].assertions[0].labels, [Label::InsufficientData]);
    }

    #[test]
    fn earlier_steering_is_summarized_not_merged() {
        let x = "tests/x.aptitude.yaml";
        let at = |ts: i64, mut r: RunRecord| {
            r.ts = ts;
            r
        };
        let day = 86_400;
        let records = vec![
            at(0, rec(x, Arm::AsIs, "v1", &[("a", true)])),
            at(day, rec(x, Arm::AsIs, "v2", &[("a", true)])),
            at(2 * day, rec(x, Arm::AsIs, "v2", &[("a", true)])),
            at(2 * day, rec(x, Arm::WithoutContext, "v2", &[("a", false)])),
            at(5 * day, rec(x, Arm::AsIs, "v3", &[("a", true)])),
        ];
        let d = tempfile::tempdir().unwrap();
        let s = compute(d.path(), &records, None, &lax());
        let s0 = &s[0];
        assert_eq!(s0.steering_hash, "v3");
        assert_eq!(s0.as_is_recent, t(1, 1));
        assert_eq!(s0.assertions[0].labels, [Label::InsufficientData]);
        assert_eq!(
            s0.earlier,
            Some(Earlier { as_is: t(3, 3), versions: 2, latest_hash: "v2".into(), latest_ts: 2 * day })
        );
        let text = render_text_at(&s, &lax(), 5 * day);
        assert!(text.contains("as-is 1/1 on current steering; earlier: 3/3 over 2 versions (latest v2, 3d ago)"), "{text}");
        assert_eq!(ago(0, 59), "just now");
        assert_eq!(ago(0, 7_200), "2h ago");
    }

    #[test]
    fn invocation_proxy_is_static() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::create_dir_all(root.join("skills/s/scripts")).unwrap();
        std::fs::write(root.join("skills/s/SKILL.md"), "---\nname: s\n---\n").unwrap();
        std::fs::write(root.join("skills/s/scripts/terminus.py"), "").unwrap();
        std::fs::write(root.join("skills/s/scripts/common.py"), "").unwrap();
        std::fs::create_dir_all(root.join("tests/s/fixture")).unwrap();
        std::fs::write(root.join("tests/s/fixture/common.py"), "").unwrap();
        std::fs::write(
            root.join("tests/s/t.aptitude.yaml"),
            "name: t\nprompt: p\nfixture: fixture\ncontext:\n  - { path: .claude/skills/s, from: ../../skills/s }\nassertions:\n  - id: runs-it\n    tool: Bash\n    params: { command: \"terminus\\\\.py.*--tz\" }\n  - id: never\n    tool: Bash\n    called: false\n    params: { command: \"terminus\\\\.py\" }\n  - id: common\n    tool: Bash\n    params: { command: \"common\\\\.py\" }\n",
        )
        .unwrap();
        let ids: Vec<String> = ["runs-it", "never", "common"].iter().map(|s| s.to_string()).collect();
        assert_eq!(invocation_proxies(root, Path::new("tests/s/t.aptitude.yaml"), &ids), ["runs-it"]);
    }

    #[test]
    fn config_loads() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".aptitude.yaml");
        std::fs::write(&p, "stats: { min_gap: 0.3 }\ncheck: { trigger_siblings: false }\n").unwrap();
        let c = StatsConfig::load(Some(&p)).unwrap();
        assert_eq!((c.min_gap, c.min_runs, c.max_p, c.last), (0.3, 3, 0.2, 10));
        std::fs::write(&p, "stats: { min_gap: 3 }\n").unwrap();
        assert!(StatsConfig::load(Some(&p)).is_err());
        std::fs::write(&p, "stats: { max_p: 0.05, min_runs: 5 }\n").unwrap();
        let c = StatsConfig::load(Some(&p)).unwrap();
        assert_eq!((c.max_p, c.min_runs), (0.05, 5));
        std::fs::write(&p, "stats: { max_p: 2 }\n").unwrap();
        assert!(StatsConfig::load(Some(&p)).is_err());
    }
}
