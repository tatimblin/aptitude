//! Finding the session logs to profile.
//!
//! Two sources, both optional and merged:
//! - **user sessions**: `<projects>/<encoded realpath of root>/*.jsonl`, plus the dirs of
//!   the root's own worktrees (`<root>/.claude/worktrees/*`), or the files of an explicit
//!   `--sessions` glob;
//! - **aptitude runs**: the `session_log`s of the run ledger (`.aptitude/runs.jsonl`). If no
//!   ledger entry points at an existing log, the fallback scans the other project dirs and
//!   keeps only sessions whose cwd is inside the repo (see [`cwd_under`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::session::{parse_file, Origin, Session};
use crate::paths::{relativize_with, workdir_forms};

/// Which sessions to read.
#[derive(Debug, Clone)]
pub struct Sources {
    /// `~/.claude/projects` (or a test directory).
    pub projects: PathBuf,
    /// Read the user's sessions for the repo.
    pub user: bool,
    /// Read aptitude runs.
    pub runs: bool,
    /// Explicit session files glob (replaces the default user dirs).
    pub sessions_glob: Option<String>,
    /// Only logs modified within this long.
    pub since: Option<Duration>,
    /// Characters per token for the token estimate.
    pub chars_per_token: f64,
}

/// Where the sessions came from, for the report header.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Gathered {
    /// Directories or globs read for user sessions.
    pub user_from: Vec<String>,
    /// `ledger` or `fallback-scan` or empty.
    pub runs_from: Option<String>,
    /// What `--installed` found, when asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed: Option<Installed>,
}

/// Aggregate counts of `profile --installed`: sessions in other projects that invoked this
/// repo's skills. Never any prompt text; project names only with `--show-projects`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Installed {
    /// Session logs scanned (other projects, within `--since`).
    pub scanned: usize,
    /// Sessions with at least one attributed skill invocation.
    pub sessions: usize,
    /// Distinct projects those sessions belong to.
    pub projects: usize,
    /// Attributed skill invocations.
    pub invocations: usize,
    /// Age in days of the oldest session log scanned (how far back the logs go).
    pub days_of_logs: u64,
    /// Invocations attributed through plugin-cache copies, per skill and matching commit.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub via_cache: Vec<CacheMatch>,
    /// Plugin-cache copies that named a repo skill but matched no version of its SKILL.md.
    #[serde(skip_serializing_if = "is_zero")]
    pub cache_unmatched: usize,
    /// The projects' working directories, only with `--show-projects`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub project_names: Vec<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Claude's project-dir encoding of a path: every non-alphanumeric char becomes `-`.
pub fn encode_dir(path: &str) -> String {
    path.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

fn recent(p: &Path, since: Option<Duration>) -> bool {
    let Some(since) = since else { return true };
    let Ok(m) = std::fs::metadata(p).and_then(|m| m.modified()) else { return false };
    SystemTime::now().duration_since(m).map(|age| age <= since).unwrap_or(true)
}

fn jsonl_in(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    out.sort();
    out
}

/// The project dirs holding the user's sessions for `root`: its own encoded dir and those
/// of its worktrees under `.claude/worktrees/`.
pub fn user_dirs(projects: &Path, root: &Path) -> Vec<PathBuf> {
    let real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let enc = encode_dir(&real.to_string_lossy());
    let wt = format!("{enc}--claude-worktrees-");
    let mut out: Vec<PathBuf> = std::fs::read_dir(projects)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n == enc || n.starts_with(&wt)
        })
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// Is the session's cwd the repo or a directory inside it? `root_forms` are
/// [`workdir_forms`] of the repo root.
pub fn cwd_under(s: &Session, root_forms: &[String]) -> bool {
    s.cwd.as_deref().is_some_and(|c| relativize_with(c, root_forms).is_some())
}

/// The label of a ledger arm: `as_is` | `without_context` | `variant` | `trigger`.
pub fn arm_str(arm: &crate::ledger::Arm) -> &'static str {
    use crate::ledger::Arm;
    match arm {
        Arm::AsIs => "as_is",
        Arm::WithoutContext => "without_context",
        Arm::Variant { .. } => "variant",
        Arm::Trigger { .. } => "trigger",
    }
}

/// Read the sessions selected by `src` for repo `root`.
pub fn gather(root: &Path, src: &Sources) -> (Vec<Session>, Gathered) {
    let mut out: Vec<Session> = Vec::new();
    let mut g = Gathered::default();
    let mut seen = std::collections::HashSet::new();
    let cpt = src.chars_per_token;
    let own_dirs = user_dirs(&src.projects, root);

    if src.user {
        let files: Vec<PathBuf> = match &src.sessions_glob {
            Some(pat) => {
                g.user_from.push(pat.clone());
                let mut v: Vec<PathBuf> = glob::glob(pat).into_iter().flatten().flatten().collect();
                v.sort();
                v
            }
            None => own_dirs
                .iter()
                .flat_map(|d| {
                    g.user_from.push(d.display().to_string());
                    jsonl_in(d)
                })
                .collect(),
        };
        for f in files {
            if recent(&f, src.since) && seen.insert(f.clone()) {
                if let Ok(s) = parse_file(&f, Origin::User, cpt) {
                    out.push(s);
                }
            }
        }
    }

    if src.runs {
        let mut from_ledger = 0;
        for r in crate::ledger::read(root) {
            let Some(log) = r.session_log else { continue };
            if !log.is_file() || !recent(&log, src.since) || !seen.insert(log.clone()) {
                continue;
            }
            if let Ok(mut s) = parse_file(&log, Origin::Run, cpt) {
                s.test_path = Some(r.test_path.clone());
                s.altered = r.arm != crate::ledger::Arm::AsIs;
                s.arm = Some(arm_str(&r.arm).to_string());
                s.model = r.model.clone();
                s.steering_hash = Some(r.steering_hash.clone());
                out.push(s);
                from_ledger += 1;
            }
        }
        if from_ledger > 0 {
            g.runs_from = Some("ledger".into());
        } else {
            // Fallback: sessions in other project dirs whose cwd is inside the repo (a run
            // in a subdirectory, say). A session's dir is its encoded cwd, so only dirs whose
            // name starts with the repo's encoded path can hold one.
            g.runs_from = Some("fallback-scan".into());
            let real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
            let enc = encode_dir(&real.to_string_lossy());
            let forms = workdir_forms(root);
            let mut dirs: Vec<PathBuf> = std::fs::read_dir(&src.projects)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(&enc))
                .map(|e| e.path())
                .filter(|d| !own_dirs.contains(d))
                .collect();
            dirs.sort();
            for d in dirs {
                for f in jsonl_in(&d) {
                    if !recent(&f, src.since) || seen.contains(&f) {
                        continue;
                    }
                    let Ok(s) = parse_file(&f, Origin::Run, cpt) else { continue };
                    if cwd_under(&s, &forms) {
                        seen.insert(f);
                        out.push(s);
                    }
                }
            }
        }
    }
    (out, g)
}

/// `profile --installed`: scan every project dir under `projects` except the repo's own
/// (and its worktrees) for sessions that invoked one of `skills` (repo-relative dirs under
/// `root`). A `Skill` call is attributed when its injected "Base directory for this skill:"
/// path, canonicalized (so symlink installs resolve), lies under one of the repo's skill
/// dirs, or lies in the plugin cache (`<projects>/../plugins/cache`) and is a copy of a repo
/// skill's SKILL.md at some commit (see [`Attributor`]). Each kept session is reduced to those invocations (input: the repo skill's name
/// only) and the calls that touch the skill's directory; loads, listings, other calls and
/// all text are dropped. Only files containing `"name":"Skill"` or `<command-name>` are parsed.
pub fn installed(
    projects: &Path,
    root: &Path,
    skills: &[crate::steering::SkillDir],
    since: Option<Duration>,
    show_projects: bool,
    cpt: f64,
) -> (Vec<Session>, Installed) {
    let own = user_dirs(projects, root);
    let forms = workdir_forms(root);
    let ledger_logs: std::collections::HashSet<PathBuf> =
        crate::ledger::read(root).into_iter().filter_map(|r| r.session_log).collect();
    let cache = projects.parent().map(|p| p.join("plugins/cache"));
    let mut attr = Attributor::new(root, skills, cache.as_deref());
    let mut summary = Installed::default();
    let mut out = Vec::new();
    let mut project_set = std::collections::BTreeSet::new();
    let mut oldest: Option<SystemTime> = None;
    let mut via: std::collections::BTreeMap<(String, String), usize> = Default::default();
    let mut project_dirs: Vec<PathBuf> = std::fs::read_dir(projects)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|d| d.is_dir() && !own.contains(d))
        .collect();
    project_dirs.sort();
    for d in project_dirs {
        for f in jsonl_in(&d) {
            if !recent(&f, since) || ledger_logs.contains(&f) {
                continue;
            }
            summary.scanned += 1;
            if let Ok(m) = std::fs::metadata(&f).and_then(|m| m.modified()) {
                oldest = Some(oldest.map_or(m, |o| o.min(m)));
            }
            let Ok(bytes) = std::fs::read(&f) else { continue };
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            // A skill invoked only by a subagent lives in `<session>/subagents/*.jsonl`.
            for sub in jsonl_in(&f.with_extension("").join("subagents")) {
                if let Ok(b) = std::fs::read(&sub) {
                    text.push('\n');
                    text.push_str(&String::from_utf8_lossy(&b));
                }
            }
            // A Skill call, or a slash-command invocation (no tool_use; see trace::decode_claude).
            let invoked = text.contains(r#""name":"Skill""#) || text.contains("<command-name>");
            if !invoked || !mentions_base_under(&text, &mut attr) {
                continue;
            }
            let Ok(s) = parse_file(&f, Origin::Installed, cpt) else { continue };
            if cwd_under(&s, &forms) {
                continue; // a session in this repo, not another project
            }
            let Some((s, cached)) = reduce(s, &mut attr) else { continue };
            for (skill, commit) in cached {
                *via.entry((skill, commit)).or_insert(0) += 1;
            }
            summary.sessions += 1;
            summary.invocations += s.calls.iter().filter(|c| c.name == "Skill").count();
            project_set.insert(s.cwd.clone().unwrap_or_else(|| d.file_name().unwrap_or_default().to_string_lossy().into_owned()));
            out.push(s);
        }
    }
    summary.projects = project_set.len();
    if show_projects {
        summary.project_names = project_set.into_iter().collect();
    }
    summary.via_cache =
        via.into_iter().map(|((skill, commit), invocations)| CacheMatch { skill, commit, invocations }).collect();
    summary.cache_unmatched = attr.unmatched.len();
    summary.days_of_logs = oldest
        .and_then(|o| SystemTime::now().duration_since(o).ok())
        .map_or(0, |a| a.as_secs().div_ceil(86_400));
    (out, summary)
}

/// Invocations attributed through a plugin-cache copy of a repo skill.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CacheMatch {
    /// The repo skill.
    pub skill: String,
    /// The repo commit (12-char sha) whose SKILL.md the cached copy matches, or `worktree`
    /// when only the uncommitted file matches.
    pub commit: String,
    /// Invocations attributed this way.
    pub invocations: usize,
}

/// How many commits of a SKILL.md's history [`Attributor`] compares against.
const HISTORY_CAP: usize = 500;

/// Which repo skill dir (index into [`Attributor`]'s dirs) a base dir belongs to, and the
/// matching commit when it is a plugin-cache copy.
type Attribution = (usize, Option<String>);

/// Decides which repo skill (if any) an injected "Base directory for this skill:" belongs to:
/// - a path that canonicalizes under a repo skill dir (the repo itself, or a symlink to it);
/// - a path under the plugin cache (`~/.claude/plugins/cache/<marketplace>/<plugin>/...`,
///   a copy, not a link) that names a repo skill (the component after `skills/`, else the
///   nearest component from the end) AND whose `SKILL.md` has the same git blob hash as the
///   repo's SKILL.md in the working tree or in one of its last [`HISTORY_CAP`] commits
///   (renames followed). Repo skills are the discovered ones plus `plugins/<name>/skills/<name>`.
pub struct Attributor {
    root: PathBuf,
    /// Canonical repo skill dirs: discovered skills, then `plugins/<name>/skills/<name>`.
    dirs: Vec<(PathBuf, String, PathBuf)>,
    cache: Option<PathBuf>,
    /// Per repo-relative SKILL.md: blob hash → commit.
    history: HashMap<PathBuf, HashMap<String, String>>,
    memo: HashMap<String, Option<Attribution>>,
    /// Cached base dirs that named a repo skill but matched none of its SKILL.md versions.
    pub unmatched: std::collections::BTreeSet<PathBuf>,
}

impl Attributor {
    /// An attributor for `root`'s `skills`, with the plugin cache at `cache` (if any).
    pub fn new(root: &Path, skills: &[crate::steering::SkillDir], cache: Option<&Path>) -> Self {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut dirs: Vec<(PathBuf, String, PathBuf)> = skills
            .iter()
            .map(|s| {
                let d = root.join(&s.dir);
                (d.canonicalize().unwrap_or(d), s.name.clone(), s.skill_md.clone())
            })
            .collect();
        let mut extra = Vec::new();
        for e in std::fs::read_dir(root.join("plugins")).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = PathBuf::from("plugins").join(&name).join("skills").join(&name);
            if root.join(&rel).join("SKILL.md").is_file() && !dirs.iter().any(|(_, n, _)| *n == name) {
                extra.push((root.join(&rel), name, rel.join("SKILL.md")));
            }
        }
        extra.sort();
        dirs.extend(extra);
        Self {
            root,
            dirs,
            cache: cache.map(|c| c.canonicalize().unwrap_or_else(|_| c.to_path_buf())),
            history: HashMap::new(),
            memo: HashMap::new(),
            unmatched: Default::default(),
        }
    }

    /// `(skill name, canonical repo dir, cached-copy commit)` for a logged base dir.
    pub fn resolve(&mut self, base: &str) -> Option<(String, PathBuf, Option<String>)> {
        if !self.memo.contains_key(base) {
            let a = self.compute(base);
            self.memo.insert(base.to_string(), a);
        }
        let (idx, commit) = self.memo.get(base).cloned().flatten()?;
        let (dir, name, _) = &self.dirs[idx];
        Some((name.clone(), dir.clone(), commit))
    }

    fn compute(&mut self, base: &str) -> Option<Attribution> {
        let p = Path::new(base.trim_end_matches('/'));
        let canon = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        if let Some(idx) = self.dirs.iter().position(|(d, _, _)| canon.starts_with(d)) {
            return Some((idx, None));
        }
        let cache = self.cache.clone()?;
        let rel = canon.strip_prefix(&cache).ok()?;
        let comps: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        let names: Vec<&String> = match comps.iter().rposition(|c| c == "skills") {
            Some(i) if i + 1 < comps.len() => vec![&comps[i + 1]],
            _ => comps.iter().rev().collect(),
        };
        let named = names.iter().find_map(|n| {
            self.dirs.iter().position(|(d, name, _)| *name == **n || d.file_name().is_some_and(|f| f == n.as_str()))
        });
        let blob = blob_hash(&self.root, &canon.join("SKILL.md"))?;
        // The named skill first; then, for a copy named after no repo skill (a skill renamed
        // since that version was published), every other skill: an exact SKILL.md match is
        // the evidence either way.
        let order: Vec<usize> = match named {
            Some(i) => vec![i],
            None => (0..self.dirs.len()).collect(),
        };
        for idx in order {
            if let Some(c) = self.commit_of(idx, &blob) {
                return Some((idx, Some(c)));
            }
        }
        if named.is_some() {
            self.unmatched.insert(canon);
        }
        None
    }

    /// The commit at which skill `idx`'s SKILL.md had blob `blob`.
    fn commit_of(&mut self, idx: usize, blob: &str) -> Option<String> {
        let repo_md = self.dirs[idx].2.clone();
        let root = self.root.clone();
        self.history.entry(repo_md.clone()).or_insert_with(|| history(&root, &repo_md)).get(blob).cloned()
    }
}

/// The git blob hash of `file` (`git hash-object`), `None` if it cannot be read.
fn blob_hash(root: &Path, file: &Path) -> Option<String> {
    if !file.is_file() {
        return None;
    }
    let out = std::process::Command::new("git").arg("-C").arg(root).arg("hash-object").arg(file).output().ok()?;
    let h = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && h.len() >= 40).then_some(h)
}

/// Blob hash → commit (12-char sha) for the repo-relative `path`: the blobs `path` had in
/// its last [`HISTORY_CAP`] commits (newest wins), then the working-tree file as `worktree`
/// if it matches none. Only the working-tree entry outside a git repo.
fn history(root: &Path, path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let log = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "--follow", "--no-abbrev", "--raw", "--format=commit %H"])
        .arg(format!("-n{HISTORY_CAP}"))
        .arg("--")
        .arg(path)
        .output();
    if let Ok(o) = log {
        let mut commit = String::new();
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            if let Some(c) = line.strip_prefix("commit ") {
                commit = c.chars().take(12).collect();
            } else if let Some(raw) = line.strip_prefix(':') {
                // `:old_mode new_mode old_blob new_blob status\tpath`
                if let Some(blob) = raw.split_whitespace().nth(3).filter(|b| !b.chars().all(|c| c == '0')) {
                    out.entry(blob.to_string()).or_insert_with(|| commit.clone());
                }
            }
        }
    }
    if let Some(h) = blob_hash(root, &root.join(path)) {
        out.entry(h).or_insert_with(|| "worktree".to_string());
    }
    out
}

/// Cheap pre-check before parsing: does any raw "Base directory for this skill:" value in
/// the log text resolve to a repo skill?
fn mentions_base_under(text: &str, attr: &mut Attributor) -> bool {
    const MARK: &str = "Base directory for this skill: ";
    text.match_indices(MARK).any(|(i, _)| {
        let rest = &text[i + MARK.len()..];
        let end = rest.find(['"', '\\', '\n']).unwrap_or(rest.len());
        attr.resolve(rest[..end].trim()).is_some()
    })
}

/// Keep only the Skill calls whose base directory resolves to a repo skill (see
/// [`Attributor`]) and the calls that mention that base directory; `None` if no call is
/// attributed. Paths under a plugin-cache copy are rewritten to the repo skill's dir so the
/// skill-file columns map them. Also returns `(skill, commit)` per cache-attributed call.
pub fn reduce(mut s: Session, attr: &mut Attributor) -> Option<(Session, Vec<(String, String)>)> {
    use serde_json::{json, Value};
    let mut forms: Vec<String> = Vec::new();
    let mut rewrites: Vec<(String, String)> = Vec::new();
    let mut cached: Vec<(String, String)> = Vec::new();
    let mut keep_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for c in s.calls.iter_mut().filter(|c| c.name == "Skill") {
        let Some(base) = s.base_dirs.get(&c.id) else { continue };
        let Some((name, dir, commit)) = attr.resolve(base) else { continue };
        keep_ids.insert(c.id.clone());
        c.input = json!({ "skill": name });
        let base = base.trim_end_matches('/').to_string();
        let canon =
            Path::new(&base).canonicalize().map_or_else(|_| base.clone(), |p| p.to_string_lossy().into_owned());
        let dir = dir.to_string_lossy().into_owned();
        for f in [&base, &canon, &dir] {
            if !forms.contains(f) {
                forms.push(f.clone());
            }
        }
        if let Some(commit) = commit {
            cached.push((name, commit));
            for from in [base, canon] {
                if !rewrites.iter().any(|(f, _)| *f == from) {
                    rewrites.push((from, dir.clone()));
                }
            }
        }
    }
    if keep_ids.is_empty() {
        return None;
    }
    let mentions = |v: &Value| {
        let text = v.to_string();
        forms.iter().any(|f| text.contains(f.as_str()))
    };
    s.calls.retain(|c| keep_ids.contains(&c.id) || (c.name != "Skill" && mentions(&c.input)));
    // Longest prefix first, so a shorter form never half-rewrites a longer one.
    rewrites.sort_by_key(|r| std::cmp::Reverse(r.0.len()));
    if !rewrites.is_empty() {
        for c in s.calls.iter_mut().filter(|c| c.name != "Skill") {
            let mut text = c.input.to_string();
            for (from, to) in &rewrites {
                text = text.replace(from.as_str(), to.as_str());
            }
            if let Ok(v) = serde_json::from_str(&text) {
                c.input = v;
            }
        }
    }
    // Grep hits: only those inside the skill's directory, rewritten like the inputs.
    for c in &mut s.calls {
        c.grep_hits.retain(|(p, _)| forms.iter().any(|f| p.starts_with(f.as_str())));
        for (p, _) in &mut c.grep_hits {
            if let Some((from, to)) = rewrites.iter().find(|(from, _)| p.starts_with(from.as_str())) {
                *p = format!("{to}{}", &p[from.len()..]);
            }
        }
    }
    s.base_dirs.retain(|id, _| keep_ids.contains(id));
    s.injected.retain(|id, _| keep_ids.contains(id));
    s.injected_hash.retain(|id, _| keep_ids.contains(id));
    // Subagent dispatches are another project's activity, not this repo's skill use.
    s.dispatches.clear();
    // Texts: only the kept skills' bodies and the skill files the kept calls read.
    let keep: std::collections::HashSet<u64> =
        s.injected_hash.values().copied().chain(s.calls.iter().filter_map(|c| c.read_text.map(|r| r.1))).collect();
    s.texts.retain(|h, _| keep.contains(h));
    s.loads.clear();
    s.listed.clear();
    s.test_path = None;
    s.altered = true;
    (s.arm, s.model, s.steering_hash) = (None, None, None);
    Some((s, cached))
}

/// Parse `14d`, `12h`, `2w`, `30m` into a duration.
pub fn parse_since(s: &str) -> anyhow::Result<Duration> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().map_err(|_| anyhow::anyhow!("bad --since `{s}` (use e.g. 14d, 12h, 2w)"))?;
    let secs = match unit {
        "m" => 60,
        "h" => 3600,
        "d" | "" => 86_400,
        "w" => 7 * 86_400,
        _ => anyhow::bail!("bad --since unit in `{s}` (use m, h, d or w)"),
    };
    Ok(Duration::from_secs(n * secs))
}
