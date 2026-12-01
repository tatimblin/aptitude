//! The lint engine: resolves which rules run with what config (presets, `extends:` files,
//! `.aptitude/rules/`, the config's own `rules:`), runs them over a [`SteeringModel`], applies
//! inline ignores and sorts the result.
//!
//! Config problems (unknown preset or rule, missing or cyclic `extends:` file, invalid rule
//! definition) never abort: each becomes an error diagnostic with rule [`CONFIG_RULE`].

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use super::config::LintConfig;
use super::diagnostic::{Ctx, Diagnostic, Layer, Rule, RuleConfig, Severity};
use super::{ignore, presets, yaml_rule};
use crate::steering::{Coverage, SteeringModel};

/// Rule name of configuration-error diagnostics.
pub const CONFIG_RULE: &str = "config";
/// Directory (next to the config file, else the repo root) holding YAML/script rule files.
pub const RULES_DIR: &str = ".aptitude/rules";

/// Info notice when the resolved `extends:` never reaches `aptitude:facts`.
pub const FACTS_OFF_NOTICE: &str =
    "aptitude:facts is not enabled; add it to extends to keep the fact rules";

/// An enabled rule with its resolved config.
#[derive(Clone)]
pub struct ResolvedRule {
    /// The rule.
    pub rule: Arc<dyn Rule>,
    /// Its effective severity, params and origin.
    pub config: RuleConfig,
    /// A script rule (`command:`): runs an external process.
    pub script: bool,
}

impl std::fmt::Debug for ResolvedRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedRule").field("rule", &self.rule.name()).field("config", &self.config).finish()
    }
}

/// The result of a lint run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LintResult {
    /// Findings, sorted by path, line, rule.
    pub diagnostics: Vec<Diagnostic>,
    /// Every rule that ran: `(name, origin, severity)`, sorted by name.
    pub rules_run: Vec<(String, String, Severity)>,
}

impl LintResult {
    /// Count of `(errors, warnings, infos)`.
    pub fn counts(&self) -> (usize, usize, usize) {
        let n = |s| self.diagnostics.iter().filter(|d| d.severity == s).count();
        (n(Severity::Error), n(Severity::Warning), n(Severity::Info))
    }

    /// Keep only diagnostics in `paths` (repo-relative files or directories; a directory
    /// keeps everything beneath it). Config errors are always kept. Empty `paths` keeps all.
    pub fn retain_paths(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        self.diagnostics.retain(|d| {
            d.rule == CONFIG_RULE
                || paths.iter().any(|p| p.as_os_str().is_empty() || p == Path::new(".") || d.path.starts_with(p))
        });
    }
}

/// Lint `model` with the built-in rules ([`super::rules::builtin`]) plus any YAML/script
/// rules. `cfg_path` is the config file `cfg` came from (for resolving `extends:` paths and
/// `.aptitude/rules/`; `None` uses `model.root`). Non-empty `only_rules` runs just those
/// rules (enabling built-ins the config left off, at their default severity).
pub fn lint(
    model: &SteeringModel,
    cfg: &LintConfig,
    cfg_path: Option<&Path>,
    coverage: Option<&Coverage>,
    only_rules: &[String],
) -> anyhow::Result<LintResult> {
    lint_against(model, None, cfg, cfg_path, coverage, only_rules)
}

/// [`lint`] with the steering model at a base commit, so diff rules (`section-removed`,
/// `steps-reordered`, ...) compare it with `model`. See [`super::diff`].
pub fn lint_against(
    model: &SteeringModel,
    base: Option<&SteeringModel>,
    cfg: &LintConfig,
    cfg_path: Option<&Path>,
    coverage: Option<&Coverage>,
    only_rules: &[String],
) -> anyhow::Result<LintResult> {
    let builtins = super::rules::builtin().into_iter().map(Arc::from).collect();
    run(model, base, cfg, cfg_path, coverage, only_rules, builtins, false)
}

/// [`lint`] without script rules: for `lint --hook`, which must be fast and free of side
/// effects (a script could write files or run git, and the hook lints twice per edit, once
/// in a mirror of the repo). Script rules run in `aptitude lint` / CI only.
pub fn lint_without_scripts(
    model: &SteeringModel,
    cfg: &LintConfig,
    cfg_path: Option<&Path>,
) -> anyhow::Result<LintResult> {
    let builtins = super::rules::builtin().into_iter().map(Arc::from).collect();
    run(model, None, cfg, cfg_path, None, &[], builtins, true)
}

/// [`lint`] with an explicit set of built-in rules (for tests and embedding).
pub fn lint_with_rules(
    model: &SteeringModel,
    cfg: &LintConfig,
    cfg_path: Option<&Path>,
    coverage: Option<&Coverage>,
    only_rules: &[String],
    builtins: Vec<Arc<dyn Rule>>,
) -> anyhow::Result<LintResult> {
    run(model, None, cfg, cfg_path, coverage, only_rules, builtins, false)
}

#[allow(clippy::too_many_arguments)]
fn run(
    model: &SteeringModel,
    base: Option<&SteeringModel>,
    cfg: &LintConfig,
    cfg_path: Option<&Path>,
    coverage: Option<&Coverage>,
    only_rules: &[String],
    builtins: Vec<Arc<dyn Rule>>,
    skip_scripts: bool,
) -> anyhow::Result<LintResult> {
    let (mut resolved, mut diags) = resolve(cfg, cfg_path, &model.root, builtins.clone());
    if skip_scripts {
        resolved.retain(|r| !r.script);
    }

    if !only_rules.is_empty() {
        resolved.retain(|r| only_rules.iter().any(|n| n == r.rule.name()));
        for name in only_rules {
            if name == ignore::IGNORE_WITHOUT_REASON || resolved.iter().any(|r| r.rule.name() == name) {
                continue;
            }
            match builtins.iter().find(|r| r.name() == name) {
                Some(rule) => resolved.push(ResolvedRule {
                    rule: rule.clone(),
                    config: RuleConfig {
                        severity: rule.default_severity(),
                        params: cfg.rules.get(name).map(params_of).unwrap_or(Value::Null),
                        origin: "--rule".into(),
                    },
                    script: false,
                }),
                None => diags.push(config_diag(Path::new(""), format!("--rule: unknown or disabled rule `{name}`"))),
            }
        }
        resolved.sort_by(|a, b| a.rule.name().cmp(b.rule.name()));
    }

    for r in &resolved {
        let ctx = Ctx { model, rule: &r.config, root: &model.root, coverage, base };
        match catch_unwind(AssertUnwindSafe(|| r.rule.check(&ctx))) {
            Ok(ds) => diags.extend(ds),
            Err(panic) => {
                let what = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".into());
                let mut d = ctx.diag(r.rule.name(), r.rule.layer(), PathBuf::new(), 0, format!("rule panicked: {what}"));
                d.severity = Severity::Error;
                diags.push(d);
            }
        }
    }

    let report_reasonless =
        only_rules.is_empty() || only_rules.iter().any(|n| n == ignore::IGNORE_WITHOUT_REASON);
    let mut diagnostics = ignore::apply(model, diags, report_reasonless);
    sort(&mut diagnostics);

    let rules_run = resolved
        .iter()
        .map(|r| (r.rule.name().to_string(), r.config.origin.clone(), r.config.severity))
        .collect();
    Ok(LintResult { diagnostics, rules_run })
}

/// Sort diagnostics by path, line, rule (then message, for determinism).
pub fn sort(diags: &mut [Diagnostic]) {
    diags.sort_by(|a, b| {
        (&a.path, a.line, &a.rule, &a.message).cmp(&(&b.path, b.line, &b.rule, &b.message))
    });
}

/// A config-error diagnostic at `path` (repo-relative where possible).
pub fn config_diag(path: &Path, message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        rule: CONFIG_RULE.into(),
        severity: Severity::Error,
        layer: Layer::Fact,
        origin: if path.as_os_str().is_empty() { "aptitude".into() } else { path.display().to_string() },
        path: path.to_path_buf(),
        line: 0,
        item_id: None,
        message: message.into(),
        evidence: Vec::new(),
        fixes: Vec::new(),
    }
}

/// Resolve the enabled rules: `.aptitude/rules/*.yaml` (enabled as defined), then each
/// `extends:` entry in order, then the config's own `rules:`. Later layers override earlier
/// ones. Returns the enabled rules sorted by name, plus config-error diagnostics.
pub fn resolve(
    cfg: &LintConfig,
    cfg_path: Option<&Path>,
    root: &Path,
    builtins: Vec<Arc<dyn Rule>>,
) -> (Vec<ResolvedRule>, Vec<Diagnostic>) {
    let base = cfg_path.and_then(Path::parent).unwrap_or(root).to_path_buf();
    let mut r = Resolver {
        root: root.to_path_buf(),
        builtins,
        defined: BTreeMap::new(),
        entries: BTreeMap::new(),
        diags: Vec::new(),
        stack: Vec::new(),
        scripts: std::collections::BTreeSet::new(),
        facts: false,
    };
    r.load_rules_dir(&base.join(RULES_DIR));
    if let Some(p) = cfg_path.and_then(|p| p.canonicalize().ok()) {
        r.stack.push(p);
    }
    let origin = cfg_path
        .and_then(|p| p.file_name())
        .map_or_else(|| ".aptitude.yaml".to_string(), |n| n.to_string_lossy().into_owned());
    let cfg_file = cfg_path.map_or_else(|| PathBuf::from(&origin), |p| r.rel(p));
    r.apply_extends(&cfg.extends, &base, &cfg_file);
    r.apply_rules(&cfg.rules, &origin, &cfg_file);
    // `extends:` replaces the default `[aptitude:facts]`. A list that drops it (directly and
    // through every extended file) probably did so by accident; `extends: []` is deliberate.
    if !cfg.extends.is_empty() && !r.facts {
        let mut d = config_diag(&cfg_file, FACTS_OFF_NOTICE);
        d.severity = Severity::Info;
        r.diags.push(d);
    }

    let scripts = std::mem::take(&mut r.scripts);
    let resolved = r
        .entries
        .into_values()
        .filter_map(|e| {
            e.severity.map(|severity| {
                let params = if e.rule.name() == "budget" {
                    with_budget_block(e.params, &cfg.budget)
                } else {
                    e.params
                };
                let script = scripts.contains(e.rule.name());
                ResolvedRule { rule: e.rule, config: RuleConfig { severity, params, origin: e.origin }, script }
            })
        })
        .collect();
    (resolved, r.diags)
}

/// Mirror the top-level `budget:` block into the `budget` rule's params. Keys set under
/// `rules: budget:` win over the block.
fn with_budget_block(params: Value, budget: &crate::lint::config::BudgetConfig) -> Value {
    let mut map = match params {
        Value::Mapping(m) => m,
        _ => serde_yaml::Mapping::new(),
    };
    let block = [
        ("always_loaded", budget.always_loaded),
        ("per_file", budget.per_file),
        ("skill_body", budget.skill_body),
        ("skill_listing", budget.skill_listing),
    ];
    for (key, limit) in block {
        let k = Value::String(key.to_string());
        if let (Some(n), false) = (limit, map.contains_key(&k)) {
            map.insert(k, Value::Number(n.into()));
        }
    }
    if map.is_empty() { Value::Null } else { Value::Mapping(map) }
}

/// The `params` of a `rules:` map value (the map minus `severity`); `Null` if none.
fn params_of(v: &Value) -> Value {
    match v.as_mapping() {
        Some(m) => {
            let mut m = m.clone();
            m.remove("severity");
            if m.is_empty() {
                Value::Null
            } else {
                Value::Mapping(m)
            }
        }
        None => Value::Null,
    }
}

fn parse_severity(s: &str) -> Option<Severity> {
    match s {
        "error" => Some(Severity::Error),
        "warning" | "warn" => Some(Severity::Warning),
        "info" => Some(Severity::Info),
        _ => None,
    }
}

/// An `extends:` rule file: `extends:` and `rules:` (other keys ignored), or a single rule
/// definition.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RuleFile {
    extends: Vec<String>,
    rules: BTreeMap<String, Value>,
}

/// The per-name resolution state. `severity: None` = turned off.
struct Entry {
    rule: Arc<dyn Rule>,
    severity: Option<Severity>,
    params: Value,
    origin: String,
}

struct Resolver {
    root: PathBuf,
    builtins: Vec<Arc<dyn Rule>>,
    /// YAML/script rules defined so far, by name.
    defined: BTreeMap<String, Arc<dyn Rule>>,
    entries: BTreeMap<String, Entry>,
    diags: Vec<Diagnostic>,
    /// Canonical paths of config files being loaded (cycle detection).
    stack: Vec<PathBuf>,
    /// Names of the defined rules that are script rules.
    scripts: std::collections::BTreeSet<String>,
    /// `aptitude:facts` was expanded (directly or through an extended file).
    facts: bool,
}

impl Resolver {
    /// `path` relative to the repo root when it is beneath it.
    fn rel(&self, path: &Path) -> PathBuf {
        let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        canon(path)
            .strip_prefix(canon(&self.root))
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| path.to_path_buf())
    }

    fn error(&mut self, file: &Path, message: impl Into<String>) {
        self.diags.push(config_diag(file, message));
    }

    fn known(&self, name: &str) -> Option<Arc<dyn Rule>> {
        self.builtins
            .iter()
            .find(|r| r.name() == name)
            .cloned()
            .or_else(|| self.defined.get(name).cloned())
    }

    fn define(&mut self, key: Option<&str>, v: &Value, origin: &str, file: &Path) {
        match yaml_rule::compile(key, v, file.to_path_buf()) {
            Ok(d) => {
                let name = d.rule.name().to_string();
                if self.builtins.iter().any(|b| b.name() == name) {
                    self.error(file, format!("rule `{name}` redefines a built-in rule"));
                    return;
                }
                if v.get("command").is_some() {
                    self.scripts.insert(name.clone());
                } else {
                    self.scripts.remove(&name);
                }
                self.defined.insert(name.clone(), d.rule.clone());
                let severity = Some(d.rule.default_severity());
                self.entries.insert(name, Entry { rule: d.rule, severity, params: d.params, origin: origin.into() });
            }
            Err(msg) => self.error(file, msg),
        }
    }

    fn load_rules_dir(&mut self, dir: &Path) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("yaml" | "yml")))
            .collect();
        files.sort();
        for f in files {
            let rel = self.rel(&f);
            match std::fs::read_to_string(&f).map_err(|e| e.to_string()).and_then(|s| {
                serde_yaml::from_str::<Value>(&s).map_err(|e| e.to_string())
            }) {
                Ok(v) => self.define(None, &v, &rel.display().to_string(), &rel),
                Err(e) => self.error(&rel, format!("cannot load rule file: {e}")),
            }
        }
    }

    fn apply_extends(&mut self, extends: &[String], base: &Path, from: &Path) {
        for entry in extends {
            if presets::is_preset(entry) {
                match presets::expand(entry, &self.builtins) {
                    Some(rules) => {
                        self.facts |= entry == presets::FACTS;
                        for rule in rules {
                            self.entries.insert(
                                rule.name().to_string(),
                                Entry {
                                    severity: Some(rule.default_severity()),
                                    rule,
                                    params: Value::Null,
                                    origin: entry.clone(),
                                },
                            );
                        }
                    }
                    None => self.error(from, format!("unknown preset `{entry}` (known: {})", presets::ALL.join(", "))),
                }
            } else {
                self.load_file(&base.join(entry), entry, from);
            }
        }
    }

    fn load_file(&mut self, path: &Path, origin: &str, from: &Path) {
        let Ok(canon) = path.canonicalize() else {
            self.error(from, format!("extends: file `{origin}` not found"));
            return;
        };
        let rel = self.rel(&canon);
        if self.stack.contains(&canon) {
            self.error(from, format!("extends: cycle through `{origin}`"));
            return;
        }
        let value = match std::fs::read_to_string(&canon)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_yaml::from_str::<Value>(&s).map_err(|e| e.to_string()))
        {
            Ok(v) => v,
            Err(e) => return self.error(&rel, format!("cannot load `{origin}`: {e}")),
        };
        if yaml_rule::is_rule_def(&value) && value.get("rule").is_some() {
            return self.define(None, &value, origin, &rel);
        }
        let file: RuleFile = if value.is_null() {
            RuleFile::default()
        } else {
            match serde_yaml::from_value(value) {
                Ok(f) => f,
                Err(e) => return self.error(&rel, format!("invalid rule file `{origin}`: {e}")),
            }
        };
        self.stack.push(canon.clone());
        let base = canon.parent().unwrap_or(Path::new("")).to_path_buf();
        self.apply_extends(&file.extends, &base, &rel);
        self.apply_rules(&file.rules, origin, &rel);
        self.stack.pop();
    }

    fn apply_rules(&mut self, rules: &BTreeMap<String, Value>, origin: &str, file: &Path) {
        for (name, v) in rules {
            let is_builtin = self.builtins.iter().any(|b| b.name() == name);
            if !is_builtin && yaml_rule::is_rule_def(v) {
                self.define(Some(name), v, origin, file);
                continue;
            }
            let Some(rule) = self.known(name) else {
                self.error(file, format!("unknown rule `{name}`"));
                continue;
            };
            let prev = self.entries.remove(name);
            let prev_params = prev.as_ref().map(|e| e.params.clone()).unwrap_or(Value::Null);
            let default = rule.default_severity();
            // A map without `severity` keeps an enabled rule's severity.
            let kept = prev.as_ref().and_then(|e| e.severity).unwrap_or(default);
            let (severity, params) = match v {
                Value::String(s) if s == "off" => (None, prev_params),
                Value::String(s) if s == "on" => (Some(default), prev_params),
                Value::String(s) => match parse_severity(s) {
                    Some(sev) => (Some(sev), prev_params),
                    None => {
                        self.error(file, format!("rule `{name}`: unknown severity `{s}`"));
                        if let Some(p) = prev {
                            self.entries.insert(name.clone(), p);
                        }
                        continue;
                    }
                },
                Value::Bool(b) => (b.then_some(default), prev_params),
                Value::Null => (Some(default), prev_params),
                Value::Mapping(m) => {
                    let sev = match m.get("severity") {
                        None => Some(kept),
                        Some(Value::String(s)) if s == "off" => None,
                        Some(Value::String(s)) if parse_severity(s).is_some() => parse_severity(s),
                        Some(other) => {
                            self.error(file, format!("rule `{name}`: invalid severity {other:?}"));
                            Some(default)
                        }
                    };
                    let params = params_of(v);
                    (sev, if params.is_null() { prev_params } else { params })
                }
                other => {
                    self.error(file, format!("rule `{name}`: invalid setting {other:?}"));
                    if let Some(p) = prev {
                        self.entries.insert(name.clone(), p);
                    }
                    continue;
                }
            };
            self.entries.insert(name.clone(), Entry { rule, severity, params, origin: origin.to_string() });
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::lint::presets::{FACTS, SUGGESTED};

    /// A fake rule: one diagnostic per item (message = rendered params), or a panic.
    pub(crate) struct Fake {
        name: &'static str,
        presets: &'static [&'static str],
        panics: bool,
    }

    impl Fake {
        pub(crate) fn new(name: &'static str, presets: &[&'static str]) -> Self {
            Self { name, presets: Box::leak(presets.to_vec().into_boxed_slice()), panics: false }
        }
    }

    impl Rule for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn layer(&self) -> Layer {
            Layer::Fact
        }
        fn default_severity(&self) -> Severity {
            Severity::Warning
        }
        fn presets(&self) -> &'static [&'static str] {
            self.presets
        }
        fn description(&self) -> &'static str {
            "fake"
        }
        fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
            if self.panics {
                panic!("boom");
            }
            let params = serde_json::to_string(&ctx.rule.params).unwrap();
            ctx.model
                .items
                .iter()
                .map(|i| ctx.diag(self.name, Layer::Fact, i.source.clone(), i.lines.0, params.clone()))
                .collect()
        }
    }

    fn builtins() -> Vec<Arc<dyn Rule>> {
        vec![
            Arc::new(Fake::new("stale", &[FACTS])),
            Arc::new(Fake::new("budget", &[FACTS])),
            Arc::new(Fake::new("filler", &[SUGGESTED])),
            Arc::new(Fake::new("loner", &[])),
            Arc::new(Fake { name: "crashy", presets: &[], panics: true }),
        ]
    }

    fn cfg(yaml: &str) -> LintConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn names(rs: &[ResolvedRule]) -> Vec<(String, String, Severity)> {
        rs.iter().map(|r| (r.rule.name().to_string(), r.config.origin.clone(), r.config.severity)).collect()
    }

    fn t(n: &str, o: &str, s: Severity) -> (String, String, Severity) {
        (n.into(), o.into(), s)
    }

    fn model(root: &Path) -> SteeringModel {
        SteeringModel {
            version: 1,
            root: root.into(),
            sources: vec![],
            items: vec![
                crate::steering::Item {
                    id: "CLAUDE.md#/1".into(),
                    source: "CLAUDE.md".into(),
                    lines: (3, 3),
                    kind: crate::steering::ItemKind::Bullet,
                    section: vec![],
                    text: "never run `npm`".into(),
                    tokens: 1,
                    refs: vec![],
                },
                crate::steering::Item {
                    id: "a/CLAUDE.md#/1".into(),
                    source: "a/CLAUDE.md".into(),
                    lines: (1, 1),
                    kind: crate::steering::ItemKind::Bullet,
                    section: vec![],
                    text: "x".into(),
                    tokens: 1,
                    refs: vec![],
                },
            ],
        }
    }

    #[test]
    fn default_config_enables_facts() {
        let dir = tempfile::tempdir().unwrap();
        let (rs, d) = resolve(&LintConfig::default(), None, dir.path(), builtins());
        assert!(d.is_empty());
        assert_eq!(
            names(&rs),
            [t("budget", FACTS, Severity::Warning), t("stale", FACTS, Severity::Warning)]
        );
    }

    #[test]
    fn override_order_origin_off_and_params() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join(".aptitude.yaml");
        std::fs::write(
            dir.path().join("team.yaml"),
            "rules:\n  filler: { severity: info, phrases: [a] }\n  stale: error\n",
        )
        .unwrap();
        let c = cfg(
            "extends: [aptitude:facts, aptitude:suggested, ./team.yaml]\nrules:\n  budget: off\n  stale: { limit: 3 }\n  loner: info\n",
        );
        let (rs, d) = resolve(&c, Some(&cfg_path), dir.path(), builtins());
        assert!(d.is_empty(), "{d:?}");
        assert_eq!(
            names(&rs),
            [
                t("filler", "./team.yaml", Severity::Info),
                t("loner", ".aptitude.yaml", Severity::Info),
                t("stale", ".aptitude.yaml", Severity::Error),
            ]
        );
        assert_eq!(rs[0].config.params, serde_yaml::from_str::<Value>("phrases: [a]").unwrap());
        assert_eq!(rs[2].config.params, serde_yaml::from_str::<Value>("limit: 3").unwrap());

        // A later preset re-enables at the default.
        let c = cfg("extends: [./team.yaml, aptitude:facts]");
        let (rs, _) = resolve(&c, Some(&cfg_path), dir.path(), builtins());
        assert_eq!(names(&rs)[2], t("stale", FACTS, Severity::Warning));
    }

    #[test]
    fn extends_errors_and_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join(".aptitude.yaml");
        std::fs::write(dir.path().join("a.yaml"), "extends: [./b.yaml]\nrules: { loner: error }\n").unwrap();
        std::fs::write(dir.path().join("b.yaml"), "extends: [./a.yaml, aptitude:facts]\n").unwrap();
        let c = cfg("extends: [./a.yaml, ./missing.yaml, aptitude:nope]\nrules: { nosuch: error }");
        let (rs, d) = resolve(&c, Some(&cfg_path), dir.path(), builtins());
        let msgs: Vec<_> = d.iter().map(|d| d.message.as_str()).collect();
        assert!(msgs.iter().any(|m| m.contains("cycle")), "{msgs:?}");
        assert!(msgs.iter().any(|m| m.contains("not found")));
        assert!(msgs.iter().any(|m| m.contains("unknown preset")));
        assert!(msgs.iter().any(|m| m.contains("unknown rule `nosuch`")));
        assert!(d.iter().all(|d| d.rule == CONFIG_RULE && d.severity == Severity::Error));
        // Facts came from b.yaml (nested), loner from a.yaml.
        assert!(names(&rs).contains(&t("loner", "./a.yaml", Severity::Error)));
        assert!(names(&rs).contains(&t("stale", FACTS, Severity::Warning)));
    }

    #[test]
    fn notice_when_extends_drops_facts() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join(".aptitude.yaml");
        std::fs::write(dir.path().join("team.yaml"), "rules: { loner: info }\n").unwrap();
        std::fs::write(dir.path().join("base.yaml"), "extends: [aptitude:facts]\n").unwrap();
        let notices = |yaml: &str| {
            let (_, d) = resolve(&cfg(yaml), Some(&cfg_path), dir.path(), builtins());
            d.into_iter().filter(|d| d.message == FACTS_OFF_NOTICE).collect::<Vec<_>>()
        };
        let d = notices("extends: [aptitude:suggested, ./team.yaml]");
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].rule.as_str(), d[0].severity, d[0].line), (CONFIG_RULE, Severity::Info, 0));
        assert!(d[0].path.ends_with(".aptitude.yaml"), "{:?}", d[0].path);
        assert!(notices("extends: []").is_empty(), "an explicit empty list is deliberate");
        assert!(notices("rules: { loner: info }").is_empty(), "no extends: the default has facts");
        assert!(notices("extends: [./base.yaml]").is_empty(), "facts through an extended file");
        assert!(notices("extends: [aptitude:facts, ./team.yaml]").is_empty());
    }

    #[test]
    fn yaml_rules_from_dir_inline_and_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join(".aptitude.yaml");
        std::fs::create_dir_all(dir.path().join(RULES_DIR)).unwrap();
        std::fs::write(
            dir.path().join(RULES_DIR).join("bans.yaml"),
            "rule: no-bans\nmatch: \"never run `(.+)`\"\nmessage: \"make `{1}` a permission\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join(RULES_DIR).join("bad.yaml"), "rule: bad\nmatch: \"(\"\n").unwrap();
        let c = cfg("extends: []\nrules:\n  inline-x: { match: '^x$', severity: error }\n  no-bans: info\n");
        let res = lint_with_rules(&model(dir.path()), &c, Some(&cfg_path), None, &[], builtins()).unwrap();
        assert_eq!(
            res.rules_run,
            [t("inline-x", ".aptitude.yaml", Severity::Error), t("no-bans", ".aptitude.yaml", Severity::Info)]
        );
        let got: Vec<_> = res.diagnostics.iter().map(|d| (d.rule.as_str(), d.path.to_str().unwrap(), d.message.as_str())).collect();
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(got[0].0, CONFIG_RULE);
        assert_eq!(got[0].1, ".aptitude/rules/bad.yaml");
        assert!(got[0].2.contains("invalid regex"));
        assert_eq!(got[1], ("no-bans", "CLAUDE.md", "make `npm` a permission"));
        assert_eq!(got[2].0, "inline-x");
    }

    #[test]
    fn lint_runs_sorts_catches_panics_and_filters() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg("rules: { crashy: error, budget: { severity: error, max: 1 } }");
        let res = lint_with_rules(&model(dir.path()), &c, None, None, &[], builtins()).unwrap();
        let got: Vec<_> = res.diagnostics.iter().map(|d| (d.path.to_str().unwrap(), d.line, d.rule.as_str())).collect();
        assert_eq!(
            got,
            [
                ("", 0, "crashy"),
                ("CLAUDE.md", 3, "budget"),
                ("CLAUDE.md", 3, "stale"),
                ("a/CLAUDE.md", 1, "budget"),
                ("a/CLAUDE.md", 1, "stale"),
            ]
        );
        assert!(res.diagnostics[0].message.contains("boom"));
        assert_eq!(res.diagnostics[0].severity, Severity::Error);
        assert_eq!(res.diagnostics[1].message, r#"{"max":1}"#);
        assert_eq!(res.counts(), (3, 2, 0));

        // --rule: only that rule; a disabled built-in gets enabled.
        let res = lint_with_rules(&model(dir.path()), &c, None, None, &["loner".into()], builtins()).unwrap();
        assert_eq!(res.rules_run, [t("loner", "--rule", Severity::Warning)]);
        assert_eq!(res.diagnostics.len(), 2);

        let mut res = lint_with_rules(&model(dir.path()), &LintConfig::default(), None, None, &[], builtins()).unwrap();
        res.retain_paths(&["a".into()]);
        assert!(res.diagnostics.iter().all(|d| d.path.starts_with("a")));
        assert_eq!(res.diagnostics.len(), 2);
    }

    #[test]
    fn script_rule_via_config() {
        let dir = tempfile::tempdir().unwrap();
        let c = cfg(
            "extends: []\nrules:\n  my-script:\n    command: \"echo '{\\\"path\\\":\\\"CLAUDE.md\\\",\\\"line\\\":2,\\\"message\\\":\\\"hi\\\"}'\"\n",
        );
        let res = lint_with_rules(&model(dir.path()), &c, None, None, &[], builtins()).unwrap();
        assert_eq!(res.diagnostics.len(), 1, "{:?}", res.diagnostics);
        assert_eq!(res.diagnostics[0].message, "hi");
        assert!(res.diagnostics[0].origin.starts_with("script:echo"));

        // Hook mode: script rules never run.
        let res = run(&model(dir.path()), None, &c, None, None, &[], builtins(), true).unwrap();
        assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
        assert!(res.rules_run.iter().all(|(n, _, _)| n != "my-script"));
    }
}
