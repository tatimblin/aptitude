//! Turning sessions into the profile's measurements. Counts only: nothing here judges
//! whether a number is good or bad.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use super::session::{Call, LoadHow, Origin, Session};
use crate::fluent::shell_reads::bash_reads;
use crate::paths::{normalize_lexical, relativize_with, workdir_forms};
use crate::steering::{ItemKind, Load, RefKind, SkillDir, SourceKind, SteeringModel};
use crate::trigger::detect::skill_matches;

/// Profile format version.
pub const VERSION: u32 = 1;

/// The whole profile.
#[derive(Debug, Clone, Serialize)]
pub struct Profile {
    /// Format version ([`VERSION`]).
    pub version: u32,
    /// Repo root.
    pub root: PathBuf,
    /// Session counts.
    pub sessions: SessionCounts,
    /// Where sessions were read from.
    pub gathered: super::collect::Gathered,
    /// Section 1: steering files that entered context.
    pub loaded: Vec<LoadedRow>,
    /// Section 2: skills listed or invoked.
    pub skills: Vec<SkillRow>,
    /// Skills listed in some session but neither in the repo nor invoked (not in `skills`).
    pub other_listed: usize,
    /// Section 3: files of the repo's skills, per skill.
    pub skill_files: Vec<SkillFiles>,
    /// Section 4 (`--sections`): name matching per SKILL.md section.
    pub sections: Option<Vec<SectionRow>>,
}

/// How many sessions were read.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionCounts {
    /// User sessions.
    pub user: usize,
    /// aptitude runs.
    pub runs: usize,
    /// Both.
    pub total: usize,
}

/// One steering source that loaded (or that the model says could load).
#[derive(Debug, Clone, Serialize)]
pub struct LoadedRow {
    /// Repo-relative path, `~/...` for home files, or the absolute path as logged.
    pub source: String,
    /// The path is a source of the steering model.
    pub in_repo: bool,
    /// Memory type from the log (`Project`, `User`, `AutoMem`, ...), first seen.
    pub mem_type: Option<String>,
    /// Declared load mode from the steering model (`aptitude model`), if a repo source.
    pub declared: Option<String>,
    /// Sessions in which it loaded at least once.
    pub sessions_loaded: usize,
    /// Sessions read.
    pub sessions_total: usize,
    /// Sessions in which it loaded at startup (`instructions`).
    pub sessions_startup: usize,
    /// Times it entered context (re-attachments after compaction count again).
    pub loads: usize,
    /// Estimated tokens per load (largest seen).
    pub tokens: u32,
    /// Where the measured loads disagree with the declared mode.
    pub disagreement: Option<String>,
}

/// One skill.
#[derive(Debug, Clone, Serialize)]
pub struct SkillRow {
    /// Skill name (bare, or `plugin:name` for skills not in the repo).
    pub skill: String,
    /// A skill of this repo.
    pub in_repo: bool,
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
    /// Skills invoked later in the same turn, with counts (transitive cost).
    pub then_invoked: BTreeMap<String, usize>,
    /// Sum of the median injected tokens of `then_invoked`, weighted by count, per
    /// invocation of this skill.
    pub transitive_tokens: Option<u32>,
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
    /// One row per file (SKILL.md included: it is injected, so opens of it are extra reads).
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

/// One SKILL.md section (`--sections`).
#[derive(Debug, Clone, Serialize)]
pub struct SectionRow {
    /// Skill name.
    pub skill: String,
    /// Repo-relative SKILL.md path.
    pub source: String,
    /// Heading path (`A › B`), or `(top)`.
    pub section: String,
    /// First line of the section.
    pub line: u32,
    /// Names the section mentions (commands, paths, scripts, flags, skills).
    pub names: Vec<String>,
    /// Invocations whose turn's tool calls mention at least one of the names.
    pub hot: usize,
    /// Invocations measured.
    pub invocations: usize,
    /// The names that matched, with invocation counts.
    pub matched: BTreeMap<String, usize>,
    /// Estimated tokens of the section.
    pub tokens: u32,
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
    /// Compute section 4.
    pub sections: bool,
}

fn load_str(l: &Load) -> String {
    match l {
        Load::Always => "always".into(),
        Load::OnRead { dir } => format!("on_read {}/", dir.display()),
        Load::PathGlob { globs } => format!("path_glob {}", globs.join(",")),
        Load::OnInvoke { .. } => "on_invoke".into(),
        Load::OnDemand => "on_demand".into(),
        Load::Unknown => "unknown".into(),
    }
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
            home: dirs::home_dir().map(|h| h.to_string_lossy().trim_end_matches('/').to_string()),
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

/// Section 1.
fn loaded(sessions: &[Session], map: &PathMap, model: &SteeringModel) -> Vec<LoadedRow> {
    #[derive(Default)]
    struct Acc {
        sessions: usize,
        startup: usize,
        loads: usize,
        tokens: u32,
        mem_type: Option<String>,
        in_repo: bool,
    }
    let mut acc: BTreeMap<String, Acc> = BTreeMap::new();
    for s in sessions {
        let mut here: BTreeMap<String, (bool, usize)> = BTreeMap::new();
        for l in &s.loads {
            let (key, repo) = map.key(&l.path, s);
            let a = acc.entry(key.clone()).or_default();
            a.loads += 1;
            a.tokens = a.tokens.max(l.tokens);
            a.in_repo |= repo;
            if a.mem_type.is_none() {
                a.mem_type = l.mem_type.clone();
            }
            let e = here.entry(key).or_default();
            e.0 |= l.how == LoadHow::Startup;
            e.1 += 1;
        }
        for (k, (startup, _)) in here {
            let a = acc.get_mut(&k).expect("inserted");
            a.sessions += 1;
            a.startup += usize::from(startup);
        }
    }
    // Repo instruction sources that never loaded still get a row.
    for src in &model.sources {
        if matches!(src.kind, SourceKind::ClaudeMd | SourceKind::ClaudeRules | SourceKind::AgentsMd) {
            let k = src.path.to_string_lossy().into_owned();
            acc.entry(k).or_insert_with(|| Acc { in_repo: true, ..Default::default() });
        }
    }
    let n = sessions.len();
    acc.into_iter()
        .map(|(source, a)| {
            let model_src = model.source(Path::new(&source));
            let declared = model_src.map(|s| load_str(&s.load));
            let tokens = if a.loads == 0 { model_src.map_or(0, |s| s.tokens) } else { a.tokens };
            let disagreement = model_src.and_then(|m| disagreement(&m.load, a.sessions, a.startup, n));
            LoadedRow {
                in_repo: a.in_repo || model_src.is_some(),
                source,
                mem_type: a.mem_type,
                declared,
                sessions_loaded: a.sessions,
                sessions_total: n,
                sessions_startup: a.startup,
                loads: a.loads,
                tokens,
                disagreement,
            }
        })
        .collect()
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

/// Scripts a Bash command line executes: `<interpreter> [flags] <script>` or a first word
/// containing `/`. `cd <dir>` is applied lexically to later relative paths.
pub fn bash_execs(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cd = String::new();
    for simple in cmd.split(['\n', ';', '|', '&']) {
        let words: Vec<String> = simple
            .split_whitespace()
            .map(|w| w.trim_matches(|c| c == '"' || c == '\'').to_string())
            .skip_while(|w| w.contains('=') && !w.starts_with('-') && !w.contains('/'))
            .collect();
        let Some(first) = words.first() else { continue };
        if first == "cd" {
            if let Some(d) = words.get(1) {
                cd = if d.starts_with('/') || cd.is_empty() {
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

fn call_text(c: &Call) -> String {
    let mut t = String::new();
    if let Value::Object(m) = &c.input {
        for v in m.values() {
            if let Some(s) = v.as_str() {
                t.push_str(s);
                t.push('\n');
            }
        }
    }
    t
}

fn skill_name_of<'a>(param: &str, skills: &'a [SkillDir]) -> Option<&'a SkillDir> {
    skills.iter().find(|s| skill_matches(param, &s.name))
}

/// Files of a skill dir (repo-relative), skipping dot-dirs.
fn skill_dir_files(root: &Path, dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = walkdir::WalkDir::new(root.join(dir))
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.'))
        .flatten()
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.path().strip_prefix(root).ok().map(|p| p.to_string_lossy().into_owned()))
        .collect();
    v.sort();
    v
}

/// Build the profile.
pub fn measure(ctx: &Context, sessions: &[Session], gathered: super::collect::Gathered) -> Profile {
    let map = PathMap::new(ctx.root, ctx.skills);
    let counts = SessionCounts {
        user: sessions.iter().filter(|s| s.origin == Origin::User).count(),
        runs: sessions.iter().filter(|s| s.origin == Origin::Run).count(),
        total: sessions.len(),
    };

    // Section 2 accumulators, keyed by canonical skill name (repo skills by their name).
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

    // Section 3 accumulators: skill → file → (opened, first, via).
    let mut files: HashMap<String, BTreeMap<String, FileRow>> = HashMap::new();
    let mut file_invocations: HashMap<String, usize> = HashMap::new();
    // Section 4: skill → per-invocation turn texts.
    let mut turn_texts: HashMap<String, Vec<String>> = HashMap::new();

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
            // Sections 3 and 4 for repo skills.
            let Some(dir) = skill_name_of(param, ctx.skills) else { continue };
            *file_invocations.entry(dir.name.clone()).or_insert(0) += 1;
            let rows = files.entry(dir.name.clone()).or_default();
            let mut seen: BTreeSet<String> = BTreeSet::new();
            let mut texts = String::new();
            for j in turn {
                let c = &s.calls[j];
                if c.name == "Skill" && j != *i {
                    // Stop at the next invocation of the same skill.
                    if c.input.get("skill").and_then(Value::as_str).is_some_and(|p| skill_matches(p, &dir.name)) {
                        break;
                    }
                }
                texts.push_str(&call_text(c));
                for (p, via) in opened_paths(c, s.cwd.as_deref()) {
                    let Some((owner, rel)) = map.skill_file(&p) else { continue };
                    if owner.name != dir.name || !ctx.root.join(&rel).is_file() {
                        continue;
                    }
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
            turn_texts.entry(dir.name.clone()).or_default().push(texts);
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
    let skills: Vec<SkillRow> = sk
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
            SkillRow {
                trigger_competitors: competitors.remove(&k).unwrap_or_default(),
                skill: k,
                in_repo: a.in_repo,
                listed_sessions: a.listed,
                invoked_sessions: a.invoked_sessions,
                invocations: a.invocations,
                invoked_first: a.first,
                injected_tokens: median(&mut a.injected),
                then_invoked: a.then,
                transitive_tokens: transitive,
            }
        })
        .collect();

    let skill_files: Vec<SkillFiles> = ctx
        .skills
        .iter()
        .map(|d| {
            let mut rows = files.remove(&d.name).unwrap_or_default();
            for f in skill_dir_files(ctx.root, &d.dir) {
                rows.entry(f.clone()).or_insert_with(|| FileRow {
                    path: f,
                    opened: 0,
                    first_opened: 0,
                    via: BTreeMap::new(),
                });
            }
            SkillFiles {
                skill: d.name.clone(),
                dir: d.dir.to_string_lossy().into_owned(),
                invocations: file_invocations.get(&d.name).copied().unwrap_or(0),
                files: rows.into_values().collect(),
            }
        })
        .collect();

    let sections = ctx.sections.then(|| sections(ctx, &turn_texts));

    Profile {
        version: VERSION,
        root: ctx.root.to_path_buf(),
        sessions: counts,
        gathered,
        loaded: loaded(sessions, &map, ctx.model),
        skills,
        other_listed,
        skill_files,
        sections,
    }
}

/// Section 4: per SKILL.md section, the names it mentions and how many invocation turns
/// mention any of them.
fn sections(ctx: &Context, turns: &HashMap<String, Vec<String>>) -> Vec<SectionRow> {
    let flag = regex::Regex::new(r"(?:^|[\s`(])(--[a-z][a-z0-9-]{2,})").expect("valid regex");
    let mut out = Vec::new();
    for d in ctx.skills {
        let texts = turns.get(&d.name).map(Vec::as_slice).unwrap_or(&[]);
        let mut groups: BTreeMap<(u32, String), (BTreeSet<String>, u32)> = BTreeMap::new();
        let mut first_line: BTreeMap<String, u32> = BTreeMap::new();
        for it in ctx.model.items.iter().filter(|i| i.source == d.skill_md) {
            if it.kind == ItemKind::Frontmatter {
                continue;
            }
            let sec = if it.section.is_empty() { "(top)".to_string() } else { it.section.join(" › ") };
            let line = *first_line.entry(sec.clone()).or_insert(it.lines.0);
            let g = groups.entry((line, sec)).or_default();
            g.1 += it.tokens;
            for r in &it.refs {
                if matches!(r.kind, RefKind::Url) || r.value.len() < 3 {
                    continue;
                }
                let v = match r.kind {
                    RefKind::Path | RefKind::Script => r.value.trim_start_matches("./").to_string(),
                    _ => r.value.clone(),
                };
                g.0.insert(v);
            }
            for c in flag.captures_iter(&it.text) {
                g.0.insert(c[1].to_string());
            }
        }
        for ((line, section), (names, tokens)) in groups {
            let mut matched: BTreeMap<String, usize> = BTreeMap::new();
            let mut hot = 0;
            for t in texts {
                let hits: Vec<&String> = names.iter().filter(|n| t.contains(n.as_str())).collect();
                if !hits.is_empty() {
                    hot += 1;
                }
                for h in hits {
                    *matched.entry(h.clone()).or_insert(0) += 1;
                }
            }
            out.push(SectionRow {
                skill: d.name.clone(),
                source: d.skill_md.to_string_lossy().into_owned(),
                section,
                line,
                names: names.into_iter().collect(),
                hot,
                invocations: texts.len(),
                matched,
                tokens,
            });
        }
    }
    out
}
