//! Assertion discrimination from the run ledger.
//!
//! For each test, over the runs of its latest steering (same `steering_hash` and model):
//! each assertion's pass rate as-is vs `--without-context`, and the test's as-is pass rate
//! over its last N runs. Labels are names for measurements, not verdicts (design doc §6.2):
//!
//! - `discriminates`: the two rates differ by at least `stats.min_gap` (default 0.5).
//! - `guard`: passes in every run of both arms (typically a `called: false` assertion).
//! - `fails in both` / `no gap`: neither of the above.
//! - `insufficient data`: fewer than `stats.min_runs` (default 2) runs in an arm.
//! - `invocation-proxy` (static): a positive assertion whose params name a file that only
//!   exists inside an installed skill, so it can only pass if the skill fired.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::ledger::{Arm, RunRecord};

/// `stats:` in `.aptitude.yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsConfig {
    /// Smallest as-is vs without-context rate difference labeled `discriminates`.
    pub min_gap: f64,
    /// Fewest runs per arm for a measured label.
    pub min_runs: u32,
    /// The as-is pass rate covers this many latest runs.
    pub last: usize,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self { min_gap: 0.5, min_runs: 2, last: 10 }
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
        Ok(s)
    }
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

/// One assertion's rates and labels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssertionStats {
    pub id: String,
    pub as_is: Tally,
    pub without_context: Tally,
    /// Measured label first, then static ones.
    pub labels: Vec<String>,
}

/// One test's stats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestStats {
    /// Repo-relative test path.
    pub test: PathBuf,
    pub name: String,
    pub steering_hash: String,
    pub model: Option<String>,
    /// Whole-test passes over the last `stats.last` as-is runs.
    pub as_is_recent: Tally,
    /// `0 < as_is_recent < 1`.
    pub flaky: bool,
    /// As-is runs in which an installed skill was invoked (only runs that record it).
    pub skill_invoked: Tally,
    pub assertions: Vec<AssertionStats>,
}

/// The measured label for two tallies.
pub fn measured_label(as_is: Tally, without: Tally, cfg: &StatsConfig) -> &'static str {
    let (Some(a), Some(w)) = (as_is.rate(), without.rate()) else { return "insufficient data" };
    if as_is.runs < cfg.min_runs || without.runs < cfg.min_runs {
        return "insufficient data";
    }
    if (a - w).abs() + 1e-9 >= cfg.min_gap {
        "discriminates"
    } else if a == 1.0 && w == 1.0 {
        "guard"
    } else if a == 0.0 && w == 0.0 {
        "fails in both"
    } else {
        "no gap"
    }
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
                let mut labels = vec![measured_label(t.0, t.1, cfg).to_string()];
                if proxies.contains(id) {
                    labels.push("invocation-proxy".into());
                }
                AssertionStats { id: id.clone(), as_is: t.0, without_context: t.1, labels }
            })
            .collect();
        let rate = recent.rate();
        out.push(TestStats {
            test: path.clone(),
            name: latest.test_name.clone(),
            steering_hash: latest.steering_hash.clone(),
            model: latest.model.clone(),
            as_is_recent: recent,
            flaky: rate.is_some_and(|r| r > 0.0 && r < 1.0),
            skill_invoked: invoked,
            assertions,
        });
    }
    out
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

/// The discrimination table.
pub fn render_text(stats: &[TestStats], cfg: &StatsConfig) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    if stats.is_empty() {
        let _ = writeln!(s, "discrimination: no as-is / without-context runs in the ledger yet");
        return s;
    }
    let _ = writeln!(
        s,
        "discrimination (as-is vs --without-context, same steering; min_gap {}, min_runs {}):",
        cfg.min_gap, cfg.min_runs
    );
    for t in stats {
        let _ = writeln!(
            s,
            "  {}  (steering {}, model {})",
            t.test.display(),
            t.steering_hash,
            t.model.as_deref().unwrap_or("default")
        );
        let mut line = format!("    as-is {} passed over the last {} run(s)", t.as_is_recent, t.as_is_recent.runs);
        if t.flaky {
            line.push_str("  FLAKY");
        }
        if t.skill_invoked.runs > 0 {
            line.push_str(&format!("; skill invoked {}", t.skill_invoked));
        }
        let _ = writeln!(s, "{line}");
        let w = t.assertions.iter().map(|a| a.id.chars().count()).max().unwrap_or(0).max(9);
        let _ = writeln!(s, "    {:<w$}  {:>6}  {:>7}  label", "assertion", "as-is", "without");
        for a in &t.assertions {
            let _ = writeln!(
                s,
                "    {:<w$}  {:>6}  {:>7}  {}",
                a.id,
                a.as_is.to_string(),
                a.without_context.to_string(),
                a.labels.join(", ")
            );
        }
    }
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

    #[test]
    fn labels() {
        let c = StatsConfig::default();
        let t = |p, r| Tally { passed: p, runs: r };
        assert_eq!(measured_label(t(2, 2), t(0, 2), &c), "discriminates");
        assert_eq!(measured_label(t(2, 2), t(2, 2), &c), "guard");
        assert_eq!(measured_label(t(0, 2), t(0, 3), &c), "fails in both");
        assert_eq!(measured_label(t(2, 3), t(1, 2), &c), "no gap");
        assert_eq!(measured_label(t(2, 2), t(0, 1), &c), "insufficient data");
        assert_eq!(measured_label(t(2, 2), t(0, 0), &c), "insufficient data");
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
        let all = compute(d.path(), &records, None, &StatsConfig::default());
        assert_eq!(all.len(), 2);
        let only = compute(d.path(), &records, Some(&[PathBuf::from(x)]), &StatsConfig::default());
        assert_eq!(only.len(), 1);
        let s = &only[0];
        assert_eq!(s.steering_hash, "new");
        assert_eq!(s.as_is_recent, Tally { passed: 1, runs: 2 });
        assert!(s.flaky);
        let a = &s.assertions[0];
        assert_eq!((a.as_is, a.without_context), (Tally { passed: 1, runs: 2 }, Tally { passed: 0, runs: 2 }));
        assert_eq!(a.labels, ["discriminates"]);
        assert_eq!(s.assertions[1].labels, ["guard"]);
        let text = render_text(&only, &StatsConfig::default());
        assert!(text.contains("FLAKY") && text.contains("discriminates") && text.contains("1/2"), "{text}");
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
        assert_eq!((c.min_gap, c.min_runs, c.last), (0.3, 2, 10));
        std::fs::write(&p, "stats: { min_gap: 3 }\n").unwrap();
        assert!(StatsConfig::load(Some(&p)).is_err());
    }
}
