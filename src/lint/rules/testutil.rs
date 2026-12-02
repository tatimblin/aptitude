//! Hand-built steering models for rule unit tests (independent of the real parser).

use std::path::{Path, PathBuf};

use crate::lint::diagnostic::{Ctx, Diagnostic, Rule, RuleConfig};
use crate::steering::{
    fnv1a32, Coverage, Item, ItemKind, Load, Ref, RefKind, Resolved, Source, SourceKind,
    SteeringModel,
};

/// Builds a [`SteeringModel`] rooted at a directory.
pub struct ModelBuilder {
    model: SteeringModel,
}

impl ModelBuilder {
    pub fn new(root: &Path) -> Self {
        Self {
            model: SteeringModel {
                version: SteeringModel::VERSION,
                root: root.to_path_buf(),
                sources: Vec::new(),
                items: Vec::new(),
            },
        }
    }

    /// Add a source; `kind` decides the default load (`ClaudeMd` → Always, `Skill` → OnInvoke,
    /// `SkillFile` → OnDemand, otherwise Always).
    pub fn source(mut self, path: &str, kind: SourceKind) -> Self {
        let load = match kind {
            SourceKind::Skill => Load::OnInvoke { listed_tokens: 0 },
            SourceKind::SkillFile => Load::OnDemand,
            _ => Load::Always,
        };
        self.model.sources.push(Source {
            path: path.into(),
            kind,
            load,
            tokens: 0,
            frontmatter: None,
            skill: None,
        });
        self
    }

    /// Add a skill's `SKILL.md` (`<dir>/SKILL.md`, skill name = last component of `dir`).
    pub fn skill(self, dir: &str) -> Self {
        let name = Path::new(dir)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        self.source(&format!("{dir}/SKILL.md"), SourceKind::Skill)
            .owned_by(&name)
    }

    /// Add a file of skill `dir` (`rel` relative to the skill dir).
    pub fn skill_file(self, dir: &str, rel: &str) -> Self {
        let name = Path::new(dir)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        self.source(&format!("{dir}/{rel}"), SourceKind::SkillFile)
            .owned_by(&name)
    }

    /// Set the owning skill of the last source.
    pub fn owned_by(mut self, skill: &str) -> Self {
        self.last().skill = Some(skill.into());
        self
    }

    pub fn load(mut self, load: Load) -> Self {
        self.last().load = load;
        self
    }

    pub fn tokens(mut self, tokens: u32) -> Self {
        self.last().tokens = tokens;
        self
    }

    pub fn frontmatter(mut self, fm: serde_json::Value) -> Self {
        self.last().frontmatter = Some(fm);
        self
    }

    fn last(&mut self) -> &mut Source {
        self.model.sources.last_mut().expect("add a source first")
    }

    /// Add an item to the last source.
    pub fn item(self, kind: ItemKind, line: u32, text: &str) -> Self {
        self.item_refs(kind, line, text, vec![])
    }

    /// Add an item with refs to the last source. Lines span the text's line count.
    pub fn item_refs(mut self, kind: ItemKind, line: u32, text: &str, refs: Vec<Ref>) -> Self {
        let source: PathBuf = self.last().path.clone();
        let end = line + text.lines().count().max(1) as u32 - 1;
        let n = self
            .model
            .items
            .iter()
            .filter(|i| i.source == source && i.text == text)
            .count();
        let mut id = format!("{}#/{:08x}", source.display(), fnv1a32(text.as_bytes()));
        if n > 0 {
            id.push_str(&format!(".{}", n + 1));
        }
        self.model.items.push(Item {
            id,
            source,
            lines: (line, end),
            kind,
            section: vec![],
            text: text.into(),
            tokens: (text.len() as u32).div_ceil(4),
            refs,
        });
        self
    }

    pub fn build(self) -> SteeringModel {
        self.model
    }
}

/// A ref, unfenced and unqualified.
pub fn rf(kind: RefKind, value: &str, line: u32, resolved: Resolved) -> Ref {
    Ref {
        kind,
        value: value.into(),
        line,
        in_fence: false,
        qualifier: None,
        resolved,
    }
}

/// Write `content` to `root/rel`, creating parent directories.
pub fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// Run `rule` over `model` with its default severity and `params` (YAML; "" = none).
pub fn run(rule: &dyn Rule, model: &SteeringModel, params: &str) -> Vec<Diagnostic> {
    run_cov(rule, model, params, None)
}

/// As [`run`], with coverage.
pub fn run_cov(
    rule: &dyn Rule,
    model: &SteeringModel,
    params: &str,
    coverage: Option<&Coverage>,
) -> Vec<Diagnostic> {
    run_full(rule, model, params, coverage, rule.default_severity())
}

/// As [`run`], with the severity set by config.
pub fn run_sev(
    rule: &dyn Rule,
    model: &SteeringModel,
    params: &str,
    severity: crate::lint::diagnostic::Severity,
) -> Vec<Diagnostic> {
    run_full(rule, model, params, None, severity)
}

fn run_full(
    rule: &dyn Rule,
    model: &SteeringModel,
    params: &str,
    coverage: Option<&Coverage>,
    severity: crate::lint::diagnostic::Severity,
) -> Vec<Diagnostic> {
    let rc = RuleConfig {
        severity,
        params: if params.is_empty() {
            serde_yaml::Value::Null
        } else {
            serde_yaml::from_str(params).unwrap()
        },
        origin: "test".into(),
    };
    let ctx = Ctx {
        model,
        rule: &rc,
        root: &model.root,
        coverage,
        base: None,
    };
    rule.check(&ctx)
}

/// Run `rule` with a base model (diff rules).
pub fn run_base(rule: &dyn Rule, base: &SteeringModel, model: &SteeringModel, params: &str) -> Vec<Diagnostic> {
    let rc = RuleConfig {
        severity: rule.default_severity(),
        params: if params.is_empty() { serde_yaml::Value::Null } else { serde_yaml::from_str(params).unwrap() },
        origin: "test".into(),
    };
    rule.check(&Ctx { model, rule: &rc, root: &model.root, coverage: None, base: Some(base) })
}

/// Build models of two trees written from `(path, content)` lists: `(base dir, head dir, base, head)`.
pub fn two_trees(
    base: &[(&str, &str)],
    head: &[(&str, &str)],
) -> (tempfile::TempDir, tempfile::TempDir, SteeringModel, SteeringModel) {
    let b = tempfile::tempdir().unwrap();
    let h = tempfile::tempdir().unwrap();
    for (p, c) in base {
        write(b.path(), p, c);
    }
    for (p, c) in head {
        write(h.path(), p, c);
    }
    let bm = crate::steering::build(b.path(), &Default::default()).unwrap();
    let hm = crate::steering::build(h.path(), &Default::default()).unwrap();
    (b, h, bm, hm)
}
