//! Building the profile: the steering model's static view (sources, load mode, tokens) plus,
//! when sessions were read, what they measured. Counts only: nothing here judges whether a
//! number is good or bad.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use super::session::{Call, LoadHow, Origin, Session};
use crate::attribute::shown;
use crate::command::{Script, Scoped};
use crate::fluent::shell_reads::bash_reads;
use crate::paths::{normalize_lexical, relativize_with, workdir_forms};
use crate::steering::{Load, SkillDir, Source, SourceKind, SteeringModel};
use crate::trigger::detect::skill_matches;

/// Profile format version.
pub const VERSION: u32 = 2;

/// The whole profile: a summary, not the item model (`aptitude lint` owns items).
#[derive(Debug, Clone, Serialize)]
pub struct Profile {
    /// Format version ([`VERSION`]).
    pub version: u32,
    /// Repo root.
    pub root: PathBuf,
    /// Session counts (all zero for the static view).
    pub sessions: SessionCounts,
    /// Where sessions were read from.
    pub gathered: super::collect::Gathered,
    /// What loads into every session.
    pub totals: Totals,
    /// Non-skill steering files (CLAUDE.md, rules, AGENTS.md, settings), plus files from
    /// outside the repo that the sessions show loading.
    pub sources: Vec<SourceRow>,
    /// The repo's skills, plus any other skill the sessions invoked.
    pub skills: Vec<SkillRow>,
    /// Skills listed in some session but neither in the repo nor invoked (not in `skills`).
    pub other_listed: usize,
    /// Files of the repo's skills opened after an invocation, per skill invoked at least once.
    pub skill_files: Vec<SkillFiles>,
}

/// How many sessions were read.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionCounts {
    /// User sessions.
    pub user: usize,
    /// aptitude runs.
    pub runs: usize,
    /// Sessions in other projects that invoked this repo's skills (`--installed`).
    #[serde(skip_serializing_if = "is_zero")]
    pub installed: usize,
    /// All of them.
    pub total: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Tokens loaded into every session, from the model.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Totals {
    /// `from_files + from_listings`.
    pub always_loaded: u32,
    /// Always-loaded files.
    pub from_files: u32,
    /// Skill listing entries (name + description).
    pub from_listings: u32,
}

/// One steering file.
#[derive(Debug, Clone, Serialize)]
pub struct SourceRow {
    /// Repo-relative path, `~/...` for home files, `workspace:...` for run-workspace files,
    /// or the absolute path as logged.
    pub source: String,
    /// Source kind from the model; `None` outside the repo.
    pub kind: Option<String>,
    /// Declared load mode from the model; `None` outside the repo.
    pub load: Option<String>,
    /// Memory type from the log (`Project`, `User`, `AutoMem`, ...), first seen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_type: Option<String>,
    /// Estimated tokens: the model's estimate, or the largest measured load outside the repo.
    pub tokens: u32,
    /// Measured loads, when sessions were read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured: Option<LoadUse>,
}

/// How often a steering file loaded.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LoadUse {
    /// Sessions in which it loaded at least once.
    pub sessions_loaded: usize,
    /// Sessions in which it loaded at startup (`instructions`).
    pub sessions_startup: usize,
    /// Times it entered context (re-attachments after compaction count again).
    pub loads: usize,
    /// Where the measured loads disagree with the declared mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disagreement: Option<String>,
}

/// One skill.
#[derive(Debug, Clone, Serialize)]
pub struct SkillRow {
    /// Skill name (bare, or `plugin:name` for skills not in the repo).
    pub skill: String,
    /// A skill of this repo.
    pub in_repo: bool,
    /// Tokens of the listing entry (loaded in every session); `None` outside the repo.
    pub listing_tokens: Option<u32>,
    /// Tokens of SKILL.md (loaded on invoke); `None` outside the repo.
    pub body_tokens: Option<u32>,
    /// Markdown files besides SKILL.md (loaded on demand).
    pub md_files: usize,
    /// Their tokens.
    pub md_tokens: u32,
    /// Other files (scripts, assets).
    pub other_files: usize,
    /// Measured use, when sessions were read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured: Option<SkillUse>,
}

/// How a skill was listed and invoked.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SkillUse {
    /// Sessions whose skill listing named it.
    pub listed_sessions: usize,
    /// Sessions in which it was invoked.
    pub invoked_sessions: usize,
    /// Skill tool calls invoking it.
    pub invocations: usize,
    /// Sessions in which it was the first skill invoked.
    pub invoked_first: usize,
    /// Median estimated tokens of the injected body, if any injection was seen.
    pub injected_tokens: Option<u32>,
    /// Sum of the median injected tokens of `then_invoked`, weighted by count, per
    /// invocation of this skill.
    pub transitive_tokens: Option<u32>,
    /// Skills invoked later in the same turn, with counts (transitive cost).
    pub then_invoked: BTreeMap<String, usize>,
    /// Trigger runs for this skill (ledger) in which another skill fired, with counts.
    pub trigger_competitors: BTreeMap<String, usize>,
}

/// The files of one repo skill.
#[derive(Debug, Clone, Serialize)]
pub struct SkillFiles {
    /// Skill name.
    pub skill: String,
    /// Repo-relative skill directory.
    pub dir: String,
    /// Invocations measured.
    pub invocations: usize,
    /// One row per file, opened ones first. SKILL.md is injected on invoke, so it appears
    /// only when a turn also opened it; `__pycache__` and `*.pyc` never appear.
    pub files: Vec<FileRow>,
}

/// One file of a skill.
#[derive(Debug, Clone, Serialize)]
pub struct FileRow {
    /// Repo-relative path.
    pub path: String,
    /// Invocations whose turn opened it.
    pub opened: usize,
    /// Invocations in which it was the first of the skill's files opened.
    pub first_opened: usize,
    /// How it was opened: `Read`, `Grep`, `Bash-read`, `Bash-exec`, with counts.
    pub via: BTreeMap<String, usize>,
}

/// Inputs besides the sessions.
pub struct Context<'a> {
    /// Repo root (canonical).
    pub root: &'a Path,
    /// The steering model.
    pub model: &'a SteeringModel,
    /// The repo's skills.
    pub skills: &'a [SkillDir],
    /// Run ledger records (for trigger competitors).
    pub ledger: &'a [crate::ledger::RunRecord],
}

/// Declared load mode as shown in the profile.
pub fn load_str(l: &Load) -> String {
    match l {
        Load::Always => "always".into(),
        Load::OnRead { dir } => format!("on_read {}/", dir.display()),
        Load::PathGlob { globs } => format!("path_glob {}", globs.join(",")),
        Load::OnInvoke { .. } => "on_invoke".into(),
        Load::OnDemand => "on_demand".into(),
        Load::Unknown => "unknown".into(),
    }
}

/// Source kind as shown in the profile.
pub fn kind_str(k: SourceKind) -> &'static str {
    match k {
        SourceKind::ClaudeMd => "claude_md",
        SourceKind::ClaudeRules => "claude_rules",
        SourceKind::Skill => "skill",
        SourceKind::SkillFile => "skill_file",
        SourceKind::AgentsMd => "agents_md",
        SourceKind::Settings => "settings",
    }
}

/// Build artifacts that are never steering: `__pycache__/` and `*.pyc`.
pub fn is_build_artifact(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == "__pycache__")
        || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pyc"))
}

/// A markdown file (`.md`, any case).
pub fn is_markdown(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// The markdown files of skill `sd` besides SKILL.md (repo-relative), with their
/// [`shown::file_keys`]: what a Bash result is matched against.
fn shown_files(ctx: &Context, sd: &SkillDir) -> Vec<(String, Vec<u64>)> {
    shown_sources(ctx.model)
        .filter(|s| s.kind == SourceKind::SkillFile && s.path.starts_with(&sd.dir))
        .map(|s| s.path.to_string_lossy().into_owned())
        .filter(|p| is_markdown(p))
        .filter_map(|p| {
            let text = std::fs::read_to_string(ctx.root.join(&p)).ok()?;
            let keys = shown::file_keys(text.lines());
            (!keys.is_empty()).then_some((p, keys))
        })
        .collect()
}

fn is_skill_kind(k: SourceKind) -> bool {
    matches!(k, SourceKind::Skill | SourceKind::SkillFile)
}

/// The always-loaded totals of `model`.
pub fn totals(model: &SteeringModel) -> Totals {
    let from_files: u32 = model.sources.iter().filter(|s| s.load == Load::Always).map(|s| s.tokens).sum();
    let from_listings: u32 = model
        .sources
        .iter()
        .filter_map(|s| match s.load {
            Load::OnInvoke { listed_tokens } => Some(listed_tokens),
            _ => None,
        })
        .sum();
    Totals { always_loaded: from_files + from_listings, from_files, from_listings }
}

/// The steering sources shown in the profile: every model source except build artifacts.
pub fn shown_sources(model: &SteeringModel) -> impl Iterator<Item = &Source> {
    model.sources.iter().filter(|s| !is_build_artifact(&s.path))
}

/// Maps logged paths back to repo-relative paths.
pub struct PathMap<'a> {
    root_forms: Vec<String>,
    root: &'a Path,
    skills: &'a [SkillDir],
    home: Option<String>,
}

impl<'a> PathMap<'a> {
    /// A map for `root` and its skills.
    pub fn new(root: &'a Path, skills: &'a [SkillDir]) -> Self {
        Self {
            root_forms: workdir_forms(root),
            root,
            skills,
            home: std::env::home_dir().map(|h| h.to_string_lossy().trim_end_matches('/').to_string()),
        }
    }

    /// The repo skill a path lies in (`.../skills/<name>/<rest>`, any prefix): `(skill,
    /// repo-relative path)`.
    pub fn skill_file(&self, abs: &str) -> Option<(&'a SkillDir, String)> {
        let norm = normalize_lexical(abs);
        let parts: Vec<&str> = norm.split('/').collect();
        for i in (0..parts.len().saturating_sub(2)).rev() {
            if parts[i] != "skills" {
                continue;
            }
            let dir_name = parts[i + 1];
            let sk = self.skills.iter().find(|s| {
                s.dir.file_name().is_some_and(|n| n == dir_name) || s.name == dir_name
            });
            if let Some(sk) = sk {
                let rest = parts[i + 2..].join("/");
                if rest.is_empty() {
                    return None;
                }
                return Some((sk, sk.dir.join(rest).to_string_lossy().into_owned()));
            }
        }
        None
    }

    /// The key for a logged steering path in session `s`, and whether it is a repo path.
    pub fn key(&self, abs: &str, s: &Session) -> (String, bool) {
        if let Some((_, rel)) = self.skill_file(abs) {
            return (rel, true);
        }
        if let Some(rel) = relativize_with(abs, &self.root_forms) {
            return (strip_worktree(&rel).to_string(), true);
        }
        if let Some(cwd) = &s.cwd {
            if let Some(rel) = relativize_with(abs, &workdir_forms(Path::new(cwd))) {
                if let Some(t) = &s.test_path {
                    let dir = t.parent().unwrap_or(Path::new(""));
                    let cand = dir.join("fixture").join(&rel);
                    if self.root.join(&cand).exists() {
                        return (cand.to_string_lossy().into_owned(), true);
                    }
                }
                if self.root.join(&rel).exists() {
                    return (rel, true);
                }
                return (format!("workspace:{rel}"), false);
            }
        }
        if let Some(h) = &self.home {
            if let Some(rest) = abs.strip_prefix(h.as_str()).and_then(|r| r.strip_prefix('/')) {
                return (format!("~/{rest}"), false);
            }
        }
        (abs.to_string(), false)
    }
}

/// `.claude/worktrees/<x>/rest` → `rest`.
fn strip_worktree(rel: &str) -> &str {
    if let Some(r) = rel.strip_prefix(".claude/worktrees/") {
        if let Some(i) = r.find('/') {
            return &r[i + 1..];
        }
    }
    rel
}

fn median(v: &mut [u32]) -> Option<u32> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2])
}


/// The non-skill sources of the model, with measured loads when `sessions` is non-empty.
fn sources(sessions: &[Session], map: &PathMap, model: &SteeringModel) -> Vec<SourceRow> {
    #[derive(Default)]
    struct Acc {
        sessions: usize,
        startup: usize,
        loads: usize,
        tokens: u32,
        mem_type: Option<String>,
        /// Sessions and startup loads among the unaltered sessions (for the notes).
        clean: (usize, usize),
    }
    let mut acc: BTreeMap<String, Acc> = BTreeMap::new();
    for s in sessions {
        let mut here: BTreeMap<String, bool> = BTreeMap::new();
        for l in &s.loads {
            let (key, _) = map.key(&l.path, s);
            let a = acc.entry(key.clone()).or_default();
            a.loads += 1;
            a.tokens = a.tokens.max(l.tokens);
            if a.mem_type.is_none() {
                a.mem_type = l.mem_type.clone();
            }
            *here.entry(key).or_default() |= l.how == LoadHow::Startup;
        }
        for (k, startup) in here {
            let a = acc.get_mut(&k).expect("inserted");
            a.sessions += 1;
            a.startup += usize::from(startup);
            if !s.altered {
                a.clean.0 += 1;
                a.clean.1 += usize::from(startup);
            }
        }
    }
    let n = sessions.len();
    // Load-mode notes count only as-is runs and real sessions: a without-context or variant
    // arm removes steering on purpose, so its missing loads say nothing about the declaration.
    let n_clean = sessions.iter().filter(|s| !s.altered).count();
    let measured = |load: Option<&Load>, a: Option<&Acc>| -> Option<LoadUse> {
        if n == 0 {
            return None;
        }
        let clean = a.map_or((0, 0), |a| a.clean);
        let a = a.map_or((0, 0, 0), |a| (a.sessions, a.startup, a.loads));
        Some(LoadUse {
            sessions_loaded: a.0,
            sessions_startup: a.1,
            loads: a.2,
            disagreement: load.and_then(|l| disagreement(l, clean.0, clean.1, n_clean)),
        })
    };

    // Model sources: every non-skill source, plus any skill file that loaded as memory.
    let mut out: Vec<SourceRow> = Vec::new();
    for src in shown_sources(model) {
        let key = src.path.to_string_lossy().into_owned();
        if is_skill_kind(src.kind) && !acc.contains_key(&key) {
            continue;
        }
        let a = acc.remove(&key);
        out.push(SourceRow {
            source: key,
            kind: Some(kind_str(src.kind).to_string()),
            load: Some(load_str(&src.load)),
            mem_type: a.as_ref().and_then(|a| a.mem_type.clone()),
            tokens: src.tokens,
            // Settings never enter context as memory: nothing to measure.
            measured: if src.kind == SourceKind::Settings { None } else { measured(Some(&src.load), a.as_ref()) },
        });
    }
    // Always-loaded first, then the rest in model order.
    out.sort_by_key(|r| r.load.as_deref() != Some("always"));
    // Files outside the repo, most sessions first. A repo file the model leaves out (a test
    // fixture's CLAUDE.md, a configured exclude) was excluded on purpose: not shown.
    let mut outside: Vec<SourceRow> = acc
        .into_iter()
        .filter(|(source, _)| {
            let p = std::path::Path::new(source);
            !(p.is_relative() && !source.starts_with('~') && model.root.join(p).exists())
        })
        .map(|(source, a)| SourceRow {
            source,
            kind: None,
            load: None,
            mem_type: a.mem_type.clone(),
            tokens: a.tokens,
            measured: measured(None, Some(&a)),
        })
        .collect();
    outside.sort_by(|a, b| {
        let k = |r: &SourceRow| r.measured.as_ref().map_or(0, |m| m.sessions_loaded);
        k(b).cmp(&k(a)).then(a.source.cmp(&b.source))
    });
    out.extend(outside);
    out
}

/// Measured loads vs the declared mode. `None` when they agree or there are no sessions.
pub fn disagreement(declared: &Load, sessions: usize, startup: usize, total: usize) -> Option<String> {
    if total == 0 {
        return None;
    }
    match declared {
        Load::Always if sessions < total => {
            Some(format!("declared always; loaded in {sessions}/{total} sessions"))
        }
        Load::Always => None,
        Load::Unknown if sessions > 0 => Some(format!(
            "declared unknown; loaded in {sessions}/{total} sessions ({startup} at startup)"
        )),
        // Any startup load contradicts a not-at-startup declaration.
        Load::OnRead { .. } | Load::PathGlob { .. } | Load::OnDemand if startup > 0 => Some(format!(
            "declared {}; loaded at startup in {startup}/{total} sessions",
            load_str(declared)
        )),
        _ => None,
    }
}

/// The paths a call opens, with how: `(path as written, via)`.
pub fn opened_paths(c: &Call, cwd: Option<&str>) -> Vec<(String, &'static str)> {
    let abs = |p: &str| -> String {
        if p.starts_with('/') || cwd.is_none() {
            p.to_string()
        } else {
            format!("{}/{}", cwd.unwrap_or("").trim_end_matches('/'), p)
        }
    };
    let s = |k: &str| c.input.get(k).and_then(Value::as_str);
    match c.name.as_str() {
        "Read" => s("file_path").map(|p| vec![(abs(p), "Read")]).unwrap_or_default(),
        "NotebookRead" => s("notebook_path").map(|p| vec![(abs(p), "Read")]).unwrap_or_default(),
        "Grep" => s("path").map(|p| vec![(abs(p), "Grep")]).unwrap_or_default(),
        "Bash" => {
            let Some(cmd) = s("command") else { return Vec::new() };
            let mut out: Vec<(String, &'static str)> =
                bash_reads(cmd).into_iter().map(|p| (abs(&p), "Bash-read")).collect();
            out.extend(bash_execs(cmd).into_iter().map(|p| (abs(&p), "Bash-exec")));
            out
        }
        _ => Vec::new(),
    }
}

const INTERPRETERS: &[&str] =
    &["python", "python3", "node", "bash", "sh", "zsh", "ruby", "perl", "deno", "bun", "tsx", "ts-node", "osascript", "swift"];

/// Scripts a Bash command line executes ([`Script::parts`], substitutions included):
/// `<interpreter> [flags] <script>` or a first word containing `/`. `cd <dir>` is applied
/// lexically to later relative paths in its subshell.
pub fn bash_execs(cmd: &str) -> Vec<String> {
    let script = Script::parse(cmd);
    let mut out = Vec::new();
    let mut cds = Scoped::new(&script, String::new());
    for simple in &script.parts {
        let words: Vec<String> = simple
            .all_words()
            .map(|w| w.text.clone())
            .skip_while(|w| w.contains('=') && !w.starts_with('-') && !w.contains('/'))
            .collect();
        let Some(first) = words.first() else { continue };
        let cd = cds.get(simple.scope);
        if first == "cd" {
            if let Some(d) = words.get(1) {
                *cd = if d.starts_with('/') || cd.is_empty() {
                    normalize_lexical(d)
                } else {
                    normalize_lexical(&format!("{cd}/{d}"))
                };
            }
            continue;
        }
        let script = if INTERPRETERS.contains(&first.rsplit('/').next().unwrap_or(first)) {
            words.iter().skip(1).find(|w| !w.starts_with('-') && *w != "run").cloned()
        } else if (first == "uv" || first == "npx") && words.len() > 2 {
            words.iter().skip(1).filter(|w| !w.starts_with('-') && *w != "run" && *w != "tsx").find(|w| w.contains('.')).cloned()
        } else if first.contains('/') {
            Some(first.clone())
        } else {
            None
        };
        if let Some(sc) = script {
            if sc.contains('$') || sc.contains('`') || sc.contains('*') {
                continue;
            }
            let p = if sc.starts_with('/') || cd.is_empty() {
                sc
            } else {
                normalize_lexical(&format!("{cd}/{sc}"))
            };
            out.push(p);
        }
    }
    out
}

fn skill_name_of<'a>(param: &str, skills: &'a [SkillDir]) -> Option<&'a SkillDir> {
    skills.iter().find(|s| skill_matches(param, &s.name))
}


/// Files of a skill dir (repo-relative), skipping dot-dirs and build artifacts.
fn skill_dir_files(root: &Path, dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = walkdir::WalkDir::new(root.join(dir))
        .into_iter()
        .filter_entry(|e| {
            e.depth() == 0 || !(e.file_name().to_string_lossy().starts_with('.') || is_build_artifact(e.path()))
        })
        .flatten()
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.path().strip_prefix(root).ok().map(|p| p.to_string_lossy().into_owned()))
        .collect();
    v.sort();
    v
}

/// Static per-skill numbers from the model, keyed by skill name.
fn static_skills(model: &SteeringModel) -> BTreeMap<String, SkillRow> {
    let mut out: BTreeMap<String, SkillRow> = BTreeMap::new();
    for s in shown_sources(model).filter(|s| is_skill_kind(s.kind)) {
        let name = s.skill.clone().unwrap_or_else(|| s.path.display().to_string());
        let row = out.entry(name.clone()).or_insert_with(|| SkillRow {
            skill: name,
            in_repo: true,
            listing_tokens: Some(0),
            body_tokens: Some(0),
            md_files: 0,
            md_tokens: 0,
            other_files: 0,
            measured: None,
        });
        let is_md = s.path.extension().is_some_and(|e| e.eq_ignore_ascii_case("md"));
        match (s.kind, &s.load) {
            (SourceKind::Skill, load) => {
                *row.body_tokens.get_or_insert(0) += s.tokens;
                if let Load::OnInvoke { listed_tokens } = load {
                    *row.listing_tokens.get_or_insert(0) += listed_tokens;
                }
            }
            (_, Load::OnDemand) if is_md => {
                row.md_files += 1;
                row.md_tokens += s.tokens;
            }
            _ => row.other_files += 1,
        }
    }
    out
}

/// Build the profile. With no sessions it is the static view of the model.
pub fn measure(ctx: &Context, sessions: &[Session], gathered: super::collect::Gathered) -> Profile {
    let map = PathMap::new(ctx.root, ctx.skills);
    let counts = SessionCounts {
        user: sessions.iter().filter(|s| s.origin == Origin::User).count(),
        runs: sessions.iter().filter(|s| s.origin == Origin::Run).count(),
        installed: sessions.iter().filter(|s| s.origin == Origin::Installed).count(),
        total: sessions.len(),
    };

    // Skill accumulators, keyed by canonical skill name (repo skills by their name).
    #[derive(Default)]
    struct SkAcc {
        in_repo: bool,
        listed: usize,
        invoked_sessions: usize,
        invocations: usize,
        first: usize,
        injected: Vec<u32>,
        then: BTreeMap<String, usize>,
    }
    let canon = |p: &str| -> (String, bool) {
        match skill_name_of(p, ctx.skills) {
            Some(s) => (s.name.clone(), true),
            None => (p.to_string(), false),
        }
    };
    let mut sk: BTreeMap<String, SkAcc> = BTreeMap::new();
    for s in ctx.skills {
        sk.entry(s.name.clone()).or_default().in_repo = true;
    }

    // Skill files: skill → file → row.
    let mut files: HashMap<String, BTreeMap<String, FileRow>> = HashMap::new();
    let mut file_invocations: HashMap<String, usize> = HashMap::new();
    // Per skill, its markdown files' keys ([`shown_files`]), read on first use.
    let mut shown_of: HashMap<String, Vec<(String, Vec<u64>)>> = HashMap::new();

    for s in sessions {
        let mut listed_here: BTreeSet<String> = BTreeSet::new();
        for n in &s.listed {
            listed_here.insert(canon(n).0);
        }
        let invs = s.invocations();
        let mut invoked_here: BTreeSet<String> = BTreeSet::new();
        for (n, (i, param)) in invs.iter().enumerate() {
            let (k, repo) = canon(param);
            let a = sk.entry(k.clone()).or_default();
            a.in_repo |= repo;
            a.invocations += 1;
            if n == 0 {
                a.first += 1;
            }
            if let Some(t) = s.injected.get(&s.calls[*i].id) {
                a.injected.push(*t);
            }
            invoked_here.insert(k.clone());
            let turn = s.turn_after(*i);
            for j in turn.clone() {
                let c = &s.calls[j];
                if c.name == "Skill" {
                    if let Some(p) = c.input.get("skill").and_then(Value::as_str) {
                        let (k2, _) = canon(p.trim_start_matches('/'));
                        if k2 != k {
                            *sk.get_mut(&k).expect("present").then.entry(k2).or_insert(0) += 1;
                        }
                    }
                }
            }
            // Files opened, for repo skills.
            let Some(dir) = skill_name_of(param, ctx.skills) else { continue };
            *file_invocations.entry(dir.name.clone()).or_insert(0) += 1;
            let rows = files.entry(dir.name.clone()).or_default();
            let mut seen: BTreeSet<String> = BTreeSet::new();
            for j in turn {
                let c = &s.calls[j];
                if c.name == "Skill" && j != *i {
                    // Stop at the next invocation of the same skill.
                    if c.input.get("skill").and_then(Value::as_str).is_some_and(|p| skill_matches(p, &dir.name)) {
                        break;
                    }
                }
                let mut opened: Vec<(String, &'static str)> = Vec::new();
                for (p, via) in opened_paths(c, s.cwd.as_deref()) {
                    let Some((owner, rel)) = map.skill_file(&p) else { continue };
                    if owner.name != dir.name || is_build_artifact(Path::new(&rel)) || !ctx.root.join(&rel).is_file() {
                        continue;
                    }
                    opened.push((rel, via));
                }
                // A Bash result showing a whole file of the skill, however the command named
                // it (a variable, a `cd`, a glob loop): a read, once per call.
                if !c.shown.is_empty() {
                    let cands = shown_of.entry(dir.name.clone()).or_insert_with(|| shown_files(ctx, dir));
                    for (rel, keys) in cands.iter() {
                        if !opened.iter().any(|(r, v)| r == rel && *v != "Bash-exec") && shown::shows(&c.shown, keys) {
                            opened.push((rel.clone(), "Bash-read"));
                        }
                    }
                }
                for (rel, via) in opened {
                    let first = seen.is_empty();
                    let row = rows.entry(rel.clone()).or_insert_with(|| FileRow {
                        path: rel.clone(),
                        opened: 0,
                        first_opened: 0,
                        via: BTreeMap::new(),
                    });
                    *row.via.entry(via.to_string()).or_insert(0) += 1;
                    if seen.insert(rel) {
                        row.opened += 1;
                        if first {
                            row.first_opened += 1;
                        }
                    }
                }
            }
        }
        for k in listed_here {
            sk.entry(k).or_default().listed += 1;
        }
        for k in invoked_here {
            sk.get_mut(&k).expect("present").invoked_sessions += 1;
        }
    }

    // Trigger competitors from the ledger.
    let mut competitors: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for r in ctx.ledger {
        if let crate::ledger::Arm::Trigger { skill, .. } = &r.arm {
            for other in r.skills_invoked.iter().filter(|o| !skill_matches(o, skill)) {
                *competitors.entry(skill.clone()).or_default().entry(other.clone()).or_insert(0) += 1;
            }
        }
    }

    let medians: HashMap<String, Option<u32>> =
        sk.iter().map(|(k, a)| (k.clone(), median(&mut a.injected.clone()))).collect();
    let other_listed = sk.values().filter(|a| !a.in_repo && a.invocations == 0).count();
    let mut statics = static_skills(ctx.model);
    let measured = !sessions.is_empty();
    let mut skills: Vec<SkillRow> = sk
        .into_iter()
        .filter(|(_, a)| a.in_repo || a.invocations > 0)
        .map(|(k, mut a)| {
            let transitive = if a.invocations == 0 || a.then.is_empty() {
                None
            } else {
                let sum: u64 = a
                    .then
                    .iter()
                    .map(|(o, n)| u64::from(medians.get(o).copied().flatten().unwrap_or(0)) * *n as u64)
                    .sum();
                Some((sum / a.invocations as u64) as u32)
            };
            let usage = SkillUse {
                listed_sessions: a.listed,
                invoked_sessions: a.invoked_sessions,
                invocations: a.invocations,
                invoked_first: a.first,
                injected_tokens: median(&mut a.injected),
                transitive_tokens: transitive,
                then_invoked: a.then,
                trigger_competitors: competitors.remove(&k).unwrap_or_default(),
            };
            let mut row = statics.remove(&k).unwrap_or_else(|| SkillRow {
                skill: k.clone(),
                in_repo: a.in_repo,
                listing_tokens: None,
                body_tokens: None,
                md_files: 0,
                md_tokens: 0,
                other_files: 0,
                measured: None,
            });
            row.measured = measured.then_some(usage);
            row
        })
        .collect();
    if measured {
        skills.sort_by(|a, b| {
            let k = |r: &SkillRow| r.measured.as_ref().map_or((0, 0), |m| (m.invocations, m.listed_sessions));
            k(b).cmp(&k(a)).then(b.in_repo.cmp(&a.in_repo)).then(a.skill.cmp(&b.skill))
        });
    }

    let mut skill_files: Vec<SkillFiles> = ctx
        .skills
        .iter()
        .filter_map(|d| {
            let invocations = file_invocations.get(&d.name).copied().unwrap_or(0);
            if invocations == 0 {
                return None;
            }
            let mut rows = files.remove(&d.name).unwrap_or_default();
            let skill_md = d.skill_md.to_string_lossy();
            for f in skill_dir_files(ctx.root, &d.dir) {
                // SKILL.md is injected on invoke: never list it as "not opened".
                if f != skill_md {
                    rows.entry(f.clone()).or_insert_with(|| FileRow {
                        path: f,
                        opened: 0,
                        first_opened: 0,
                        via: BTreeMap::new(),
                    });
                }
            }
            let mut files: Vec<FileRow> = rows.into_values().collect();
            files.sort_by(|a, b| b.opened.cmp(&a.opened).then(a.path.cmp(&b.path)));
            Some(SkillFiles { skill: d.name.clone(), dir: d.dir.to_string_lossy().into_owned(), invocations, files })
        })
        .collect();
    skill_files.sort_by(|a, b| b.invocations.cmp(&a.invocations).then(a.skill.cmp(&b.skill)));

    Profile {
        version: VERSION,
        root: ctx.root.to_path_buf(),
        sessions: counts,
        gathered,
        totals: totals(ctx.model),
        sources: {
            // Sessions of other projects (`--installed`) say nothing about this repo's loads.
            let own: Vec<Session> = sessions.iter().filter(|s| s.origin != Origin::Installed).cloned().collect();
            sources(&own, &map, ctx.model)
        },
        skills,
        other_listed,
        skill_files,
    }
}
