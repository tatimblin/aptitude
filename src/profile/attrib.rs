//! Attribution of session activity onto steering lines: what gives `profile --pprof` measured
//! depth below the file frame.
//!
//! - hot lines: each tool call traced to the steering line that names it (script,
//!   subcommand, flags, path, command), with its outcome;
//! - reads: `Read` (with `offset`/`limit`) and `Grep` content hits, per line read;
//! - residency: how many API calls each loaded file sat through after it entered context;
//! - edges: which reference line led to a skill file being opened.
//!
//! Facts only: a call is attributed only when one line is the unique best match; ambiguous
//! calls are counted in `unattributed`, never guessed.
//!
//! Which lines can match a call: those of the steering in context when the call was made.
//! Files from the session's `loads` (at their attachment's timestamp), a skill's `SKILL.md`
//! after its `Skill` call, and a skill file after a `Read` of it that ran.
//!
//! - **Bash.** A command that mentions a script (a file of an in-context skill, or a
//!   `script`/`path` reference of an in-context line) matches the lines mentioning that
//!   script, code lines first (fenced, or with an inline code span). They are scored by
//!   [`crate::evidence::prescription_score`]: subcommand 4, each shared `--flag` 1, same shape 1,
//!   then fewer flags the line has and the command lacks; a line continued with `\` is
//!   scored as one. A subcommand that no candidate shares matches nothing. A command with no script
//!   matches code spans that run the same command word and subcommand, scored by shared
//!   flags; each simple command lands on its own unique best line (a call running two
//!   prescribed commands counts once on each).
//! - **Read / Edit / Write / NotebookEdit / Glob / Grep.** The target path matches lines
//!   whose `path`/`script` refs resolve to it (exact 2, a directory containing it 1),
//!   resolving each ref against the source's directory, its skill's directory and the repo
//!   root.
//! - **Skill.** Skipped: an invocation, not an action a line prescribes.
//! - **Other tools.** Not considered.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::measure::{is_build_artifact, Context, PathMap};
use super::session::{Call, Session};
use crate::evidence::{flags_after, mentions_script, prescription_score, subcommand_after};
use crate::parser::ToolOutcome;
use crate::steering::{ItemKind, RefKind, SourceKind};
use crate::trigger::detect::skill_matches;

/// Labels shared by every sample of one session (pprof string labels).
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub struct Labels {
    /// `user` | `run` | `installed`.
    pub origin: String,
    /// Repo-relative test path, for runs.
    pub test: Option<String>,
    /// `as_is` | `without_context` | `variant` | `trigger`, for runs.
    pub arm: Option<String>,
    /// Model, for runs.
    pub model: Option<String>,
    /// Steering hash, for runs.
    pub steering_hash: Option<String>,
}

impl Labels {
    /// The labels of session `s`.
    pub fn of(s: &Session) -> Labels {
        Labels {
            origin: match s.origin {
                super::session::Origin::User => "user",
                super::session::Origin::Run => "run",
                super::session::Origin::Installed => "installed",
            }
            .to_string(),
            test: s.test_path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            arm: s.arm.clone(),
            model: s.model.clone(),
            steering_hash: s.steering_hash.clone(),
        }
    }
}

/// What landed on one steering line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct LineHits {
    /// Tool calls attributed to this line (any outcome).
    pub actions: u64,
    /// Of those, denied.
    pub denials: u64,
    /// Of those, errored.
    pub errors: u64,
    /// Times this line was read (a `Read` covering it, whole-file or ranged; a `Grep` content hit).
    pub reads: u64,
}

/// How long a loaded file stayed in context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Residency {
    /// Times it entered context.
    pub loads: u64,
    /// Sum over loads of (file tokens × API calls from the load to the session's end or the
    /// next compaction, inclusive).
    pub token_calls: u64,
    /// The same, priced in input-token equivalents: the first call writes the cache (1.25),
    /// each later call reads it (0.1).
    pub weighted: u64,
}

/// Everything attributed from a set of sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Attribution {
    /// `(repo-relative steering path, 1-based line, agent)` → hits; agent is `main` or `subagent`.
    pub lines: BTreeMap<(String, u32, String), LineHits>,
    /// Repo-relative steering path → residency.
    pub residency: BTreeMap<String, Residency>,
    /// `(from path, from line, to path)` → opens of `to` attributed to that reference line.
    pub edges: BTreeMap<(String, u32, String), u64>,
    /// Tool calls that matched no steering line, or tied between lines.
    pub unattributed: u64,
    /// Tool calls considered for a hot line (Bash and the path tools; never Skill or other
    /// tools): attributed + `unattributed`.
    pub considered: u64,
    /// Of `unattributed`, the calls where two or more lines tied for the best match.
    pub ties: u64,
}

/// One steering source as attribution sees it.
struct Src {
    /// Repo-relative path (the key).
    key: String,
    kind: SourceKind,
    tokens: u32,
    /// Repo-relative directory of the owning skill.
    skill_dir: Option<PathBuf>,
    /// The file's lines (empty if unreadable).
    lines: Vec<String>,
    /// Per line: inside a code block.
    code: Vec<bool>,
    /// Per line: the line joined with its `\\` continuation lines.
    logical: Vec<String>,
    /// `(line, repo-relative candidate paths)` of each `path`/`script` ref.
    refs: Vec<(u32, Vec<String>)>,
    /// For a skill: files of the skill, relative to its dir (`scripts/x.py`).
    skill_files: Vec<String>,
}

struct Index<'a> {
    srcs: Vec<Src>,
    by_key: HashMap<String, usize>,
    map: PathMap<'a>,
    ctx: &'a Context<'a>,
}

fn join_rel(base: &Path, rel: &str) -> Option<String> {
    let rel = rel.trim_end_matches('/');
    let rel = rel.split('#').next().unwrap_or(rel);
    if rel.is_empty() {
        return None;
    }
    let mut out: Vec<String> = base.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            p => out.push(p.to_string()),
        }
    }
    Some(out.join("/"))
}

impl<'a> Index<'a> {
    fn new(ctx: &'a Context<'a>) -> Self {
        let mut srcs = Vec::new();
        let mut by_key = HashMap::new();
        for s in ctx.model.sources.iter().filter(|s| !is_build_artifact(&s.path)) {
            let key = s.path.to_string_lossy().into_owned();
            let skill_dir = ctx.skills.iter().find(|d| s.path.starts_with(&d.dir)).map(|d| d.dir.clone());
            let text = std::fs::read_to_string(ctx.root.join(&s.path)).unwrap_or_default();
            let lines: Vec<String> = text.lines().map(String::from).collect();
            let mut code = vec![false; lines.len()];
            let logical: Vec<String> = (0..lines.len())
                .map(|i| {
                    let mut t = lines[i].clone();
                    let mut j = i;
                    while t.trim_end().ends_with('\\') && j + 1 < lines.len() {
                        t = format!("{} {}", t.trim_end().trim_end_matches('\\'), lines[j + 1].trim());
                        j += 1;
                    }
                    t
                })
                .collect();
            let mut refs = Vec::new();
            for it in ctx.model.items.iter().filter(|i| i.source == s.path) {
                if it.kind == ItemKind::Code {
                    for l in it.lines.0..=it.lines.1 {
                        if let Some(c) = code.get_mut(l as usize - 1) {
                            *c = true;
                        }
                    }
                }
                for r in it.refs.iter().filter(|r| matches!(r.kind, RefKind::Path | RefKind::Script)) {
                    let v = r.value.trim_start_matches("./");
                    let mut cands = Vec::new();
                    let mut bases: Vec<PathBuf> = Vec::new();
                    if r.qualifier.is_none() {
                        bases.push(s.path.parent().map(Path::to_path_buf).unwrap_or_default());
                    }
                    if let Some(sd) = &skill_dir {
                        bases.push(sd.clone());
                    }
                    if r.qualifier.is_none() {
                        bases.push(PathBuf::new());
                    }
                    for b in bases {
                        if let Some(p) = join_rel(&b, v) {
                            if !cands.contains(&p) {
                                cands.push(p);
                            }
                        }
                    }
                    if !cands.is_empty() {
                        refs.push((r.line, cands));
                    }
                }
            }
            by_key.insert(key.clone(), srcs.len());
            srcs.push(Src {
                key,
                kind: s.kind,
                tokens: s.tokens,
                skill_dir,
                lines,
                code,
                logical,
                refs,
                skill_files: Vec::new(),
            });
        }
        // Skill files, relative to the skill dir, on each skill's SKILL.md.
        let all: Vec<(String, Option<PathBuf>)> = srcs.iter().map(|s| (s.key.clone(), s.skill_dir.clone())).collect();
        for s in srcs.iter_mut().filter(|s| s.kind == SourceKind::Skill) {
            let Some(sd) = s.skill_dir.clone() else { continue };
            s.skill_files = all
                .iter()
                .filter(|(_, d)| d.as_ref() == Some(&sd))
                .filter_map(|(k, _)| Path::new(k).strip_prefix(&sd).ok().map(|p| p.to_string_lossy().into_owned()))
                .filter(|r| r != "SKILL.md")
                .collect();
        }
        Index { srcs, by_key, map: PathMap::new(ctx.root, ctx.skills), ctx }
    }

    /// The source index of a logged path, if it is a steering source.
    fn source_of(&self, abs: &str, s: &Session) -> Option<usize> {
        let (key, _) = self.map.key(abs, s);
        self.by_key.get(&key).copied()
    }

    /// The SKILL.md source of a Skill call.
    fn skill_md_of(&self, c: &Call, s: &Session) -> Option<usize> {
        let param = c.input.get("skill").and_then(Value::as_str)?.trim_start_matches('/');
        if let Some(d) = self.ctx.skills.iter().find(|d| skill_matches(param, &d.name)) {
            return self.by_key.get(&*d.skill_md.to_string_lossy()).copied();
        }
        let base = s.base_dirs.get(&c.id)?;
        self.source_of(&format!("{}/SKILL.md", base.trim_end_matches('/')), s)
    }
}

/// The outcome of matching one call against the in-context lines.
enum Match {
    /// Not a call that lines prescribe (Skill, other tools).
    Skip,
    /// No line matches.
    None,
    /// Several lines tie for the best match: `(source index, 1-based line)` of each.
    Tie(Vec<(usize, u32)>),
    /// `(source index, 1-based line)`: one line, or (plain commands) one per prescribed
    /// simple command of the call.
    Lines(Vec<(usize, u32)>),
}

/// The unique best of `(score, source, line)` candidates.
fn unique_best(mut cands: Vec<(u32, usize, u32)>) -> Match {
    cands.sort();
    cands.dedup();
    let Some(&(best, s, l)) = cands.last() else { return Match::None };
    if cands.iter().filter(|c| c.0 == best).count() > 1 {
        Match::Tie(cands.iter().filter(|c| c.0 == best).map(|c| (c.1, c.2)).collect())
    } else {
        Match::Lines(vec![(s, l)])
    }
}

/// Inline code spans of a markdown line (text between backtick pairs).
fn code_spans(line: &str) -> Vec<&str> {
    line.split('`').skip(1).step_by(2).collect()
}

/// How much line `l` (0-based) of `src` reads as a command for `needle`: 2 inside a code
/// block, 1 when `needle` sits in an inline code span, else 0.
fn code_tier(src: &Src, l: usize, needle: &str) -> u8 {
    if src.code.get(l).copied().unwrap_or(false) {
        2
    } else if code_spans(&src.lines[l]).iter().any(|s| mentions_script(s, needle)) {
        1
    } else {
        0
    }
}

/// Shell builtins that never identify a prescribing line.
const TRIVIAL: &[&str] = &["cd", "echo", "printf", "export", "set", "true", "false", "sleep", "test", "[", "exit", "source", "."];

/// `(command word, subcommand, --flags)` of each simple command in `text`.
fn simple_commands(text: &str) -> Vec<(String, Option<String>, Vec<String>)> {
    let mut out = Vec::new();
    let text = text.replace("&&", "\n").replace("||", "\n");
    for simple in text.split(['\n', ';', '|', '&', '(', ')']) {
        let words: Vec<&str> = simple
            .split_whitespace()
            .map(|w| w.trim_matches(|c| c == '"' || c == '\''))
            .skip_while(|w| *w == "$" || (w.contains('=') && !w.starts_with('-')) || *w == "sudo" || *w == "env")
            .collect();
        let Some(first) = words.first() else { continue };
        let word = first.rsplit('/').next().unwrap_or(first).to_string();
        if word.is_empty() || TRIVIAL.contains(&word.as_str()) || !word.starts_with(|c: char| c.is_ascii_alphanumeric()) {
            continue;
        }
        let sub = words.get(1).filter(|w| {
            let mut ch = w.chars();
            ch.next().is_some_and(|c| c.is_ascii_alphabetic()) && ch.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ':')
        });
        let flags = words
            .iter()
            .skip(1)
            .filter(|w| w.len() > 2 && w.starts_with("--"))
            .map(|w| w.split('=').next().unwrap_or(w).to_string())
            .collect();
        out.push((word, sub.map(|s| s.to_string()), flags));
    }
    out
}

fn bash_match(ix: &Index, active: &[usize], cmd: &str) -> Match {
    // Script names the command mentions: files of in-context skills, script/path refs.
    let mut names: Vec<String> = Vec::new();
    for &a in active {
        let src = &ix.srcs[a];
        // Files the refs name (repo-relative), and the same relative to the skill dir.
        let files: Vec<&String> =
            src.refs.iter().flat_map(|(_, c)| c.iter()).filter(|p| ix.ctx.root.join(p).is_file()).collect();
        let src_dir = Path::new(&src.key).parent().map(Path::to_path_buf).unwrap_or_default();
        let in_skill = files.iter().flat_map(|p| {
            [src.skill_dir.as_deref(), Some(src_dir.as_path())]
                .into_iter()
                .flatten()
                .filter_map(|d| Path::new(p).strip_prefix(d).ok().map(|r| r.to_string_lossy().into_owned()))
                .collect::<Vec<_>>()
        });
        let all: Vec<String> =
            src.skill_files.iter().cloned().chain(in_skill).chain(files.iter().map(|p| (*p).clone())).collect();
        for n in all {
            if n.contains('/') && !names.contains(&n) && mentions_script(cmd, &n) {
                names.push(n);
            }
        }
    }
    if !names.is_empty() {
        // Per line, the best score over the names it mentions.
        let mut cands: Vec<(u32, usize, u32)> = Vec::new();
        for name in &names {
            let mut found: Vec<(usize, usize)> = Vec::new();
            for &a in active {
                for (l, text) in ix.srcs[a].lines.iter().enumerate() {
                    if mentions_script(text, name) {
                        found.push((a, l));
                    }
                }
            }
            // Prescriptions first: code blocks, then inline code, then prose.
            let top = found.iter().map(|&(a, l)| code_tier(&ix.srcs[a], l, name)).max().unwrap_or(0);
            found.retain(|&(a, l)| code_tier(&ix.srcs[a], l, name) == top);
            let logical = |a: usize, l: usize| ix.srcs[a].logical[l].as_str();
            if let Some(sub) = subcommand_after(cmd, name) {
                if !found.iter().any(|&(a, l)| subcommand_after(logical(a, l), name).as_ref() == Some(&sub)) {
                    continue;
                }
            }
            let ours = flags_after(cmd, name);
            for (a, l) in found {
                // Tiebreak: fewer flags the line has and the command does not.
                let extra = flags_after(logical(a, l), name).difference(&ours).count().min(99) as u32;
                let score = prescription_score(cmd, name, logical(a, l)).0 * 100 + (99 - extra);
                let line = l as u32 + 1;
                match cands.iter_mut().find(|c| c.1 == a && c.2 == line) {
                    Some(c) => c.0 = c.0.max(score),
                    None => cands.push((score, a, line)),
                }
            }
        }
        return unique_best(cands);
    }
    // Plain commands against code blocks and inline code spans. Each simple command of the
    // call lands on its own unique best line; a call that runs two prescribed commands
    // counts on both lines.
    let mut matched: Vec<(usize, u32)> = Vec::new();
    let mut tie = false;
    for (word, sub, flags) in simple_commands(cmd) {
        let mut cands: Vec<(u32, usize, u32)> = Vec::new();
        for &a in active {
            let src = &ix.srcs[a];
            for (l, text) in src.lines.iter().enumerate() {
                let segs: Vec<&str> = if src.code[l] { vec![src.logical[l].as_str()] } else { code_spans(text) };
                let best = segs
                    .iter()
                    .flat_map(|seg| simple_commands(seg))
                    .filter(|(w, s, _)| *w == word && *s == sub)
                    .map(|(_, s, f)| 2 + if s.is_some() { 4 } else { 0 } + f.iter().filter(|x| flags.contains(x)).count() as u32)
                    .max();
                if let Some(score) = best {
                    cands.push((score, a, l as u32 + 1));
                }
            }
        }
        match unique_best(cands) {
            Match::Lines(v) => {
                for x in v {
                    if !matched.contains(&x) {
                        matched.push(x);
                    }
                }
            }
            Match::Tie(_) => tie = true,
            _ => {}
        }
    }
    match (matched.is_empty(), tie) {
        (false, _) => Match::Lines(matched),
        (true, true) => Match::Tie(Vec::new()),
        (true, false) => Match::None,
    }
}

/// The target path of a path tool, absolute.
fn target_path(c: &Call, cwd: Option<&str>) -> Option<String> {
    let key = match c.name.as_str() {
        "Read" | "Edit" | "Write" | "MultiEdit" => "file_path",
        "NotebookEdit" | "NotebookRead" => "notebook_path",
        "Glob" | "Grep" => "path",
        _ => return None,
    };
    let p = c.input.get(key).and_then(Value::as_str)?;
    Some(match cwd {
        Some(cwd) if !p.starts_with('/') => format!("{}/{}", cwd.trim_end_matches('/'), p),
        _ => p.to_string(),
    })
}

fn path_match(ix: &Index, active: &[usize], target: &str, s: &Session) -> Match {
    let (key, _) = ix.map.key(target, s);
    let forms: Vec<&str> = match key.strip_prefix("workspace:") {
        Some(rel) => vec![rel],
        None => vec![key.as_str()],
    };
    let mut cands = Vec::new();
    for &a in active {
        for (line, paths) in &ix.srcs[a].refs {
            let score = paths
                .iter()
                .map(|p| {
                    if forms.iter().any(|f| f == p) {
                        2
                    } else if forms.iter().any(|f| f.starts_with(&format!("{p}/"))) {
                        1
                    } else {
                        0
                    }
                })
                .max()
                .unwrap_or(0);
            if score > 0 {
                cands.push((score, a, *line));
            }
        }
    }
    unique_best(cands)
}

/// The enclosing markdown headings of line `l` (1-based) in `src`: `(level, line)`, outermost
/// first. Lines inside code blocks are never headings.
fn heading_path(src: &Src, l: u32) -> Vec<(usize, u32)> {
    let mut path: Vec<(usize, u32)> = Vec::new();
    for (i, text) in src.lines.iter().enumerate().take(l as usize) {
        if src.code.get(i).copied().unwrap_or(false) {
            continue;
        }
        let level = text.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&level) && text[level..].starts_with(' ') {
            path.retain(|&(lv, _)| lv < level);
            path.push((level, i as u32 + 1));
        }
    }
    path
}

/// For lines tied in one source: the line of the deepest heading enclosing them all, if any.
/// Lines in different sources have no common heading.
fn common_heading(ix: &Index, tied: &[(usize, u32)]) -> Option<(usize, u32)> {
    let (&(a, first), rest) = tied.split_first()?;
    if rest.iter().any(|&(b, _)| b != a) {
        return None;
    }
    let mut common = heading_path(&ix.srcs[a], first);
    for &(_, l) in rest {
        let p = heading_path(&ix.srcs[a], l);
        let n = common.iter().zip(&p).take_while(|(x, y)| x == y).count();
        common.truncate(n);
    }
    common.last().map(|&(_, line)| (a, line))
}

/// API calls strictly after `ts`, up to the next compaction after `ts` (or the end).
fn calls_resident(s: &Session, ts: &str) -> u64 {
    let end = s.compactions.iter().find(|c| c.as_str() > ts);
    s.api_calls.iter().filter(|a| a.as_str() > ts && end.is_none_or(|e| a.as_str() < e.as_str())).count() as u64
}

fn add_residency(out: &mut Attribution, key: &str, tokens: u64, calls: u64) {
    let r = out.residency.entry(key.to_string()).or_default();
    r.loads += 1;
    r.token_calls += tokens * calls;
    if calls > 0 {
        r.weighted += (tokens * 125 + tokens * 10 * (calls - 1)).div_ceil(100);
    }
}

/// The 1-based line range a Read covers: `offset` is the first line, `limit` the count.
fn read_range(c: &Call, len: usize) -> std::ops::RangeInclusive<u32> {
    let off = c.input.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1);
    let lim = c.input.get("limit").and_then(Value::as_u64).unwrap_or(len as u64);
    let end = (off + lim).saturating_sub(1).min(len as u64);
    (off as u32)..=(end as u32)
}

fn ran(c: &Call) -> bool {
    !matches!(c.outcome, Some(ToolOutcome::Denied) | Some(ToolOutcome::Error))
}

/// Attribute `sessions` onto the steering of `ctx`.
pub fn attribute(ctx: &Context, sessions: &[Session]) -> Attribution {
    let ix = Index::new(ctx);
    let mut out = Attribution::default();
    for s in sessions {
        attribute_one(&ix, s, &mut out);
    }
    out
}

fn attribute_one(ix: &Index, s: &Session, out: &mut Attribution) {
    let cwd = s.cwd.as_deref();
    let mut active: Vec<usize> = Vec::new();
    let activate = |active: &mut Vec<usize>, i: usize| {
        if !active.contains(&i) {
            active.push(i);
        }
    };
    let mut loads: Vec<(String, usize, u32)> = Vec::new();
    for l in &s.loads {
        let (key, repo) = ix.map.key(&l.path, s);
        if !repo {
            continue; // outside the repo (`~/.claude/CLAUDE.md`, a workspace-only file)
        }
        let idx = ix.by_key.get(&key).copied();
        let tokens = idx.map_or(l.tokens, |i| ix.srcs[i].tokens);
        add_residency(out, &key, u64::from(tokens), calls_resident(s, &l.ts));
        if let Some(i) = idx {
            loads.push((l.ts.clone(), i, tokens));
        }
    }
    loads.sort_by(|a, b| a.0.cmp(&b.0));
    let mut next_load = 0;
    let agent = |c: &Call| if c.subagent { "subagent" } else { "main" };

    for c in &s.calls {
        while next_load < loads.len() && loads[next_load].0 <= c.ts {
            activate(&mut active, loads[next_load].1);
            next_load += 1;
        }
        // Hot line.
        let m = if c.name == "Bash" {
            c.input.get("command").and_then(Value::as_str).map_or(Match::None, |cmd| bash_match(ix, &active, cmd))
        } else if let Some(t) = target_path(c, cwd) {
            path_match(ix, &active, &t, s)
        } else if matches!(c.name.as_str(), "Glob" | "Grep") {
            Match::None
        } else {
            Match::Skip
        };
        match m {
            Match::Skip => {}
            Match::None => {
                out.considered += 1;
                out.unattributed += 1;
            }
            Match::Tie(_) => {
                out.considered += 1;
                out.unattributed += 1;
                out.ties += 1;
            }
            Match::Lines(v) => {
                out.considered += 1;
                for (a, l) in v {
                    let h = out.lines.entry((ix.srcs[a].key.clone(), l, agent(c).to_string())).or_default();
                    h.actions += 1;
                    match c.outcome {
                        Some(ToolOutcome::Denied) => h.denials += 1,
                        Some(ToolOutcome::Error) => h.errors += 1,
                        _ => {}
                    }
                }
            }
        }
        // Reads.
        if matches!(c.name.as_str(), "Read" | "NotebookRead") && ran(c) {
            if let Some(i) = target_path(c, cwd).and_then(|t| ix.source_of(&t, s)) {
                let src = &ix.srcs[i];
                for l in read_range(c, src.lines.len()) {
                    out.lines.entry((src.key.clone(), l, agent(c).to_string())).or_default().reads += 1;
                }
                if matches!(src.kind, SourceKind::Skill | SourceKind::SkillFile) {
                    // Edge: the reference line of the same skill, in context, that names it.
                    if src.kind == SourceKind::SkillFile && src.skill_dir.is_some() {
                        let same: Vec<usize> =
                            active.iter().copied().filter(|&a| ix.srcs[a].skill_dir == src.skill_dir).collect();
                        let invoked = same.iter().any(|&a| ix.srcs[a].kind == SourceKind::Skill);
                        if invoked {
                            let edge = match path_match(ix, &same, &target_path(c, cwd).unwrap_or_default(), s) {
                                Match::Lines(v) => Some(v[0]),
                                // Tied lines of one file: the closest heading enclosing them all.
                                Match::Tie(v) => common_heading(ix, &v),
                                _ => None,
                            };
                            if let Some((a, l)) = edge {
                                *out.edges.entry((ix.srcs[a].key.clone(), l, src.key.clone())).or_insert(0) += 1;
                            }
                        }
                    }
                    if !c.subagent {
                        let range = read_range(c, src.lines.len());
                        let covered = u64::from(range.end().saturating_sub(*range.start()) + 1).min(src.lines.len() as u64);
                        let tokens = if src.lines.is_empty() {
                            u64::from(src.tokens)
                        } else {
                            u64::from(src.tokens) * covered / src.lines.len() as u64
                        };
                        add_residency(out, &src.key, tokens, calls_resident(s, &c.ts));
                    }
                    activate(&mut active, i);
                }
            }
        }
        for (p, l) in &c.grep_hits {
            if let Some(i) = ix.source_of(p, s) {
                out.lines.entry((ix.srcs[i].key.clone(), *l, agent(c).to_string())).or_default().reads += 1;
            }
        }
        // A skill's body enters context at its invocation.
        if c.name == "Skill" && c.outcome != Some(ToolOutcome::Denied) {
            if let Some(i) = ix.skill_md_of(c, s) {
                if !c.subagent {
                    let tokens = u64::from(ix.srcs[i].tokens);
                    add_residency(out, &ix.srcs[i].key, tokens, calls_resident(s, &c.ts));
                }
                activate(&mut active, i);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{json, Value};

    use super::*;
    use crate::profile::collect::{reduce, Attributor};
    use crate::profile::session::{parse_texts, Origin};
    use crate::steering::{self, SteeringConfig};

    const CLAUDE_MD: &str = "# Proj\n\nRun `make check` before commit.\n\nSee `docs/guide.md` for details.\n";
    const SKILL_MD: &str = "---\nname: foo\ndescription: does foo\n---\n# Foo\n\n```bash\npython3 scripts/run.py add --at 3\npython3 scripts/run.py list\n```\n\nRead `references/a.md` for the format.\nThen `references/b.md` for more.\nMention `references/b.md` here too.\n";

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().canonicalize().unwrap();
        write(&r.join("CLAUDE.md"), CLAUDE_MD);
        write(&r.join("docs/guide.md"), "guide\n");
        write(&r.join("skills/foo/SKILL.md"), SKILL_MD);
        write(&r.join("skills/foo/references/a.md"), "1\n2\n3\n4\n5\n");
        write(&r.join("skills/foo/references/b.md"), "b\n");
        write(&r.join("skills/foo/scripts/run.py"), "print(1)\n");
        (d, r)
    }

    fn with_ctx<T>(root: &Path, f: impl FnOnce(&Context) -> T) -> T {
        let model = steering::build(root, &SteeringConfig::default()).unwrap();
        let skills = steering::discover::skills(root).unwrap();
        let ctx = Context { root, model: &model, skills: &skills, ledger: &[] };
        f(&ctx)
    }

    struct Log {
        lines: Vec<String>,
        n: u32,
        cwd: String,
    }

    impl Log {
        fn new(cwd: &str) -> Self {
            Log { lines: Vec::new(), n: 0, cwd: cwd.to_string() }
        }
        fn push(&mut self, mut v: Value) {
            self.n += 1;
            v["timestamp"] = json!(format!("2026-11-01T00:00:{:02}.000Z", self.n));
            v["uuid"] = json!(format!("u{}", self.n));
            v["cwd"] = json!(self.cwd);
            self.lines.push(v.to_string());
        }
        fn startup(&mut self, path: &str, content: &str) {
            self.push(json!({"type":"attachment","attachment":{"type":"instructions","files":[{"path":path,"type":"Project","content":content}]}}));
        }
        fn prompt(&mut self, text: &str) {
            self.push(json!({"type":"user","message":{"role":"user","content":text}}));
        }
        /// One API call making one tool call; `outcome`: ok | error | denied.
        fn call(&mut self, id: &str, name: &str, input: Value, outcome: &str, result: &str) {
            self.push(json!({"type":"assistant","message":{"id":format!("msg-{id}"),"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}}));
            let mut r = json!({"type":"user","toolUseResult":{},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":result,"is_error":outcome != "ok"}]}});
            if outcome == "denied" {
                r["permissionDecision"] = json!({"decision":"reject"});
            }
            self.push(r);
        }
        fn invoke(&mut self, id: &str, base: &str, args: &str) {
            self.call(id, "Skill", json!({"skill":"foo","args":args}), "ok", "Launching skill: foo");
            self.push(json!({"type":"user","isMeta":true,"sourceToolUseID":id,"message":{"role":"user","content":[{"type":"text","text":format!("Base directory for this skill: {base}\n\nbody")}]}}));
        }
        fn api(&mut self, id: &str) {
            self.push(json!({"type":"assistant","message":{"id":id,"content":[{"type":"text","text":"x"}]}}));
        }
        fn compact(&mut self) {
            self.push(json!({"type":"system","subtype":"compact_boundary","content":"Conversation compacted"}));
        }
        fn session(&self) -> Session {
            parse_texts(Path::new("s.jsonl"), Origin::Run, &self.lines.join("\n"), &[], 4.0)
        }
    }

    fn hits(a: &Attribution, path: &str, line: u32) -> LineHits {
        a.lines.get(&(path.to_string(), line, "main".to_string())).copied().unwrap_or_default()
    }

    #[test]
    fn session_outcomes_api_calls_and_compactions() {
        let mut l = Log::new("/w");
        l.call("t1", "Bash", json!({"command":"ls"}), "denied", "no");
        l.call("t2", "Bash", json!({"command":"false"}), "error", "exit 1");
        // One API response split over two lines with the same message id.
        l.api("m1");
        l.api("m1");
        l.compact();
        l.call("t3", "Grep", json!({"pattern":"x","path":"/w/a.md","output_mode":"content"}), "ok", "3:x\n4-ctx\n9:x");
        l.call("t4", "Grep", json!({"pattern":"x","output_mode":"content"}), "ok", "sub/b.md:12:x\nsub/b.md-13-y\n/abs/c.md:2:z");
        let s = l.session();
        let out: Vec<_> = s.calls.iter().map(|c| c.outcome).collect();
        assert_eq!(
            out,
            [Some(ToolOutcome::Denied), Some(ToolOutcome::Error), Some(ToolOutcome::Success), Some(ToolOutcome::Success)]
        );
        assert_eq!(s.api_calls.len(), 5, "t1, t2, m1 (once), t3, t4");
        assert_eq!(s.compactions.len(), 1);
        assert_eq!(s.calls[2].grep_hits, [("/w/a.md".to_string(), 3), ("/w/a.md".to_string(), 9)]);
        assert_eq!(s.calls[3].grep_hits, [("/w/sub/b.md".to_string(), 12), ("/abs/c.md".to_string(), 2)]);
    }

    #[test]
    fn denied_script_call_lands_on_its_prescribing_line() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), CLAUDE_MD);
        // Before the skill is in context: nothing to match.
        l.call("t0", "Bash", json!({"command":format!("python3 {r}/skills/foo/scripts/run.py add --at 1")}), "ok", "");
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        l.call("t2", "Bash", json!({"command":format!("python3 {r}/skills/foo/scripts/run.py add --at 5")}), "denied", "no");
        l.call("t3", "Bash", json!({"command":"SKILL_DIR=x; python3 \"$SKILL_DIR\"/scripts/run.py list"}), "error", "boom");
        l.call("t4", "Bash", json!({"command":"make check"}), "ok", "");
        l.call("t5", "Bash", json!({"command":"python3 scripts/run.py remove"}), "ok", "");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let add = hits(&a, "skills/foo/SKILL.md", 8);
        assert_eq!((add.actions, add.denials, add.errors), (1, 1, 0));
        let list = hits(&a, "skills/foo/SKILL.md", 9);
        assert_eq!((list.actions, list.denials, list.errors), (1, 0, 1));
        assert_eq!(hits(&a, "CLAUDE.md", 3).actions, 1, "make check");
        // t0 (not in context yet) and t5 (a subcommand no line shares).
        assert_eq!((a.considered, a.unattributed, a.ties), (5, 2, 0));
    }

    #[test]
    fn ties_are_unattributed_and_unique_refs_make_edges() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        l.call("t2", "Read", json!({"file_path":format!("{r}/skills/foo/references/b.md")}), "ok", "b");
        l.call("t3", "Read", json!({"file_path":format!("{r}/skills/foo/references/a.md")}), "ok", "a");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        assert_eq!((a.unattributed, a.ties), (1, 1), "b.md is named on two lines");
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 12).actions, 1);
        let edges: Vec<_> = a.edges.iter().map(|((f, l, t), n)| (f.as_str(), *l, t.as_str(), *n)).collect();
        // b.md's two naming lines tie: its edge goes to the heading enclosing both (`# Foo`).
        assert_eq!(
            edges,
            [("skills/foo/SKILL.md", 5, "skills/foo/references/b.md", 1), ("skills/foo/SKILL.md", 12, "skills/foo/references/a.md", 1)]
        );
    }

    #[test]
    fn ranged_read_counts_only_its_lines() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.call("t1", "Read", json!({"file_path":format!("{r}/skills/foo/references/a.md"),"offset":2,"limit":2}), "ok", "");
        l.call("t2", "Read", json!({"file_path":format!("{r}/CLAUDE.md")}), "ok", "");
        l.call("t3", "Read", json!({"file_path":format!("{r}/CLAUDE.md"),"offset":4}), "denied", "");
        l.call("t4", "Grep", json!({"pattern":"x","path":format!("{r}/CLAUDE.md"),"output_mode":"content"}), "ok", "5:See");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let reads: Vec<u64> = (1..=5).map(|n| hits(&a, "skills/foo/references/a.md", n).reads).collect();
        assert_eq!(reads, [0, 1, 1, 0, 0]);
        let reads: Vec<u64> = (1..=5).map(|n| hits(&a, "CLAUDE.md", n).reads).collect();
        assert_eq!(reads, [1, 1, 1, 1, 2], "whole file once, the denied read never, a grep hit on 5");
    }

    #[test]
    fn compaction_cuts_residency() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), CLAUDE_MD);
        l.api("m1");
        l.api("m2");
        l.compact();
        l.api("m3");
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        l.api("m4");
        let s = l.session();
        let (a, claude, skill) = with_ctx(&root, |ctx| {
            let tok = |p: &str| u64::from(ctx.model.source(Path::new(p)).unwrap().tokens);
            (attribute(ctx, &[s]), tok("CLAUDE.md"), tok("skills/foo/SKILL.md"))
        });
        let c = a.residency["CLAUDE.md"];
        assert_eq!((c.loads, c.token_calls), (1, claude * 2), "m1, m2; cut at the compaction");
        assert_eq!(c.weighted, (claude * 125 + claude * 10).div_ceil(100));
        let k = a.residency["skills/foo/SKILL.md"];
        assert_eq!((k.loads, k.token_calls), (1, skill), "only m4 after the Skill call's API call");
    }

    #[test]
    fn installed_sessions_keep_no_prompt_text() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new("/elsewhere/proj");
        l.prompt("SECRET-PROMPT please do the thing");
        l.invoke("t1", &format!("{r}/skills/foo"), "SECRET-ARGS");
        l.call("t2", "Grep", json!({"pattern":"x","path":"/elsewhere/proj","output_mode":"content"}), "ok", "notes.md:1:SECRET-HIT");
        l.call("t3", "Read", json!({"file_path":format!("{r}/skills/foo/references/a.md")}), "ok", "1");
        let skills = steering::discover::skills(&root).unwrap();
        let mut attr = Attributor::new(&root, &skills, None);
        let (s, _) = reduce(l.session(), &mut attr).expect("attributed");
        let dump = format!("{s:?}");
        assert!(!dump.contains("SECRET"), "{dump}");
        assert_eq!(s.calls.len(), 2, "the Skill call and the read of its file");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[s]));
        assert_eq!(hits(&a, "skills/foo/references/a.md", 1).reads, 1);
        assert_eq!(Labels::of(&l.session()).arm, None);
    }

    /// Debug aid on real data (read-only): `APTITUDE_ATTRIB_ROOT=<repo> cargo test --lib
    /// attrib_real -- --ignored --nocapture`. Prints counts and `path:line` keys only.
    #[test]
    #[ignore]
    fn attrib_real() {
        let Ok(root) = std::env::var("APTITUDE_ATTRIB_ROOT") else { return };
        let root = Path::new(&root).canonicalize().unwrap();
        let src = crate::profile::collect::Sources {
            projects: crate::profile::session::default_projects_dir().unwrap(),
            user: false,
            runs: true,
            sessions_glob: None,
            since: None,
            chars_per_token: 4.0,
        };
        let (sessions, _) = crate::profile::collect::gather(&root, &src);
        let a = with_ctx(&root, |ctx| attribute(ctx, &sessions));
        let mut lines: Vec<_> = a.lines.iter().filter(|(_, h)| h.actions > 0).collect();
        lines.sort_by(|x, y| y.1.actions.cmp(&x.1.actions).then(x.0.cmp(y.0)));
        eprintln!("sessions {}  considered {}  unattributed {}  ties {}", sessions.len(), a.considered, a.unattributed, a.ties);
        for ((p, l, ag), h) in lines.iter().take(10) {
            eprintln!("{p}:{l} [{ag}] actions {} denials {} errors {}", h.actions, h.denials, h.errors);
        }
        let mut reads: Vec<_> = a.lines.iter().filter(|(_, h)| h.reads > 0).collect();
        reads.sort_by_key(|x| std::cmp::Reverse(x.1.reads));
        eprintln!("lines read: {}  top: {:?}", reads.len(), reads.iter().take(3).map(|(k, h)| (k, h.reads)).collect::<Vec<_>>());
        let mut res: Vec<_> = a.residency.iter().collect();
        res.sort_by_key(|x| std::cmp::Reverse(x.1.weighted));
        for (k, r) in res.iter().take(5) {
            eprintln!("resident {k}: loads {} token_calls {} weighted {}", r.loads, r.token_calls, r.weighted);
        }
        for ((f, l, t), n) in a.edges.iter() {
            eprintln!("edge {f}:{l} -> {t}: {n}");
        }
    }
}
