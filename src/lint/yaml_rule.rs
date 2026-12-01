//! YAML-defined lint rules: a regex over item text (`match`) or reference values
//! (`match_ref`), a message with `{0}`, `{1}`… capture substitution, and an optional typed fix.
//! `require: <regex>` inverts the check: an item that passes the filters (and `match`, if
//! given) is reported when its text does NOT match `require`. With `require` alone, `{0}` is
//! the item text's first line.
//! A definition with `command:` is a script rule instead (see [`super::script_rule`]).
//!
//! ```yaml
//! rule: no-prose-bans
//! match: "never run `(.+)`"
//! in: [claude_md, ".claude/rules/**"]   # source kinds (snake_case) or path globs
//! kind: [bullet, paragraph]             # item kinds
//! message: "make `{1}` a permission rule instead"
//! severity: warning                     # default warning
//! layer: opinion                        # default opinion
//! fix: to-permission                    # remove | to-permission | {move: db/CLAUDE.md}
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use regex::{Captures, Regex};
use serde::Deserialize;
use serde_yaml::Value;

use super::diagnostic::{Ctx, Diagnostic, Edit, Layer, Rule, Severity};
use super::script_rule::ScriptRule;
use crate::steering::{Item, ItemKind, SourceKind, SteeringModel};

/// A single value or a list of them.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> OneOrMany<T> {
    fn into_vec(self) -> Vec<T> {
        match self {
            OneOrMany::One(t) => vec![t],
            OneOrMany::Many(v) => v,
        }
    }
}

/// The schema of a YAML (or script) rule definition.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleDef {
    rule: Option<String>,
    #[serde(rename = "match")]
    match_text: Option<String>,
    match_ref: Option<String>,
    require: Option<String>,
    #[serde(rename = "in")]
    in_: Option<OneOrMany<String>>,
    kind: Option<OneOrMany<ItemKind>>,
    message: Option<String>,
    severity: Option<Severity>,
    layer: Option<Layer>,
    fix: Option<Value>,
    description: Option<String>,
    command: Option<String>,
    timeout_secs: Option<u64>,
    params: Option<Value>,
}

/// Keys that mark a `rules:` map value as a rule definition rather than an override.
const DEF_KEYS: &[&str] = &["rule", "match", "match_ref", "require", "command"];

/// True if `v` is a mapping that defines a rule (has `rule`, `match`, `match_ref`, `require`
/// or `command`).
pub fn is_rule_def(v: &Value) -> bool {
    v.as_mapping().is_some_and(|m| DEF_KEYS.iter().any(|k| m.contains_key(*k)))
}

/// A compiled rule definition.
pub struct Defined {
    /// The rule (a [`YamlRule`] or a [`ScriptRule`]).
    pub rule: Arc<dyn Rule>,
    /// Default params from the definition's `params:` (`Null` if none).
    pub params: Value,
}

/// Compile a rule definition. `name` is the `rules:` key it was defined under (if inline);
/// otherwise the definition's `rule:` field names it. `def_path` is the repo-relative file
/// it came from (used as the path of script-error diagnostics). Errors are human messages.
pub fn compile(name: Option<&str>, value: &Value, def_path: PathBuf) -> Result<Defined, String> {
    let def: RuleDef =
        serde_yaml::from_value(value.clone()).map_err(|e| format!("invalid rule definition: {e}"))?;
    let name = match (name, def.rule.as_deref()) {
        (Some(key), Some(r)) if key != r => {
            return Err(format!("rule key `{key}` does not match its `rule: {r}`"))
        }
        (Some(n), _) | (None, Some(n)) => n.to_string(),
        (None, None) => return Err("rule definition has no `rule:` name".into()),
    };
    let severity = def.severity.unwrap_or(Severity::Warning);
    let layer = def.layer.unwrap_or(Layer::Opinion);
    let params = def.params.clone().unwrap_or(Value::Null);
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };

    if let Some(command) = def.command {
        if def.match_text.is_some() || def.match_ref.is_some() || def.require.is_some() {
            return Err(format!(
                "rule `{name}`: `command` cannot be combined with `match`, `match_ref` or `require`"
            ));
        }
        let description = def.description.unwrap_or_else(|| format!("script rule `{command}`"));
        let rule = ScriptRule::new(
            leak(name),
            leak(description),
            layer,
            severity,
            command,
            def.timeout_secs,
            def_path,
        );
        return Ok(Defined { rule: Arc::new(rule), params });
    }

    let require = def.require.as_deref().map(|re| regex(&name, re)).transpose()?;
    let target = match (def.match_text, def.match_ref, require) {
        (Some(_), Some(_), _) => {
            return Err(format!("rule `{name}`: use either `match` or `match_ref`, not both"))
        }
        (None, Some(_), Some(_)) => {
            return Err(format!(
                "rule `{name}`: `require` checks item text; combine it with `match`, not `match_ref`"
            ))
        }
        (None, None, None) => {
            return Err(format!(
                "rule `{name}`: needs `match`, `match_ref`, `require` or `command`"
            ))
        }
        (Some(re), None, require) => Target::Text(regex(&name, &re)?, require),
        (None, Some(re), None) => Target::Ref(regex(&name, &re)?),
        (None, None, Some(req)) => Target::Require(req),
    };
    let in_ = def
        .in_
        .map(OneOrMany::into_vec)
        .unwrap_or_default()
        .into_iter()
        .map(|s| InFilter::parse(&name, &s))
        .collect::<Result<Vec<_>, _>>()?;
    let fix = def.fix.as_ref().map(|v| FixSpec::parse(&name, v)).transpose()?;
    let message = def.message.unwrap_or_else(|| match &target {
        Target::Require(re) => format!("`{{0}}` does not match `{}`", re.as_str()),
        Target::Text(_, Some(re)) => format!("matched `{{0}}` but not `{}`", re.as_str()),
        _ => "matched `{0}`".to_string(),
    });
    let description = def.description.unwrap_or_else(|| message.clone());
    let rule = YamlRule {
        name: leak(name),
        description: leak(description),
        layer,
        severity,
        target,
        in_,
        kinds: def.kind.map(OneOrMany::into_vec),
        message,
        fix,
    };
    Ok(Defined { rule: Arc::new(rule), params })
}

fn regex(name: &str, re: &str) -> Result<Regex, String> {
    Regex::new(re).map_err(|e| format!("rule `{name}`: invalid regex `{re}`: {e}"))
}

/// What a YAML rule matches against.
enum Target {
    /// Item text, optionally with a `require` the matching item's text must also satisfy
    /// (reported when it does not).
    Text(Regex, Option<Regex>),
    /// Each reference's value.
    Ref(Regex),
    /// `require` alone: report items whose text does not match.
    Require(Regex),
}

/// One `in:` entry.
enum InFilter {
    Kind(SourceKind),
    Glob(glob::Pattern),
}

impl InFilter {
    fn parse(name: &str, s: &str) -> Result<Self, String> {
        if let Ok(k) = serde_yaml::from_value::<SourceKind>(Value::String(s.to_string())) {
            return Ok(InFilter::Kind(k));
        }
        glob::Pattern::new(s)
            .map(InFilter::Glob)
            .map_err(|e| format!("rule `{name}`: invalid `in` glob `{s}`: {e}"))
    }
}

/// A YAML rule's `fix:`.
#[derive(Debug, Clone, PartialEq)]
enum FixSpec {
    Remove,
    ToPermission,
    Move(PathBuf),
}

impl FixSpec {
    fn parse(name: &str, v: &Value) -> Result<Self, String> {
        match v {
            Value::String(s) if s == "remove" => Ok(FixSpec::Remove),
            Value::String(s) if s == "to-permission" || s == "to_permission" => {
                Ok(FixSpec::ToPermission)
            }
            Value::Mapping(m) if m.len() == 1 => match m.get("move").and_then(Value::as_str) {
                Some(to) => Ok(FixSpec::Move(PathBuf::from(to))),
                None => Err(format!("rule `{name}`: unknown fix {v:?}")),
            },
            _ => Err(format!(
                "rule `{name}`: `fix` must be `remove`, `to-permission` or `{{move: <path>}}`"
            )),
        }
    }
}

/// A compiled pattern rule.
pub struct YamlRule {
    name: &'static str,
    description: &'static str,
    layer: Layer,
    severity: Severity,
    target: Target,
    in_: Vec<InFilter>,
    kinds: Option<Vec<ItemKind>>,
    message: String,
    fix: Option<FixSpec>,
}

impl YamlRule {
    fn applies(&self, model: &SteeringModel, item: &Item) -> bool {
        if let Some(kinds) = &self.kinds {
            if !kinds.contains(&item.kind) {
                return false;
            }
        }
        if self.in_.is_empty() {
            return true;
        }
        let kind = model.source(&item.source).map(|s| s.kind);
        self.in_.iter().any(|f| match f {
            InFilter::Kind(k) => kind == Some(*k),
            InFilter::Glob(g) => g.matches_path(&item.source),
        })
    }

    fn diag(&self, ctx: &Ctx, item: &Item, line: u32, caps: &Captures) -> Diagnostic {
        self.diag_with(ctx, item, line, &|n| caps.get(n).map(|m| m.as_str()))
    }

    /// As [`Self::diag`], with group `n` given by `group` (for `require`-only rules, which have
    /// no captures: group 0 is the item's first line).
    fn diag_with<'a>(
        &self,
        ctx: &Ctx,
        item: &Item,
        line: u32,
        group: &dyn Fn(usize) -> Option<&'a str>,
    ) -> Diagnostic {
        let message = substitute_with(&self.message, group);
        let mut d = ctx.diag(self.name, self.layer, item.source.clone(), line, message);
        d.item_id = Some(item.id.clone());
        if let Some(fix) = &self.fix {
            let id = item.id.clone();
            d.fixes.push(match fix {
                FixSpec::Remove => Edit::Remove { item: id },
                FixSpec::Move(to) => Edit::Move { item: id, to: to.clone() },
                FixSpec::ToPermission => Edit::ToPermission {
                    item: id,
                    pattern: group(1).or_else(|| group(0)).unwrap_or("").to_string(),
                },
            });
        }
        d
    }
}

/// Replace `{n}` in `template` with capture group `n` (empty if it did not participate).
pub fn substitute(template: &str, caps: &Captures) -> String {
    substitute_with(template, &|n| caps.get(n).map(|m| m.as_str()))
}

/// Replace `{n}` in `template` with `group(n)` (empty if `None`).
fn substitute_with<'a>(template: &str, group: &dyn Fn(usize) -> Option<&'a str>) -> String {
    static PLACEHOLDER: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = PLACEHOLDER.get_or_init(|| Regex::new(r"\{(\d+)\}").unwrap());
    re.replace_all(template, |c: &Captures| {
        let n: usize = c[1].parse().unwrap_or(usize::MAX);
        group(n).unwrap_or("").to_string()
    })
    .into_owned()
}

impl Rule for YamlRule {
    fn name(&self) -> &'static str {
        self.name
    }
    fn layer(&self) -> Layer {
        self.layer
    }
    fn default_severity(&self) -> Severity {
        self.severity
    }
    fn presets(&self) -> &'static [&'static str] {
        &[]
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let mut out = Vec::new();
        for item in ctx.model.items.iter().filter(|i| self.applies(ctx.model, i)) {
            match &self.target {
                Target::Text(re, require) => {
                    if let Some(caps) = re.captures(&item.text) {
                        if require.as_ref().is_some_and(|req| req.is_match(&item.text)) {
                            continue;
                        }
                        let start = caps.get(0).map_or(0, |m| m.start());
                        let offset = item.text[..start].matches('\n').count() as u32;
                        out.push(self.diag(ctx, item, item.lines.0 + offset, &caps));
                    }
                }
                Target::Require(req) => {
                    if !req.is_match(&item.text) {
                        let first = item.text.lines().next().unwrap_or("");
                        let group = |n: usize| (n == 0).then_some(first);
                        out.push(self.diag_with(ctx, item, item.lines.0, &group));
                    }
                }
                Target::Ref(re) => {
                    for r in &item.refs {
                        if let Some(caps) = re.captures(&r.value) {
                            out.push(self.diag(ctx, item, r.line, &caps));
                        }
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::RuleConfig;
    use crate::steering::{Load, Ref, RefKind, Resolved, Source};
    use std::path::Path;

    fn model() -> SteeringModel {
        let item = |id: &str, src: &str, lines, kind, text: &str, refs| Item {
            id: id.into(),
            source: src.into(),
            lines,
            kind,
            section: vec![],
            text: text.into(),
            tokens: 1,
            refs,
        };
        let src = |p: &str, kind| Source {
            path: p.into(),
            kind,
            load: Load::Always,
            tokens: 1,
            frontmatter: None,
            skill: None,
        };
        SteeringModel {
            version: 1,
            root: "/nonexistent".into(),
            sources: vec![src("CLAUDE.md", SourceKind::ClaudeMd), src(".claude/skills/x/SKILL.md", SourceKind::Skill)],
            items: vec![
                item("c#a", "CLAUDE.md", (3, 4), ItemKind::Bullet, "- Use pnpm.\n  never run `npm install`", vec![]),
                item("c#b", "CLAUDE.md", (6, 6), ItemKind::Paragraph, "never run `yarn`", vec![]),
                item(
                    "s#a",
                    ".claude/skills/x/SKILL.md",
                    (2, 2),
                    ItemKind::Bullet,
                    "never run `rm`; see scripts/old.sh",
                    vec![Ref {
                        kind: RefKind::Script,
                        value: "scripts/old.sh".into(),
                        line: 2,
                        in_fence: false,
                        qualifier: None,
                        resolved: Resolved::Missing,
                    }],
                ),
            ],
        }
    }

    fn run(yaml: &str) -> Vec<Diagnostic> {
        let v: Value = serde_yaml::from_str(yaml).unwrap();
        let d = compile(None, &v, "rules.yaml".into()).unwrap();
        let m = model();
        let rc = RuleConfig { severity: d.rule.default_severity(), params: Value::Null, origin: "o.yaml".into() };
        d.rule.check(&Ctx { model: &m, rule: &rc, root: Path::new("/nonexistent"), coverage: None, base: None })
    }

    #[test]
    fn match_with_captures_and_fix() {
        let ds = run("rule: no-bans\nmatch: \"never run `(\\\\w+)\"\nmessage: \"make `{1}` a permission ({0})\"\nfix: to-permission");
        assert_eq!(ds.len(), 3);
        assert_eq!(ds[0].line, 4, "line of the match inside a multi-line item");
        assert_eq!(ds[0].message, "make `npm` a permission (never run `npm)");
        assert_eq!(ds[0].item_id.as_deref(), Some("c#a"));
        assert_eq!(ds[0].fixes, vec![Edit::ToPermission { item: "c#a".into(), pattern: "npm".into() }]);
        assert_eq!(ds[0].severity, Severity::Warning);
        assert_eq!(ds[0].layer, Layer::Opinion);
        assert_eq!(ds[0].origin, "o.yaml");
    }

    #[test]
    fn in_and_kind_filters() {
        let ds = run("rule: r\nmatch: never\nin: [claude_md]\nkind: paragraph");
        assert_eq!(ds.iter().map(|d| d.item_id.clone().unwrap()).collect::<Vec<_>>(), ["c#b"]);
        let ds = run("rule: r\nmatch: never\nin: \".claude/skills/**\"\nfix: remove");
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].fixes, vec![Edit::Remove { item: "s#a".into() }]);
        let ds = run("rule: r\nmatch: never\nin: skill\nfix: {move: db/CLAUDE.md}\nseverity: error\nlayer: fact");
        assert_eq!(ds[0].fixes, vec![Edit::Move { item: "s#a".into(), to: "db/CLAUDE.md".into() }]);
        assert_eq!(ds[0].layer, Layer::Fact);
    }

    #[test]
    fn match_ref() {
        let ds = run("rule: r\nmatch_ref: \"^scripts/(.*)$\"\nmessage: \"script {1}\"");
        assert_eq!(ds.len(), 1);
        assert_eq!((ds[0].message.as_str(), ds[0].line), ("script old.sh", 2));
    }

    #[test]
    fn require_only() {
        // Every CLAUDE.md item must mention pnpm; c#b does not.
        let ds = run("rule: r\nrequire: pnpm\nin: claude_md\nmessage: \"no pnpm: {0}|{1}\"");
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].item_id.as_deref(), Some("c#b"));
        assert_eq!((ds[0].message.as_str(), ds[0].line), ("no pnpm: never run `yarn`|", 6));
        // Default message names the first line and the pattern; fix: remove still works.
        let ds = run("rule: r\nrequire: yarn\nin: claude_md\nfix: remove");
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].message, "`- Use pnpm.` does not match `yarn`");
        assert_eq!(ds[0].fixes, vec![Edit::Remove { item: "c#a".into() }]);
        let v: Value = serde_yaml::from_str("require: x").unwrap();
        assert!(is_rule_def(&v));
    }

    #[test]
    fn match_and_require() {
        // Items with "never run `x`" must also carry a "; see" pointer; only the `rm` one does,
        // so the other two are reported at the line of the match.
        let ds = run("rule: r\nmatch: 'never run `(\\w+)'\nrequire: \"; see\"\nmessage: \"{1} lacks a pointer\"");
        let got: Vec<_> = ds.iter().map(|d| (d.item_id.clone().unwrap(), d.line, d.message.clone())).collect();
        assert_eq!(
            got,
            [("c#a".into(), 4, "npm lacks a pointer".into()), ("c#b".into(), 6, "yarn lacks a pointer".into())]
        );
        // The PRD example shape: match selects, require checks.
        let ds = run("rule: r\nmatch: '^- Use'\nrequire: '^- Use (pnpm|npm)'");
        assert!(ds.is_empty());
        let ds = run("rule: r\nmatch: '^- Use'\nrequire: '^- Use yarn'");
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].message, "matched `- Use` but not `^- Use yarn`");
    }

    #[test]
    fn schema_errors() {
        let err = |y: &str| {
            let v: Value = serde_yaml::from_str(y).unwrap();
            compile(None, &v, "r.yaml".into()).err().unwrap()
        };
        assert!(err("rule: r\nmatch: \"(\"").contains("invalid regex"));
        assert!(err("rule: r\nmatch: a\nmatch_ref: b").contains("not both"));
        assert!(err("rule: r\nmessage: x").contains("needs"));
        assert!(err("rule: r\nrequire: \"(\"").contains("invalid regex"));
        assert!(err("rule: r\nmatch: a\nrequire: \"[\"").contains("invalid regex"));
        assert!(err("rule: r\nmatch_ref: a\nrequire: b").contains("not `match_ref`"));
        assert!(err("rule: r\ncommand: x\nrequire: b").contains("cannot be combined"));
        assert!(err("match: a").contains("no `rule:`"));
        assert!(err("rule: r\nmatch: a\nbogus: 1").contains("invalid rule definition"));
        assert!(err("rule: r\nmatch: a\nfix: explode").contains("fix"));
        let v: Value = serde_yaml::from_str("rule: a\nmatch: x").unwrap();
        assert!(compile(Some("b"), &v, "r".into()).is_err());
        assert!(compile(Some("a"), &v, "r".into()).is_ok());
        assert!(is_rule_def(&v) && !is_rule_def(&serde_yaml::from_str("severity: info").unwrap()));
    }
}
