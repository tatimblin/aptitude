//! The seeded fixture has one planted defect per fact/threshold rule; `lint` must report
//! exactly the findings listed in `expected.json` — no more, no fewer.

use std::path::Path;

use aptitude::lint::config::LintConfig;
use aptitude::lint::engine;

#[test]
fn seeded_fixture_reports_exactly_the_planted_defects() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lint-seeded");
    let cfg_path = root.join(".aptitude.yaml");
    let cfg = LintConfig::load(&cfg_path).unwrap();
    let model = aptitude::steering::build(&root, &cfg.steering).unwrap();
    let config = aptitude::config::Config::discover(&root).map(|(c, _)| c).unwrap_or_default();
    let (coverage, _) = aptitude::experiment::coverage::build(&root, &config, &model).unwrap();
    let result = engine::lint(&model, &cfg, Some(&cfg_path), Some(&coverage), &[]).unwrap();

    let mut got: Vec<(String, String, u32, String)> = result
        .diagnostics
        .iter()
        .map(|d| {
            let sev = serde_json::to_value(d.severity).unwrap().as_str().unwrap().to_string();
            (d.rule.clone(), d.path.to_string_lossy().into_owned(), d.line, sev)
        })
        .collect();
    got.sort();

    let expected: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("expected.json")).unwrap()).unwrap();
    let mut want: Vec<(String, String, u32, String)> = expected["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["rule"].as_str().unwrap().to_string(),
                f["path"].as_str().unwrap().to_string(),
                f["line"].as_u64().unwrap() as u32,
                f["severity"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    want.sort();
    assert_eq!(got, want);

    // A budget finding is the user's threshold, not a defect.
    let budget = result.diagnostics.iter().find(|d| d.rule == "budget").unwrap();
    assert!(
        budget.message.contains("over your budget of 50 (a threshold you set, not a defect"),
        "{}",
        budget.message
    );
    // No tests in this repo: coverage stays quiet rather than flagging every file.
    assert!(!result.diagnostics.iter().any(|d| d.rule == "coverage"));
}
