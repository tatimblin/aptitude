//! Finding the session logs to profile.
//!
//! Two sources, both optional and merged:
//! - **user sessions**: `<projects>/<encoded realpath of root>/*.jsonl`, plus the dirs of
//!   the root's own worktrees (`<root>/.claude/worktrees/*`), or the files of an explicit
//!   `--sessions` glob;
//! - **aptitude runs**: the `session_log`s of the run ledger (`.aptitude/runs.jsonl`). If no
//!   ledger entry points at an existing log, the fallback scans `<projects>/*aptitude*/`
//!   sessions and keeps those that show one of this repo's skills installed in the
//!   workspace (see [`shows_repo_skill`]).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::session::{parse_file, Origin, Session};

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

/// Does an aptitude-run session show one of `skills` installed in its workspace?
///
/// Evidence: a Skill call whose injected `Base directory for this skill:` is
/// `<cwd>/.claude/skills/<name>`, or a `skill_listing` naming `<name>` that lists no plugin
/// skills (`plugin:name`), i.e. a `--setting-sources project` listing, in which only
/// project skills and built-ins appear (FACTS.md section 1).
pub fn shows_repo_skill(s: &Session, skills: &[String]) -> bool {
    let cwd = s.cwd.clone().unwrap_or_default();
    let by_base = s.base_dirs.values().any(|d| {
        skills.iter().any(|n| {
            let suffix = format!("/.claude/skills/{n}");
            d.ends_with(&suffix) && d.trim_end_matches(&suffix) == cwd.trim_end_matches('/')
        })
    });
    let project_listing = !s.listed.is_empty() && !s.listed.iter().any(|n| n.contains(':'));
    by_base || (project_listing && skills.iter().any(|n| s.listed.contains(n)))
}

/// Read the sessions selected by `src` for repo `root`. `skills` are the repo's skill names
/// (for the fallback run scan).
pub fn gather(root: &Path, src: &Sources, skills: &[String]) -> (Vec<Session>, Gathered) {
    let mut out: Vec<Session> = Vec::new();
    let mut g = Gathered::default();
    let mut seen = std::collections::HashSet::new();
    let cpt = src.chars_per_token;

    if src.user {
        let files: Vec<PathBuf> = match &src.sessions_glob {
            Some(pat) => {
                g.user_from.push(pat.clone());
                let mut v: Vec<PathBuf> = glob::glob(pat).into_iter().flatten().flatten().collect();
                v.sort();
                v
            }
            None => user_dirs(&src.projects, root)
                .into_iter()
                .flat_map(|d| {
                    g.user_from.push(d.display().to_string());
                    jsonl_in(&d)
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
                out.push(s);
                from_ledger += 1;
            }
        }
        if from_ledger > 0 {
            g.runs_from = Some("ledger".into());
        } else if !skills.is_empty() {
            g.runs_from = Some("fallback-scan".into());
            let dirs = std::fs::read_dir(&src.projects)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains("aptitude-"))
                .map(|e| e.path());
            let mut dirs: Vec<PathBuf> = dirs.collect();
            dirs.sort();
            for d in dirs {
                for f in jsonl_in(&d) {
                    if !recent(&f, src.since) || !seen.insert(f.clone()) {
                        continue;
                    }
                    if let Ok(s) = parse_file(&f, Origin::Run, cpt) {
                        if shows_repo_skill(&s, skills) {
                            out.push(s);
                        }
                    }
                }
            }
        }
    }
    (out, g)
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
