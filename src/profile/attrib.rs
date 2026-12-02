//! Attribution of session activity onto steering lines: what gives `profile --pprof` measured
//! depth below the file frame.
//!
//! - hot lines: each tool call traced to the steering line that names it (script,
//!   subcommand, flags, path, command), with its outcome;
//! - reads: `Read` (with `offset`/`limit`), Bash `cat` / `head` / `sed -n 'A,Bp'` of a
//!   steering file (the same, residency included), and `Grep` content hits, per line read;
//! - residency: how many API calls each loaded file sat through after it entered context;
//! - edges: which reference line led to a skill file being opened. When several lines of
//!   the skill name it equally, the one inside the section (deepest heading) of the skill's
//!   most recent hot line, if exactly one is; else the closest heading enclosing them all.
//!
//! - calls: per line, the failed calls (denied, errored) and the permission prompts the
//!   user answered with an approval (`decided_by` `user_*`), with the sessions, commands and
//!   reasons behind them: what `profile`'s findings list. One call is one entry, on its
//!   primary line.
//!
//! Versions: a session's line numbers belong to the text it saw. When that differs from the
//! working tree, calls are matched against the text the session saw (see
//! [`super::versions`] for where it comes from) and each hit is mapped onto the current file
//! through a line diff. An unchanged line lands on its current line; a changed or deleted one
//! lands under its nearest surviving enclosing heading as removed (`off_lines`,
//! [`Spot::Removed`]), never on a current line; with no text for the version, under the
//! file as an older version ([`Spot::Older`]).
//!
//! Facts only: a call is attributed only when one line is the unique best match; ambiguous
//! calls are counted in `unattributed`, never guessed.
//!
//! Which lines can match a call: those of the steering in context when the call was made.
//! Files from the session's `loads` (at their attachment's timestamp), a skill's `SKILL.md`
//! after its `Skill` call, and a skill file after a read of it that ran.
//!
//! Command lines are those inside a shell fence (`bash`, `sh`, `zsh`, `shell`, `console` or
//! unlabeled), outside heredoc bodies, plus inline code spans of two or more words outside
//! fences. YAML/JSON/other fences and heredoc bodies are data, in a doc and in a command.
//!
//! - **Bash.** [`crate::steering::prescribe`], the one function run evidence uses too: the
//!   command (heredoc bodies dropped) is split into its simple commands (parts); each lands
//!   on its own unique best line. One that mentions a script (a file of an in-context skill,
//!   or a `script`/`path` reference of an in-context line) matches the lines mentioning
//!   that script, command lines first, then inline code, then the rest, scored by
//!   subcommand 4, each shared `--flag` 1, same shape 1, then fewer flags the line has and
//!   the command lacks; flag values never count; a line continued with `\` is scored as
//!   one. A subcommand that no candidate shares matches nothing. Any other part matches
//!   command lines that run the same command word and subcommand, scored by shared flags.
//!   pprof's `actions` count the call on each part's line; the findings count it once, on
//!   its first part's line (primary), naming the others as `also`, and add the
//!   `needs-approval` finding that predicted it only when the call exhibits its construct
//!   (for a variable, where the version the session saw set it).
//! - **Read / Edit / Write / NotebookEdit / Glob / Grep.** The target path matches lines
//!   whose `path`/`script` refs resolve to it: exactly 3, as a template 2 (placeholders such
//!   as `YYYY-MM-DD`, `<name>`, `{x}`, `*` match within one path segment). A directory ref
//!   matches only the directory itself (a Glob or Grep of it), never files under it, and
//!   never from a heading. Refs resolve against the source's directory, its skill's
//!   directory and the repo root.
//! - **Skill.** Skipped: an invocation, not an action a line prescribes.
//! - **Other tools.** Not considered.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::measure::{is_build_artifact, Context, PathMap};
use super::session::{skill_body, text_hash, Call, Session};
use super::versions::{epoch, line_map, skill_version, History, Via};
use crate::steering::prescribe::{line_kinds, logical_lines, mentions_script, prescribe, split_commands, strip_heredocs, DocRef};
use crate::steering::shell::Ask;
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
    /// Of the attributed calls, those the user approved at a permission prompt.
    pub prompts: u64,
}

/// Where a hit landed in the working tree's file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Spot {
    /// A current line (1-based): the session's line is unchanged there.
    Line(u32),
    /// A line of the session's version that changed or was deleted since.
    Removed {
        /// `(current line, text)` of its nearest enclosing heading that survives.
        heading: Option<(u32, String)>,
        /// The old line, trimmed.
        text: String,
    },
    /// A version of the file whose text is unknown.
    Older,
}

/// Where a hit off the current lines landed, for pprof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub enum OffLine {
    /// A removed line, under the current line of its nearest surviving enclosing heading.
    Removed(Option<u32>),
    /// A version of the file whose text is unknown.
    Older,
}

/// Failed calls or answered permission prompts that landed on one [`Spot`].
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CallTally {
    /// Calls.
    pub calls: u64,
    /// Of those, from a session that saw another version of the file (mapped by a diff).
    pub from_older: u64,
    /// Of those, mapped from a version inferred from git by time (`via: git-time`).
    pub via_git_time: u64,
    /// Of those, denied.
    pub denied: u64,
    /// Of those, errored.
    pub errored: u64,
    /// Sessions (log paths) with at least one.
    pub sessions: BTreeSet<PathBuf>,
    /// By decision (`user_once`, `config`, ...).
    pub decided_by: BTreeMap<String, u64>,
    /// By command (Bash) or target path, as called.
    pub targets: BTreeMap<String, u64>,
    /// By reason (first line of the result text of a failed call).
    pub reasons: BTreeMap<String, u64>,
    /// The lines of the calls' other parts (a compound command), counted here only: `:77`,
    /// `other.md:12`, `a line removed since`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub also: BTreeMap<String, u64>,
    /// The `needs-approval` finding that predicted the calls, when the call exhibits its
    /// construct: `lint: needs-approval` (on this line), `variable set at :53 (lint:
    /// needs-approval)`, `variable set at old line 76, removed since`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub lint: BTreeMap<String, u64>,
}

/// `text` with the session's cwd written as `.` (and `./` dropped), in both macOS forms
/// (`/private/var/...` and `/var/...`): run workspaces are temp dirs.
fn relative_to_cwd(text: &str, cwd: Option<&str>) -> String {
    let Some(cwd) = cwd.map(|c| c.trim_end_matches('/')).filter(|c| c.len() > 1) else { return text.to_string() };
    let mut out = text.to_string();
    let mut forms = vec![cwd.to_string()];
    if let Some(short) = cwd.strip_prefix("/private") {
        forms.push(short.to_string());
    }
    for f in forms {
        out = out.replace(&format!("{f}/"), "").replace(&f, ".");
    }
    out
}

impl CallTally {
    fn add(&mut self, s: &Session, c: &Call, via: Option<Via>) {
        self.calls += 1;
        self.from_older += u64::from(via.is_some());
        self.via_git_time += u64::from(via == Some(Via::GitTime));
        match c.outcome {
            Some(ToolOutcome::Denied) => self.denied += 1,
            Some(ToolOutcome::Error) => self.errored += 1,
            _ => {}
        }
        self.sessions.insert(s.path.clone());
        if let Some(d) = c.decided_by {
            *self.decided_by.entry(d.as_str().to_string()).or_default() += 1;
        }
        let target = c.input.get("command").or_else(|| c.input.get("file_path")).or_else(|| c.input.get("path"));
        if let Some(t) = target.and_then(Value::as_str) {
            *self.targets.entry(relative_to_cwd(t, s.cwd.as_deref())).or_default() += 1;
        }
        if let Some(r) = &c.reason {
            *self.reasons.entry(r.clone()).or_default() += 1;
        }
    }
}

/// How long a loaded file stayed in context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Residency {
    /// Times it entered context.
    pub loads: u64,
    /// Sum over loads of (file tokens × API calls from the load to the session's end or the
    /// next compaction, inclusive), priced in input-token equivalents: the first call writes
    /// the cache (1.25), each later call reads it (0.1).
    pub weighted: u64,
}

/// Everything attributed from a set of sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Attribution {
    /// `(repo-relative steering path, 1-based line, agent)` → hits; agent is `main` or `subagent`.
    pub lines: BTreeMap<(String, u32, String), LineHits>,
    /// Hits from other versions that map to no current line: `(path, where, agent)`.
    pub off_lines: BTreeMap<(String, OffLine, String), LineHits>,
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
    /// `(repo-relative path, spot)` → failed calls (denied or errored) attributed there.
    pub failures: BTreeMap<(String, Spot), CallTally>,
    /// The same for calls the user approved at a permission prompt.
    pub prompts: BTreeMap<(String, Spot), CallTally>,
    /// Failed calls (denied or errored) in all sessions, attributed or not.
    pub failed_calls: u64,
    /// Calls the user approved at a permission prompt, attributed or not.
    pub prompted_calls: u64,
}

/// Which version of a source a [`Src`] is.
#[derive(Clone)]
enum Version {
    /// The working tree's.
    Current,
    /// Another version: per line (0-based), the current line it is unchanged as.
    Mapped {
        to_current: Vec<Option<u32>>,
        /// 1-based lines the text covers (a ranged read covers a slice).
        known: std::ops::RangeInclusive<u32>,
        via: Via,
    },
    /// Another version whose text is unknown.
    Unknown,
}

/// Where line `l` of a [`Src`] lands in the working tree.
enum Place {
    /// A current line, and how its version was known (`None`: the working tree's).
    Line(u32, Option<Via>),
    /// A changed or deleted line.
    Removed { heading: Option<(u32, String)>, text: String, via: Via },
    /// A version with unknown text.
    Older,
}

impl Place {
    fn spot(self) -> (Spot, Option<Via>) {
        match self {
            Place::Line(l, via) => (Spot::Line(l), via),
            Place::Removed { heading, text, via } => (Spot::Removed { heading, text }, Some(via)),
            Place::Older => (Spot::Older, None),
        }
    }
}

/// One steering source (one version of it) as attribution sees it.
#[derive(Clone)]
struct Src {
    /// Repo-relative path (the key).
    key: String,
    /// Index of the working tree's version of this source.
    base: usize,
    version: Version,
    /// [`text_hash`] of the working-tree text (for SKILL.md: of its body).
    hash: u64,
    kind: SourceKind,
    tokens: u32,
    /// Repo-relative directory of the owning skill.
    skill_dir: Option<PathBuf>,
    /// The file's lines (empty if unreadable).
    lines: Vec<String>,
    /// Per line: inside a code block.
    code: Vec<bool>,
    /// Per line: a command line, inside a shell fence (`bash`, `sh`, `zsh`, `shell`,
    /// `console` or unlabeled) and not in a heredoc body.
    shell: Vec<bool>,
    /// Per line: a markdown heading.
    heading: Vec<bool>,
    /// Per line: the line joined with its `\\` continuation lines.
    logical: Vec<String>,
    /// `(line, repo-relative candidate paths)` of each `path`/`script` ref.
    refs: Vec<(u32, Vec<String>)>,
    /// Per entry of `refs`: the candidates that are templates (`rules/YYYY-MM-DD.xml`,
    /// `scripts/<name>.py`), as anchored patterns.
    templates: Vec<Vec<regex::Regex>>,
    /// Per entry of `refs`: the ref names a directory (written with a trailing `/`, or one
    /// of its candidates is a directory in the repo).
    dir_ref: Vec<bool>,
    /// For a skill: files of the skill, relative to its dir (`scripts/x.py`).
    skill_files: Vec<String>,
    /// The `needs-approval` constructs of its shell blocks ([`crate::steering::shell::doc_asks`]).
    asks: Vec<(usize, Ask)>,
}

impl Src {
    /// The lines as [`prescribe`] reads them.
    fn doc(&self) -> DocRef<'_> {
        DocRef { lines: &self.lines, logical: &self.logical, shell: &self.shell, code: &self.code }
    }
}

struct Index<'a> {
    /// The working tree's sources, then other versions as sessions show them.
    srcs: Vec<Src>,
    /// Key → index of the working tree's version.
    by_key: HashMap<String, usize>,
    map: PathMap<'a>,
    ctx: &'a Context<'a>,
    /// `(base, text hash, first line)` → index of that version (cached across sessions).
    variants: HashMap<(usize, u64, u32), usize>,
    /// Base → its unknown version.
    unknown: HashMap<usize, usize>,
    resolver: crate::steering::refs::Resolver,
    history: History,
}

/// A [`Src`] of `text` (path `rel`, its `items`), as the working tree's version.
fn make_src(
    ctx: &Context,
    rel: &Path,
    kind: SourceKind,
    tokens: u32,
    skill_dir: Option<PathBuf>,
    text: &str,
    items: &[&crate::steering::Item],
) -> Src {
    let lines: Vec<String> = text.lines().map(String::from).collect();
    let mut code = vec![false; lines.len()];
    let (shell, heading) = line_kinds(text, lines.len());
    let logical = logical_lines(&lines);
    let mut refs = Vec::new();
    let mut templates = Vec::new();
    let mut dir_ref = Vec::new();
    for it in items {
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
                bases.push(rel.parent().map(Path::to_path_buf).unwrap_or_default());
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
                let is_dir = r.value.ends_with('/') || cands.iter().any(|p| ctx.root.join(p).is_dir());
                templates.push(cands.iter().filter_map(|p| template(p)).collect());
                dir_ref.push(is_dir);
                refs.push((r.line, cands));
            }
        }
    }
    let hash = if kind == SourceKind::Skill { text_hash(skill_body(text)) } else { text_hash(text) };
    Src {
        key: rel.to_string_lossy().into_owned(),
        base: 0,
        version: Version::Current,
        hash,
        kind,
        tokens,
        skill_dir,
        lines,
        code,
        shell,
        heading,
        logical,
        refs,
        templates,
        dir_ref,
        skill_files: Vec::new(),
        asks: crate::steering::shell::doc_asks(text),
    }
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

/// A template path ref (`rules/proposed/YYYY-MM-DD.xml`, `scripts/<name>.py`, `a/{x}.md`,
/// `logs/*.json`) as an anchored pattern: each placeholder matches within one path segment
/// (`**` and `...` across segments). None for a literal path, or when the last segment has
/// no literal letter or digit left (`<file>` alone names nothing).
fn template(path: &str) -> Option<regex::Regex> {
    if !crate::steering::refs::is_placeholder(path) {
        return None;
    }
    let dated = path.contains("YYYY");
    let mut re = String::from("^");
    let mut last_literal = false;
    let mut i = 0;
    let b = path.as_bytes();
    while i < path.len() {
        let rest = &path[i..];
        let (pat, len): (&str, usize) = if rest.starts_with("**") {
            (".*", 2)
        } else if rest.starts_with("...") {
            (".*", 3)
        } else if rest.starts_with('…') {
            (".*", '…'.len_utf8())
        } else if rest.starts_with('*') {
            ("[^/]*", 1)
        } else if rest.starts_with('?') {
            ("[^/]", 1)
        } else if let Some(close) = ["<>", "{}", "[]"].iter().find_map(|p| {
            let (o, c) = (p.as_bytes()[0], p.as_bytes()[1]);
            (b[i] == o).then(|| rest.find(c as char)).flatten()
        }) {
            ("[^/]+", close + 1)
        } else if let Some(var) = rest.strip_prefix('$') {
            let n = var
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '{' || c == '}'))
                .map_or(rest.len(), |n| n + 1);
            ("[^/]+", n)
        } else if rest.starts_with("YYYY") {
            (r"\d{4}", 4)
        } else if dated && ["MM", "DD", "HH"].iter().any(|t| rest.starts_with(t)) {
            (r"\d{2}", 2)
        } else if rest.starts_with("Www") {
            (r"W\d{2}", 3)
        } else if rest.starts_with("XXX") {
            let n = rest.find(|c: char| c != 'X').unwrap_or(rest.len());
            ("[^/]+", n)
        } else {
            let c = rest.chars().next()?;
            if c == '/' {
                last_literal = false;
            } else if c.is_ascii_alphanumeric() {
                last_literal = true;
            }
            re.push_str(&regex::escape(&c.to_string()));
            i += c.len_utf8();
            continue;
        };
        re.push_str(pat);
        i += len;
    }
    re.push('$');
    if !last_literal {
        return None;
    }
    regex::Regex::new(&re).ok()
}

/// The steering-relevant reads in a Bash command: `cat FILE...` (whole files), `head [-n N]
/// FILE...` (the first N lines, default 10), `sed -n 'A[,B]p' FILE...`. Each as `(path as
/// written, first line, line count or None for the rest)`.
fn bash_reads(cmd: &str) -> Vec<(String, u64, Option<u64>)> {
    let mut out = Vec::new();
    for simple in split_commands(&strip_heredocs(cmd), true) {
        let mut words: Vec<String> = Vec::new();
        let mut redirect = false;
        for w in simple.split_whitespace() {
            if redirect {
                redirect = false;
                continue;
            }
            if w.trim_start_matches(|c: char| c.is_ascii_digit()).starts_with(['>', '<']) {
                redirect = w.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches(['>', '<', '&']).is_empty();
                continue;
            }
            words.push(w.trim_matches(|c| c == '"' || c == '\'').to_string());
        }
        let words: Vec<String> = words.into_iter().skip_while(|w| (w.contains('=') && !w.starts_with('-')) || w == "sudo").collect();
        let Some(first) = words.first() else { continue };
        let args = &words[1..];
        match first.rsplit('/').next().unwrap_or(first) {
            "cat" => {
                for a in args.iter().filter(|a| !a.starts_with('-')) {
                    out.push((a.clone(), 1, None));
                }
            }
            "head" => {
                let mut n = 10u64;
                let mut files = Vec::new();
                let mut it = args.iter();
                while let Some(a) = it.next() {
                    if a == "-n" || a == "--lines" {
                        let Some(v) = it.next().and_then(|v| v.parse().ok()) else { return out };
                        n = v;
                    } else if let Some(v) = a.strip_prefix("--lines=").or_else(|| a.strip_prefix("-n")).or_else(|| a.strip_prefix('-')) {
                        match v.parse() {
                            Ok(v) => n = v,
                            Err(_) => return out, // -c (bytes), unknown flags: not a line range
                        }
                    } else {
                        files.push(a.clone());
                    }
                }
                out.extend(files.into_iter().map(|f| (f, 1, Some(n))));
            }
            "sed" => {
                static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
                let re = RE.get_or_init(|| regex::Regex::new(r"^(\d+)(?:,(\d+|\$))?p$").unwrap());
                if args.first().map(String::as_str) != Some("-n") {
                    continue;
                }
                let Some(c) = args.get(1).and_then(|s| re.captures(s)) else { continue };
                let a: u64 = c[1].parse().unwrap_or(1).max(1);
                let count = match c.get(2).map(|m| m.as_str()) {
                    None => Some(1),
                    Some("$") => None,
                    Some(b) => Some(b.parse::<u64>().unwrap_or(a).saturating_sub(a) + 1),
                };
                for f in args[2..].iter().filter(|f| !f.starts_with('-')) {
                    out.push((f.clone(), a, count));
                }
            }
            _ => {}
        }
    }
    out
}

impl<'a> Index<'a> {
    fn new(ctx: &'a Context<'a>) -> Self {
        let mut srcs = Vec::new();
        let mut by_key = HashMap::new();
        for s in ctx.model.sources.iter().filter(|s| !is_build_artifact(&s.path)) {
            let skill_dir = ctx.skills.iter().find(|d| s.path.starts_with(&d.dir)).map(|d| d.dir.clone());
            let text = std::fs::read_to_string(ctx.root.join(&s.path)).unwrap_or_default();
            let items: Vec<&crate::steering::Item> = ctx.model.items.iter().filter(|i| i.source == s.path).collect();
            let mut src = make_src(ctx, &s.path, s.kind, s.tokens, skill_dir, &text, &items);
            src.base = srcs.len();
            by_key.insert(src.key.clone(), srcs.len());
            srcs.push(src);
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
        let resolver = crate::steering::refs::Resolver::new(
            ctx.root,
            ctx.skills.iter().map(|d| d.name.clone()).collect(),
            ctx.skills.iter().map(|d| d.dir.clone()).collect(),
        );
        Index {
            srcs,
            by_key,
            map: PathMap::new(ctx.root, ctx.skills),
            ctx,
            variants: HashMap::new(),
            unknown: HashMap::new(),
            resolver,
            history: History::new(ctx.root),
        }
    }

    /// The version of source `base` whose text (from line `start`) is `text`.
    fn variant(&mut self, base: usize, text: &str, start: u32, via: Via) -> usize {
        let start = start.max(1);
        let key = (base, text_hash(text), start);
        if let Some(&i) = self.variants.get(&key) {
            return i;
        }
        let rel = PathBuf::from(&self.srcs[base].key);
        // Lines before a slice are blank: they hold nothing to match.
        let full = format!("{}{text}", "\n".repeat(start as usize - 1));
        let items = if rel.extension().is_some_and(|e| e.eq_ignore_ascii_case("md")) {
            let doc = crate::steering::markdown::parse(&full);
            let sd = self.srcs[base].skill_dir.clone();
            crate::steering::load::items_for(&rel, &doc, &mut self.resolver, sd.as_deref(), 4.0)
        } else {
            Vec::new()
        };
        let b = &self.srcs[base];
        let item_refs: Vec<&crate::steering::Item> = items.iter().collect();
        let mut src = make_src(self.ctx, &rel, b.kind, b.tokens, b.skill_dir.clone(), &full, &item_refs);
        let old: Vec<&str> = text.lines().collect();
        let cur: Vec<&str> = b.lines.iter().map(String::as_str).collect();
        let mut to_current = vec![None; start as usize - 1];
        to_current.extend(line_map(&old, &cur));
        let known = start..=(start + old.len() as u32).saturating_sub(1);
        src.version = Version::Mapped { to_current, known, via };
        src.base = base;
        src.hash = b.hash;
        src.skill_files = b.skill_files.clone();
        self.srcs.push(src);
        self.variants.insert(key, self.srcs.len() - 1);
        self.srcs.len() - 1
    }

    /// The version of `base` with unknown text: matched as the working tree's, placed under
    /// the file.
    fn unknown(&mut self, base: usize) -> usize {
        if let Some(&i) = self.unknown.get(&base) {
            return i;
        }
        let mut src = self.srcs[base].clone();
        src.version = Version::Unknown;
        self.srcs.push(src);
        self.unknown.insert(base, self.srcs.len() - 1);
        self.srcs.len() - 1
    }

    /// The hash of `text` as [`Src::hash`] of `base` is taken (SKILL.md: of its body).
    fn hash_as(&self, base: usize, text: &str) -> u64 {
        if self.srcs[base].kind == SourceKind::Skill {
            text_hash(skill_body(text))
        } else {
            text_hash(text)
        }
    }

    /// The version of `base` a session logged with content hash `hash`: the working tree's
    /// when equal, else from the logged text, else from a commit with that hash, else
    /// unknown. A logged SKILL.md is its body (no frontmatter): its lines are numbered as in
    /// the commit whose body it is, when there is one, else after the working tree's
    /// frontmatter, so an old line number reads as a line of the file.
    fn logged(&mut self, base: usize, hash: u64, s: &Session) -> usize {
        if self.srcs[base].hash == hash {
            return base;
        }
        let key = self.srcs[base].key.clone();
        let skill = self.srcs[base].kind == SourceKind::Skill;
        let hash_of = move |t: &str| if skill { text_hash(skill_body(t)) } else { text_hash(t) };
        if let Some(t) = s.texts.get(&hash) {
            if !skill {
                return self.variant(base, t, 1, Via::Logged);
            }
            let current = self.srcs[base].lines.join("\n");
            let (text, start) = skill_version(&mut self.history, &key, hash, t, &current);
            return self.variant(base, &text, start, Via::Logged);
        }
        match self.history.with_hash(&key, hash, hash_of) {
            Some(t) => self.variant(base, &t, 1, Via::GitHash),
            None => self.unknown(base),
        }
    }

    /// The version of `base` a successful Read showed (`text` from line `start`), given the
    /// version `known` the session already had: that one when the text agrees with it (a
    /// slice says nothing of the rest), else the working tree's when it agrees, else the
    /// text's own.
    fn read_version(&mut self, base: usize, known: Option<usize>, start: u32, text: &str) -> usize {
        let off = start.max(1) as usize - 1;
        let agrees = |v: usize| {
            let src = &self.srcs[v];
            !matches!(src.version, Version::Unknown)
                && text.lines().enumerate().all(|(k, l)| src.lines.get(off + k).is_some_and(|c| c.trim_end() == l.trim_end()))
        };
        if let Some(v) = known.filter(|&v| agrees(v)) {
            return v;
        }
        if agrees(base) {
            return base;
        }
        self.variant(base, text, start, Via::Logged)
    }

    /// The version of `base` a session saw that logged no copy of it: the working tree's
    /// when the file was last modified before the session began (or nothing tells
    /// otherwise), else the file at the newest commit before then (`git-time`).
    fn untold(&mut self, base: usize, s: &Session) -> usize {
        let Some(start) = s.start().and_then(epoch) else { return base };
        let key = self.srcs[base].key.clone();
        let mtime = std::fs::metadata(self.ctx.root.join(&key))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        if mtime.is_none_or(|m| m <= start) {
            return base;
        }
        match self.history.at(&key, start) {
            Some(t) if self.hash_as(base, &t) != self.srcs[base].hash => self.variant(base, &t, 1, Via::GitTime),
            _ => base,
        }
    }

    /// Where line `l` (1-based) of version `a` lands in the working tree.
    fn place(&self, a: usize, l: u32) -> Place {
        let src = &self.srcs[a];
        match &src.version {
            Version::Current => Place::Line(l, None),
            Version::Unknown => Place::Older,
            Version::Mapped { to_current, known, via } => {
                if !known.contains(&l) {
                    return Place::Older;
                }
                let at = |x: u32| to_current.get(x as usize - 1).copied().flatten();
                match at(l) {
                    Some(c) => Place::Line(c, Some(*via)),
                    None => {
                        let base = &self.srcs[src.base];
                        let heading = heading_path(src, l)
                            .iter()
                            .rev()
                            .filter(|&&(_, h)| h != l)
                            .find_map(|&(_, h)| at(h))
                            .map(|c| (c, base.lines.get(c as usize - 1).map_or("", |t| t.trim()).to_string()));
                        let text = src.lines.get(l as usize - 1).map_or("", |t| t.trim()).to_string();
                        Place::Removed { heading, text, via: *via }
                    }
                }
            }
        }
    }

    /// The hits of line `l` of version `a` for `agent`, where that line lands.
    fn hits<'o>(&self, out: &'o mut Attribution, a: usize, l: u32, agent: &str) -> &'o mut LineHits {
        let key = self.srcs[a].key.clone();
        match self.place(a, l) {
            Place::Line(line, _) => out.lines.entry((key, line, agent.to_string())).or_default(),
            Place::Removed { heading, .. } => {
                out.off_lines.entry((key, OffLine::Removed(heading.map(|h| h.0)), agent.to_string())).or_default()
            }
            Place::Older => out.off_lines.entry((key, OffLine::Older, agent.to_string())).or_default(),
        }
    }

    /// Line `l` of version `a` as named from a row of version `from`'s file: `:77` (same
    /// file), `other.md:77`, `old line 76, removed since`, `an older version of other.md`.
    fn label(&self, a: usize, l: u32, from: usize) -> String {
        let same = self.srcs[a].key == self.srcs[from].key;
        let file = if same { String::new() } else { self.srcs[a].key.clone() };
        match self.place(a, l) {
            Place::Line(c, _) => format!("{file}:{c}"),
            Place::Removed { .. } if same => format!("old line {l}, removed since"),
            Place::Removed { .. } => format!("{file} old line {l}, removed since"),
            Place::Older => format!("an older version of {}", self.srcs[a].key),
        }
    }

    /// The `needs-approval` finding that predicted Bash call `c` landing on `lines`
    /// ([`crate::steering::prescribe::predicted_ask`], as run evidence names it), named from
    /// the primary line's file: on that line, `lint: needs-approval`; a variable set on
    /// another, `variable set at :53 (lint: needs-approval)` or `variable set at old line 76,
    /// removed since`.
    fn lint_note(&self, c: &Call, lines: &[(usize, u32)]) -> Option<String> {
        use crate::steering::prescribe::{exhibited, predicted_ask};
        use crate::steering::shell::AskKind;
        let cmd = c.input.get("command").and_then(Value::as_str)?;
        let ex = exhibited(cmd, c.reason.as_deref().unwrap_or(""));
        if ex.is_empty() {
            return None;
        }
        let (a0, l0) = lines[0];
        let mut seen: Vec<usize> = Vec::new();
        for &(a, _) in lines {
            if seen.contains(&a) {
                continue;
            }
            seen.push(a);
            let ls: Vec<u32> = lines.iter().filter(|x| x.0 == a).map(|x| x.1).collect();
            let Some((at, ask)) = predicted_ask(&ex, &self.srcs[a].asks, &ls) else { continue };
            let at = *at as u32;
            if a == a0 && at == l0 {
                return Some("lint: needs-approval".into());
            }
            let place = self.label(a, at, a0);
            let removed = matches!(self.place(a, at), Place::Removed { .. } | Place::Older);
            let what = if ask.kind == AskKind::AssignedVariable { "variable set at" } else { "needs-approval at" };
            return Some(if removed { format!("{what} {place}") } else { format!("{what} {place} (lint: needs-approval)") });
        }
        None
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

/// Script names (`scripts/x.py`, `references/a.md`) that in-context steering knows and
/// `cmd` mentions: files of in-context skills, and files of `script`/`path` refs.
fn script_names(ix: &Index, active: &[usize], cmd: &str) -> Vec<String> {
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
    names
}

/// A Bash command against the in-context lines: [`prescribe`] (one function with run
/// evidence). Each part lands on its own unique best line; the lines come in part order, the
/// first primary.
fn bash_match(ix: &Index, active: &[usize], cmd: &str) -> Match {
    let names = script_names(ix, active, cmd);
    let docs: Vec<DocRef> = active.iter().map(|&a| ix.srcs[a].doc()).collect();
    let p = prescribe(&docs, cmd, &names);
    let lines: Vec<(usize, u32)> = p.lines().into_iter().map(|(d, l)| (active[d], l)).collect();
    if !lines.is_empty() {
        Match::Lines(lines)
    } else if p.tied() {
        Match::Tie(Vec::new())
    } else {
        Match::None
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

/// A path tool's target against the in-context refs: a ref naming exactly that path scores
/// 3, a template ref matching it 2. A directory ref matches only its own path (a Glob or
/// Grep of that directory), never the files under it, and never from a heading line.
fn path_match(ix: &Index, active: &[usize], target: &str, s: &Session) -> Match {
    let (key, _) = ix.map.key(target, s);
    let form = key.strip_prefix("workspace:").unwrap_or(&key).trim_end_matches('/');
    let mut cands = Vec::new();
    for &a in active {
        let src = &ix.srcs[a];
        for (k, (line, paths)) in src.refs.iter().enumerate() {
            if src.dir_ref[k] && src.heading.get(*line as usize - 1).copied().unwrap_or(false) {
                continue;
            }
            let score = if paths.iter().any(|p| p == form) {
                3
            } else if src.templates[k].iter().any(|t| t.is_match(form)) {
                2
            } else {
                0
            };
            if score > 0 {
                cands.push((score, a, *line));
            }
        }
    }
    unique_best(cands)
}

/// For an edge's tied reference lines: the one tied line inside the section (deepest
/// enclosing heading) of `hot`, the skill's most recent attributed line. None when that
/// section holds none or several of them.
fn section_pick(ix: &Index, hot: (usize, u32), tied: &[(usize, u32)]) -> Option<(usize, u32)> {
    let (a, l) = hot;
    let &(level, head) = heading_path(&ix.srcs[a], l).last()?;
    let inside: Vec<(usize, u32)> =
        tied.iter().copied().filter(|&(b, t)| b == a && heading_path(&ix.srcs[a], t).contains(&(level, head))).collect();
    match inside[..] {
        [one] => Some(one),
        _ => None,
    }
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
    if calls > 0 {
        r.weighted += (tokens * 125 + tokens * 10 * (calls - 1)).div_ceil(100);
    }
}

/// The 1-based line range from line `off` (1-based) for `lim` lines (`None`: to the end).
fn line_range(off: u64, lim: Option<u64>, len: usize) -> std::ops::RangeInclusive<u32> {
    let off = off.max(1);
    let lim = lim.unwrap_or(len as u64);
    let end = (off + lim).saturating_sub(1).min(len as u64);
    (off as u32)..=(end as u32)
}

/// The 1-based line range a Read covers: `offset` is the first line, `limit` the count.
fn read_range(c: &Call, len: usize) -> std::ops::RangeInclusive<u32> {
    line_range(
        c.input.get("offset").and_then(Value::as_u64).unwrap_or(1),
        c.input.get("limit").and_then(Value::as_u64),
        len,
    )
}

fn ran(c: &Call) -> bool {
    !matches!(c.outcome, Some(ToolOutcome::Denied) | Some(ToolOutcome::Error))
}

/// Attribute `sessions` onto the steering of `ctx`.
pub fn attribute(ctx: &Context, sessions: &[Session]) -> Attribution {
    let mut ix = Index::new(ctx);
    let mut out = Attribution::default();
    for s in sessions {
        attribute_one(&mut ix, s, &mut out);
    }
    out
}

/// Per-session state of [`attribute_one`].
struct Walk<'s> {
    s: &'s Session,
    /// In-context sources: the index of the version this session has of each.
    active: Vec<usize>,
    /// Per skill dir: the most recent line a call was attributed to.
    hot: HashMap<PathBuf, (usize, u32)>,
    /// Base source index → the version this session has (absent: not yet known).
    view: HashMap<usize, usize>,
}

impl Walk<'_> {
    /// The session now has version `v` of source `base` (in context or not).
    fn set_view(&mut self, ix: &Index, base: usize, v: usize) {
        self.view.insert(base, v);
        for a in self.active.iter_mut() {
            if ix.srcs[*a].base == base {
                *a = v;
            }
        }
    }

    /// The version of `base` this session has, finding it from git when nothing was logged.
    fn view_of(&mut self, ix: &mut Index, base: usize) -> usize {
        if let Some(&v) = self.view.get(&base) {
            return v;
        }
        let v = ix.untold(base, self.s);
        self.view.insert(base, v);
        v
    }

    fn activate(&mut self, v: usize) {
        if !self.active.contains(&v) {
            self.active.push(v);
        }
    }

    /// A read of `range` of version `i` (absolute path `target`) by `c` that ran: reads on
    /// its lines; for a skill file, the edge that led to it, residency, and context.
    fn read(&mut self, ix: &Index, out: &mut Attribution, c: &Call, i: usize, range: std::ops::RangeInclusive<u32>, target: &str) {
        let src = &ix.srcs[i];
        let agent = if c.subagent { "subagent" } else { "main" };
        for l in range.clone() {
            ix.hits(out, i, l, agent).reads += 1;
        }
        if !matches!(src.kind, SourceKind::Skill | SourceKind::SkillFile) {
            return;
        }
        // Edge: the reference line of the same skill, in context, that names it.
        if let (SourceKind::SkillFile, Some(sd)) = (src.kind, &src.skill_dir) {
            let same: Vec<usize> = self.active.iter().copied().filter(|&a| ix.srcs[a].skill_dir == src.skill_dir).collect();
            if same.iter().any(|&a| ix.srcs[a].kind == SourceKind::Skill) {
                let edge = match path_match(ix, &same, target, self.s) {
                    Match::Lines(v) => Some(v[0]),
                    // Tied lines: the one in the section of the skill's latest hot line, else
                    // the closest heading enclosing them all.
                    Match::Tie(v) => {
                        self.hot.get(sd).and_then(|&h| section_pick(ix, h, &v)).or_else(|| common_heading(ix, &v))
                    }
                    _ => None,
                };
                // Only an edge from a current line: pprof's lines are the working tree's.
                if let Some((a, l)) = edge {
                    if let Place::Line(cur, _) = ix.place(a, l) {
                        *out.edges.entry((ix.srcs[a].key.clone(), cur, src.key.clone())).or_insert(0) += 1;
                    }
                }
            }
        }
        if !c.subagent {
            let covered = u64::from(range.end().saturating_sub(*range.start()) + 1).min(src.lines.len() as u64);
            let tokens = if src.lines.is_empty() {
                u64::from(src.tokens)
            } else {
                u64::from(src.tokens) * covered / src.lines.len() as u64
            };
            add_residency(out, &src.key, tokens, calls_resident(self.s, &c.ts));
        }
        self.activate(i);
    }
}

fn attribute_one(ix: &mut Index, s: &Session, out: &mut Attribution) {
    let cwd = s.cwd.as_deref();
    let mut w = Walk { s, active: Vec::new(), hot: HashMap::new(), view: HashMap::new() };
    let mut loads: Vec<(String, usize, u64)> = Vec::new();
    for l in &s.loads {
        let (key, repo) = ix.map.key(&l.path, s);
        if !repo {
            continue; // outside the repo (`~/.claude/CLAUDE.md`, a workspace-only file)
        }
        let idx = ix.by_key.get(&key).copied();
        let tokens = idx.map_or(l.tokens, |i| ix.srcs[i].tokens);
        add_residency(out, &key, u64::from(tokens), calls_resident(s, &l.ts));
        if let Some(i) = idx {
            loads.push((l.ts.clone(), i, l.hash));
        }
    }
    loads.sort_by(|a, b| a.0.cmp(&b.0));
    let mut next_load = 0;
    let agent = |c: &Call| if c.subagent { "subagent" } else { "main" };
    let abs = |p: &str| match cwd {
        Some(cwd) if !p.starts_with('/') => format!("{}/{}", cwd.trim_end_matches('/'), p),
        _ => p.to_string(),
    };

    for c in &s.calls {
        while next_load < loads.len() && loads[next_load].0 <= c.ts {
            let (_, i, hash) = loads[next_load];
            let v = ix.logged(i, hash, s);
            w.set_view(ix, i, v);
            w.activate(v);
            next_load += 1;
        }
        let failed = matches!(c.outcome, Some(ToolOutcome::Denied) | Some(ToolOutcome::Error));
        let prompted = c.decided_by.is_some_and(|d| d.is_user_approval());
        out.failed_calls += u64::from(failed);
        out.prompted_calls += u64::from(prompted);
        // Hot line.
        let m = if c.name == "Bash" {
            c.input.get("command").and_then(Value::as_str).map_or(Match::None, |cmd| bash_match(ix, &w.active, cmd))
        } else if let Some(t) = target_path(c, cwd) {
            path_match(ix, &w.active, &t, s)
        } else if matches!(c.name.as_str(), "Glob" | "Grep") {
            Match::None
        } else {
            Match::Skip
        };
        let mut hot_now: Vec<(usize, u32)> = Vec::new();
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
                    let h = ix.hits(out, a, l, agent(c));
                    h.actions += 1;
                    match c.outcome {
                        Some(ToolOutcome::Denied) => h.denials += 1,
                        Some(ToolOutcome::Error) => h.errors += 1,
                        _ => {}
                    }
                    h.prompts += u64::from(prompted);
                    hot_now.push((a, l));
                }
                // Findings: one call is one failure (or prompt), counted on its primary line
                // (its first part's); the lines of its other parts are named as `also`.
                if failed || prompted {
                    let (a0, l0) = hot_now[0];
                    let (spot, via) = ix.place(a0, l0).spot();
                    let key = (ix.srcs[a0].key.clone(), spot);
                    let also: Vec<String> = hot_now[1..].iter().map(|&(a, l)| ix.label(a, l, a0)).collect();
                    let lint = if c.name == "Bash" { ix.lint_note(c, &hot_now) } else { None };
                    let tally = |t: &mut CallTally| {
                        t.add(s, c, via);
                        for x in &also {
                            *t.also.entry(x.clone()).or_default() += 1;
                        }
                        if let Some(n) = &lint {
                            *t.lint.entry(n.clone()).or_default() += 1;
                        }
                    };
                    if failed {
                        tally(out.failures.entry(key.clone()).or_default());
                    }
                    if prompted {
                        tally(out.prompts.entry(key).or_default());
                    }
                }
            }
        }
        // Reads: Read, and Bash `cat` / `head` / `sed -n` of a steering file.
        if ran(c) {
            if matches!(c.name.as_str(), "Read" | "NotebookRead") {
                if let Some(t) = target_path(c, cwd) {
                    if let Some(base) = ix.source_of(&t, s) {
                        // The read shows the version on disk: logged text first.
                        let shown = c.read_text.and_then(|(start, h)| s.texts.get(&h).map(|t| (start, t)));
                        let i = match shown {
                            Some((start, text)) => {
                                let v = ix.read_version(base, w.view.get(&base).copied(), start, text);
                                w.set_view(ix, base, v);
                                v
                            }
                            None => w.view_of(ix, base),
                        };
                        let range = read_range(c, ix.srcs[i].lines.len());
                        w.read(ix, out, c, i, range, &t);
                    }
                }
            } else if c.name == "Bash" {
                let cmd = c.input.get("command").and_then(Value::as_str).unwrap_or("");
                for (p, off, lim) in bash_reads(cmd) {
                    let t = abs(&p);
                    if let Some(base) = ix.source_of(&t, s) {
                        let i = w.view_of(ix, base);
                        let range = line_range(off, lim, ix.srcs[i].lines.len());
                        w.read(ix, out, c, i, range, &t);
                    }
                }
            }
        }
        // The skill's latest hot line, for later edges (after this call's own reads).
        for (a, l) in hot_now {
            if let Some(sd) = &ix.srcs[a].skill_dir {
                w.hot.insert(sd.clone(), (a, l));
            }
        }
        for (p, l) in &c.grep_hits {
            if let Some(base) = ix.source_of(p, s) {
                let i = w.view_of(ix, base);
                ix.hits(out, i, *l, agent(c)).reads += 1;
            }
        }
        // A skill's body enters context at its invocation.
        if c.name == "Skill" && c.outcome != Some(ToolOutcome::Denied) {
            if let Some(base) = ix.skill_md_of(c, s) {
                let v = match s.injected_hash.get(&c.id) {
                    Some(&h) => {
                        let v = ix.logged(base, h, s);
                        w.set_view(ix, base, v);
                        v
                    }
                    None => w.view_of(ix, base),
                };
                if !c.subagent {
                    let tokens = u64::from(ix.srcs[base].tokens);
                    add_residency(out, &ix.srcs[base].key, tokens, calls_resident(s, &c.ts));
                }
                w.activate(v);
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
            // The body as the working tree has it (`body` when there is no such file).
            let file = std::fs::read_to_string(format!("{base}/SKILL.md")).unwrap_or_else(|_| "body".into());
            let body = crate::profile::session::skill_body(&file);
            self.push(json!({"type":"user","isMeta":true,"sourceToolUseID":id,"message":{"role":"user","content":[{"type":"text","text":format!("Base directory for this skill: {base}\n\n{body}")}]}}));
        }
        /// A Bash call resolved by `decision` (a `permissionDecision` object).
        fn decided(&mut self, id: &str, cmd: &str, decision: Value, result: &str) {
            let reject = decision["decision"] == "reject";
            self.push(json!({"type":"assistant","message":{"id":format!("msg-{id}"),"content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":cmd}}]}}));
            self.push(json!({"type":"user","toolUseResult":{},"permissionDecision":decision,
                "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":result,"is_error":reject}]}}));
        }
        fn invoke_body(&mut self, id: &str, base: &str, body: &str) {
            self.call(id, "Skill", json!({"skill":"foo"}), "ok", "Launching skill: foo");
            self.push(json!({"type":"user","isMeta":true,"sourceToolUseID":id,"message":{"role":"user","content":[{"type":"text","text":format!("Base directory for this skill: {base}\n\n{body}\n\nARGUMENTS: x")}]}}));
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

    fn current_body() -> &'static str {
        crate::profile::session::skill_body(SKILL_MD)
    }

    #[test]
    fn decisions_land_as_prompts_and_failures_on_lines() {
        use crate::parser::DecidedBy;
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke_body("s1", &format!("{r}/skills/foo"), current_body());
        let once = json!({"decision":"accept","source":"user_temporary","grantScope":"once"});
        let session = json!({"decision":"accept","source":"user_temporary","grantScope":"session"});
        let config = json!({"decision":"accept","source":"config","reasonType":"rule"});
        let reject = json!({"decision":"reject","source":"config","reasonCode":"bashMiss:assigned-variable"});
        l.decided("b1", "python3 scripts/run.py add --at 4", once, "ok");
        l.decided("b2", "python3 scripts/run.py add --at 5", session, "ok");
        l.decided("b3", "python3 scripts/run.py list", config, "ok");
        l.decided("b4", &format!("D={r}/skills/foo; python3 $D/scripts/run.py add"), reject.clone(), "A variable set in this command can't be checked before it runs");
        l.decided("b5", "ls /nowhere", reject, "A variable set in this command can't be checked before it runs");
        l.call("b6", "Bash", json!({"command":"python3 scripts/run.py list --x"}), "error", "Exit code 2\nboom: no such list");
        let s = l.session();
        let by: Vec<Option<DecidedBy>> = s.calls.iter().map(|c| c.decided_by).collect();
        assert_eq!(
            by,
            [None, Some(DecidedBy::UserOnce), Some(DecidedBy::UserSession), Some(DecidedBy::Config), Some(DecidedBy::Config), Some(DecidedBy::Config), None]
        );
        assert_eq!(s.calls[6].reason.as_deref(), Some("boom: no such list"));
        let a = with_ctx(&root, |ctx| attribute(ctx, &[s]));
        assert_eq!((a.failed_calls, a.prompted_calls), (3, 2));
        let md = "skills/foo/SKILL.md".to_string();
        assert_eq!(hits(&a, &md, 8).prompts, 2);
        let p = &a.prompts[&(md.clone(), Spot::Line(8))];
        assert_eq!((p.calls, p.sessions.len()), (2, 1));
        assert_eq!(p.decided_by, BTreeMap::from([("user_once".into(), 1), ("user_session".into(), 1)]));
        let f = &a.failures[&(md.clone(), Spot::Line(8))];
        assert_eq!((f.denied, f.errored), (1, 0));
        // The session's cwd reads as `.`; the reason is the result's first line.
        assert_eq!(f.targets.keys().next().unwrap(), "D=skills/foo; python3 $D/scripts/run.py add");
        assert_eq!(f.reasons.keys().next().unwrap(), "A variable set in this command can't be checked before it runs");
        let e = &a.failures[&(md.clone(), Spot::Line(9))];
        assert_eq!((e.denied, e.errored, e.reasons.keys().next().map(String::as_str)), (0, 1, Some("boom: no such list")));
        // `ls /nowhere` failed but names no line: counted, not placed.
        assert_eq!(a.failures.values().map(|t| t.calls).sum::<u64>(), 2);
    }

    /// A SKILL.md whose fix replaced a `SKILL_DIR=` line: `## Resolving script paths` is
    /// line 7, the `add` command line 12, `list` line 13.
    const FIXED_SKILL: &str = "---\nname: foo\ndescription: does foo\n---\n# Foo\n\n## Resolving script paths\n\nDo not set a shell variable; write the absolute path.\n\n```bash\npython3 scripts/run.py add --at 3\npython3 scripts/run.py list\n```\n";

    fn fixed_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        repo_with(&[
            ("CLAUDE.md", CLAUDE_MD),
            ("skills/foo/SKILL.md", FIXED_SKILL),
            ("skills/foo/scripts/run.py", "print(1)\n"),
        ])
    }

    fn reject() -> Value {
        json!({"decision":"reject","source":"user_reject"})
    }

    #[test]
    fn older_versions_map_through_a_line_diff() {
        let (_d, root) = fixed_repo();
        let r = root.to_string_lossy().into_owned();
        let base = format!("{r}/skills/foo");
        let md = "skills/foo/SKILL.md".to_string();
        let body = |t: &str| t.to_string();
        // Identical: lands on the current line, not counted as mapped.
        let mut same = Log::new(&r);
        same.invoke_body("s1", &base, crate::profile::session::skill_body(FIXED_SKILL));
        same.decided("b1", "python3 scripts/run.py add --at 1", reject(), "no");
        // A line inserted above since: the old line 5 of the body is the current line 12.
        let mut shifted = Log::new(&r);
        let old = "# Foo\n\n## Resolving script paths\n\n```bash\npython3 scripts/run.py add --at 3\npython3 scripts/run.py list\n```";
        shifted.invoke_body("s1", &base, &body(old));
        shifted.decided("b1", "python3 scripts/run.py add --at 2", reject(), "no");
        shifted.decided("b2", "python3 scripts/run.py list", reject(), "no");
        // The prescribing line was replaced since: removed, under its surviving heading.
        let mut removed = Log::new(&r);
        let old = "# Foo\n\n## Resolving script paths\n\n```bash\nSKILL_DIR=/abs/skills/foo\npython3 \"$SKILL_DIR\"/scripts/run.py add --at 3\npython3 scripts/run.py list\n```";
        removed.invoke_body("s1", &base, &body(old));
        removed.decided("b1", "SKILL_DIR=/abs/skills/foo; python3 \"$SKILL_DIR\"/scripts/run.py add --at 3", reject(), "no");
        // An old CLAUDE.md whose line changed: removed under `# Proj`.
        removed.startup(&format!("{r}/CLAUDE.md"), "# Proj\n\nRun `make check` first.\n");
        removed.decided("m1", "make check", reject(), "no");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[same.session(), shifted.session(), removed.session()]));

        let add = &a.failures[&(md.clone(), Spot::Line(12))];
        assert_eq!((add.calls, add.from_older, add.via_git_time), (2, 1, 0), "{:?}", a.failures.keys().collect::<Vec<_>>());
        let list = &a.failures[&(md.clone(), Spot::Line(13))];
        assert_eq!((list.calls, list.from_older), (1, 1));
        let gone = Spot::Removed {
            heading: Some((7, "## Resolving script paths".into())),
            text: "python3 \"$SKILL_DIR\"/scripts/run.py add --at 3".into(),
        };
        assert_eq!(a.failures[&(md.clone(), gone)].calls, 1);
        let claude = Spot::Removed { heading: Some((1, "# Proj".into())), text: "Run `make check` first.".into() };
        assert_eq!(a.failures[&("CLAUDE.md".to_string(), claude)].calls, 1);
        assert!(!a.failures.keys().any(|k| k.1 == Spot::Line(9)), "never on the fix's line");
        assert_eq!(a.failures.values().map(|t| t.calls).sum::<u64>(), 5);
        // pprof: the same, on lines and off them.
        assert_eq!(hits(&a, &md, 12).denials, 2);
        assert_eq!(hits(&a, &md, 13).denials, 1);
        assert_eq!(a.off_lines[&(md.clone(), OffLine::Removed(Some(7)), "main".into())].denials, 1);
        assert_eq!(a.off_lines[&("CLAUDE.md".into(), OffLine::Removed(Some(1)), "main".into())].denials, 1);
    }

    #[test]
    fn a_version_with_no_text_stays_under_the_file() {
        let (_d, root) = fixed_repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke_body("s1", &format!("{r}/skills/foo"), "# Foo\n\nan older body");
        l.decided("b1", "python3 scripts/run.py add --at 3", reject(), "no");
        // Its text is dropped: only the hash is known, and no commit has it.
        let mut s = l.session();
        s.texts.clear();
        let a = with_ctx(&root, |ctx| attribute(ctx, &[s]));
        let md = "skills/foo/SKILL.md".to_string();
        assert_eq!(a.failures[&(md.clone(), Spot::Older)].calls, 1);
        assert!(a.lines.is_empty(), "{:?}", a.lines);
        assert_eq!(a.off_lines[&(md, OffLine::Older, "main".into())].denials, 1);
    }

    #[test]
    fn a_read_of_an_older_skill_file_maps_its_lines() {
        let (_d, root) = repo_with(&[
            ("skills/foo/SKILL.md", "---\nname: foo\ndescription: d\n---\n# Foo\n\nRead `references/a.md`.\n"),
            ("skills/foo/references/a.md", "# A\n\nnew first\none\ntwo\n"),
        ]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("s1", &format!("{r}/skills/foo"), "");
        // Claude Code's numbered result: the file as it was (`one` on line 3, now line 4).
        let path = format!("{r}/skills/foo/references/a.md");
        l.call("r1", "Read", json!({ "file_path": path }), "ok", "     1→# A\n     2→\n     3→one\n     4→gone\n");
        let s = l.session();
        assert_eq!(s.calls[1].read_text.map(|r| r.0), Some(1));
        let a = with_ctx(&root, |ctx| attribute(ctx, &[s]));
        let f = "skills/foo/references/a.md";
        assert_eq!((hits(&a, f, 1).reads, hits(&a, f, 2).reads, hits(&a, f, 4).reads), (1, 1, 1));
        assert_eq!((hits(&a, f, 3).reads, hits(&a, f, 5).reads), (0, 0), "lines the session never saw");
        assert_eq!(a.off_lines[&(f.to_string(), OffLine::Removed(Some(1)), "main".into())].reads, 1);
    }

    fn git(root: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_AUTHOR_DATE", "2026-10-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-10-01T00:00:00Z")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(st.success());
    }

    #[test]
    fn with_nothing_logged_the_version_comes_from_git_by_time() {
        let old = "---\nname: foo\ndescription: does foo\n---\n# Foo\n\n```bash\npython3 scripts/run.py add --at 3\n```\n";
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", old), ("skills/foo/scripts/run.py", "print(1)\n")]);
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["-c", "commit.gpgsign=false", "commit", "-q", "--no-verify", "-m", "v1"]);
        // Edited after the sessions: two lines inserted above the command.
        let md = root.join("skills/foo/SKILL.md");
        std::fs::write(&md, FIXED_SKILL.replace("python3 scripts/run.py list\n", "")).unwrap();
        let later = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_900_000_000);
        std::fs::File::options().write(true).open(&md).unwrap().set_modified(later).unwrap();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        // An invocation with no injected body logged.
        l.call("s1", "Skill", json!({"skill":"foo"}), "ok", "Launching skill: foo");
        l.decided("b1", "python3 scripts/run.py add --at 3", reject(), "no");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let t = &a.failures[&("skills/foo/SKILL.md".to_string(), Spot::Line(12))];
        assert_eq!((t.calls, t.from_older, t.via_git_time), (1, 1, 1), "{:?}", a.failures.keys().collect::<Vec<_>>());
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
        assert_eq!(c.loads, 1);
        assert_eq!(c.weighted, (claude * 125 + claude * 10).div_ceil(100), "m1, m2; cut at the compaction");
        let k = a.residency["skills/foo/SKILL.md"];
        assert_eq!((k.loads, k.weighted), (1, (skill * 125).div_ceil(100)), "only m4 after the Skill call's API call");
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

    /// A repo of `files`, canonicalized.
    fn repo_with(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().canonicalize().unwrap();
        for (p, s) in files {
            write(&r.join(p), s);
        }
        (d, r)
    }

    fn bash(l: &mut Log, id: &str, cmd: &str) {
        l.call(id, "Bash", json!({ "command": cmd }), "ok", "");
    }

    #[test]
    fn heredoc_bodies_and_data_fences_are_not_commands() {
        let md = "# P\n\n```yaml\nassertions:\n  - tool: Bash\n```\n\n```bash\ntee notes.txt <<'EOF'\nmake deploy\nEOF\nmake check\n```\n\n```json\n{\"run\": \"npm test\"}\n```\n";
        let (_d, root) = repo_with(&[("CLAUDE.md", md)]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), md);
        // A heredoc writing YAML: its body is data, never a command.
        bash(&mut l, "t1", "cat > t.yaml <<'EOF'\nassertions:\n  - tool: Bash\nEOF");
        bash(&mut l, "t2", "cat > t.yaml <<-EOF\n\tassertions:\n\tEOF");
        // A line in a heredoc body of the doc prescribes nothing.
        bash(&mut l, "t3", "make deploy");
        // A JSON fence is not a command line.
        bash(&mut l, "t4", "npm test");
        bash(&mut l, "t5", "make check");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let hot: Vec<_> = a.lines.iter().filter(|(_, h)| h.actions > 0).map(|((p, l, _), h)| (p.as_str(), *l, h.actions)).collect();
        assert_eq!(hot, [("CLAUDE.md", 12, 1)], "only make check");
        assert_eq!((a.considered, a.unattributed), (5, 4));
        assert_eq!(strip_heredocs("a <<EOF\nx\nEOF\nb"), "a <<EOF\nb");
        assert_eq!(strip_heredocs("a <<< \"$x\"\nb"), "a <<< \"$x\"\nb", "a herestring has no body");
    }

    #[test]
    fn comments_and_flagless_words_prescribe_nothing() {
        // Line 4: a comment in a shell fence; 5: a command with a trailing comment; 8: prose
        // naming `claude --print`.
        let md = "# P\n\n```bash\n# go tool pprof -top out.pb.gz\nmake check  # fast\n```\n\nIt runs `claude --print`.\n";
        let (_d, root) = repo_with(&[("CLAUDE.md", md)]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), md);
        bash(&mut l, "t1", "go tool pprof -top x.pb.gz");
        bash(&mut l, "t2", "make check");
        bash(&mut l, "t3", "claude --version");
        bash(&mut l, "t4", "claude --print hi");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let hot: Vec<_> = a.lines.iter().filter(|(_, h)| h.actions > 0).map(|((p, l, _), h)| (p.as_str(), *l, h.actions)).collect();
        assert_eq!(hot, [("CLAUDE.md", 5, 1), ("CLAUDE.md", 8, 1)]);
        assert_eq!((a.considered, a.unattributed), (4, 2));
    }

    #[test]
    fn directory_refs_never_claim_the_files_under_them() {
        let md = "# P\n\n### Modules (`src/`)\n\nGenerated code lives in `gen/`.\n\nThe entry is `src/lib.rs`.\n";
        let (_d, root) = repo_with(&[("CLAUDE.md", md), ("src/lib.rs", ""), ("src/x.rs", ""), ("gen/a.rs", "")]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.startup(&format!("{r}/CLAUDE.md"), md);
        l.call("t1", "Edit", json!({"file_path":format!("{r}/src/x.rs")}), "ok", "");
        l.call("t2", "Write", json!({"file_path":format!("{r}/gen/a.rs")}), "ok", "");
        l.call("t3", "Edit", json!({"file_path":format!("{r}/src/lib.rs")}), "ok", "");
        l.call("t4", "Glob", json!({"pattern":"*.rs","path":format!("{r}/gen")}), "ok", "");
        // The heading names `src/`, but a heading prescribes nothing.
        l.call("t5", "Grep", json!({"pattern":"x","path":format!("{r}/src")}), "ok", "");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        assert_eq!(hits(&a, "CLAUDE.md", 3).actions, 0);
        assert_eq!(hits(&a, "CLAUDE.md", 5).actions, 1, "the Glob of gen/ itself");
        assert_eq!(hits(&a, "CLAUDE.md", 7).actions, 1, "the edit of the file it names");
        assert_eq!((a.considered, a.unattributed, a.ties), (5, 3, 0));
    }

    #[test]
    fn flags_pick_the_line_with_the_same_flag_set_or_tie() {
        let skill = "---\nname: foo\ndescription: d\n---\n# Foo\n\n```bash\npython3 scripts/run.py add \\\n  --cron \"x\" \\\n  --name P \\\n  --prompt \"p\"\n\npython3 scripts/run.py add \\\n  --at \"<time>\" \\\n  --prompt \"p\"\n```\n\n```bash\npython3 scripts/run.py add \\\n  --at \"2099-01-01\" --prompt \"t\" --name ProofTest\n```\n";
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", skill), ("skills/foo/scripts/run.py", "")]);
        let r = root.to_string_lossy().into_owned();
        let at = |cmd: &str| {
            let mut l = Log::new(&r);
            l.invoke("t1", &format!("{r}/skills/foo"), "");
            bash(&mut l, "t2", &format!("python3 {r}/skills/foo/scripts/run.py {cmd}"));
            let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
            let hot: Vec<u32> = a.lines.iter().filter(|(_, h)| h.actions > 0).map(|((_, l, _), _)| *l).collect();
            (hot, a.ties)
        };
        // Values (placeholder or literal) never matter; the flag set does.
        assert_eq!(at("add --at 2027-06-11T08:57 --name Y --prompt Z"), (vec![19], 0), "all three flags");
        assert_eq!(at("add --at 2027 --prompt Z"), (vec![13], 0), "no flag the command lacks");
        assert_eq!(at("add --at 2027"), (vec![13], 0), "fewest flags the command lacks");
        // `--name` alone: two lines share it and each has two flags the command lacks.
        assert_eq!(at("add --name Y"), (vec![], 1));
    }

    #[test]
    fn template_refs_match_and_beat_directory_refs() {
        let skill = "---\nname: foo\ndescription: d\n---\n# Foo\n\nDon't edit `rules/` by hand.\n\nWrite the filter to `rules/proposed/YYYY-MM-DD.xml`.\n\nOne note per topic in `notes/<topic>.md`.\n";
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", skill), ("rules/.keep", "")]);
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        l.call("t2", "Write", json!({"file_path":format!("{r}/rules/proposed/2026-11-30.xml")}), "ok", "");
        l.call("t3", "Write", json!({"file_path":format!("{r}/rules/other.xml")}), "ok", "");
        l.call("t4", "Write", json!({"file_path":format!("{r}/notes/cron.md")}), "ok", "");
        l.call("t5", "Write", json!({"file_path":format!("{r}/notes/sub/cron.md")}), "ok", "");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 7).actions, 0);
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 9).actions, 1);
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 11).actions, 1, "a placeholder stays within one segment");
        assert_eq!((a.considered, a.unattributed), (4, 2));

        let t = |p: &str| template(p).map(|r| r.as_str().to_string());
        assert_eq!(t("src/lib.rs"), None);
        assert_eq!(t("skills/foo/<file>"), None, "nothing literal left to anchor on");
        assert_eq!(t("a/{x}.md").as_deref(), Some(r"^a/[^/]+\.md$"));
        assert_eq!(t("logs/*.json").as_deref(), Some(r"^logs/[^/]*\.json$"));
        assert_eq!(t("plans/YYYY-Www.md").as_deref(), Some(r"^plans/\d{4}\-W\d{2}\.md$"));
        assert!(template("rules/proposed/YYYY-MM-DD.xml").unwrap().is_match("rules/proposed/2026-11-30.xml"));
    }

    #[test]
    fn each_script_command_of_a_compound_call_lands_on_its_line() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        let run = format!("python3 {r}/skills/foo/scripts/run.py");
        bash(&mut l, "t2", &format!("{run} add --at 1; echo ok && {run} list | head -3"));
        // A `;` inside quotes does not split.
        bash(&mut l, "t3", &format!("{run} add --at \"9;30\""));
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 8).actions, 2);
        assert_eq!(hits(&a, "skills/foo/SKILL.md", 9).actions, 1);
        assert_eq!((a.considered, a.unattributed), (2, 0));
    }

    #[test]
    fn tied_edges_follow_the_section_of_the_latest_hot_line() {
        let skill = "---\nname: foo\ndescription: d\n---\n# Foo\n\n## Add\n```bash\npython3 scripts/run.py add --at 3\n```\nDetails in `references/b.md`.\n\n## List\n```bash\npython3 scripts/run.py list\n```\nDetails in `references/b.md`.\n";
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", skill), ("skills/foo/scripts/run.py", ""), ("skills/foo/references/b.md", "b\n")]);
        let r = root.to_string_lossy().into_owned();
        let run = format!("python3 {r}/skills/foo/scripts/run.py");
        let b = format!("{r}/skills/foo/references/b.md");
        let mut l = Log::new(&r);
        l.invoke("t1", &format!("{r}/skills/foo"), "");
        // No hot line yet: the heading enclosing both.
        l.call("t2", "Read", json!({ "file_path": b }), "ok", "b");
        bash(&mut l, "t3", &format!("{run} list"));
        l.call("t4", "Read", json!({ "file_path": b }), "ok", "b");
        bash(&mut l, "t5", &format!("{run} add --at 4"));
        // A Bash `cat` is a read like Read, edge included.
        bash(&mut l, "t6", &format!("cat {b}"));
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let edges: Vec<_> = a.edges.iter().map(|((f, l, _), n)| (f.as_str(), *l, *n)).collect();
        assert_eq!(edges, [("skills/foo/SKILL.md", 5, 1), ("skills/foo/SKILL.md", 11, 1), ("skills/foo/SKILL.md", 17, 1)]);
    }

    #[test]
    fn bash_cat_head_and_sed_read_steering_lines() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        bash(&mut l, "t1", "cat CLAUDE.md");
        bash(&mut l, "t2", &format!("head -n 2 {r}/skills/foo/references/a.md && sed -n '4,5p' skills/foo/references/a.md"));
        bash(&mut l, "t3", "head -3 skills/foo/references/a.md > /dev/null; cat > CLAUDE.md <<EOF\nx\nEOF");
        l.call("t4", "Bash", json!({"command":"cat skills/foo/references/b.md"}), "denied", "");
        l.api("m1");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let reads: Vec<u64> = (1..=5).map(|n| hits(&a, "skills/foo/references/a.md", n).reads).collect();
        assert_eq!(reads, [2, 2, 1, 1, 1]);
        let reads: Vec<u64> = (1..=5).map(|n| hits(&a, "CLAUDE.md", n).reads).collect();
        assert_eq!(reads, [1; 5], "the cat, not the heredoc write");
        assert_eq!(hits(&a, "skills/foo/references/b.md", 1).reads, 0, "denied");
        assert_eq!(a.residency["skills/foo/references/a.md"].loads, 3);
        assert_eq!(bash_reads("sed -n 3p x.md; head -c 10 y.md; sed 's/a/b/' z.md"), [("x.md".to_string(), 3, Some(1))]);
    }

    /// Debug aid on real data (read-only): `APTITUDE_ATTRIB_ROOT=<repo> cargo test --lib
    /// attrib_real -- --ignored --nocapture` (`APTITUDE_ATTRIB_USER=1` adds user sessions).
    /// Prints counts and `path:line` keys only.
    #[test]
    #[ignore]
    fn attrib_real() {
        let Ok(root) = std::env::var("APTITUDE_ATTRIB_ROOT") else { return };
        let root = Path::new(&root).canonicalize().unwrap();
        let src = crate::profile::collect::Sources {
            projects: crate::profile::session::default_projects_dir().unwrap(),
            user: std::env::var_os("APTITUDE_ATTRIB_USER").is_some(),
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
            eprintln!("resident {k}: loads {} weighted {}", r.loads, r.weighted);
        }
        for ((f, l, t), n) in a.edges.iter() {
            eprintln!("edge {f}:{l} -> {t}: {n}");
        }
    }

    /// Shapes from a proof run, after the skill's fix: the session saw a body that set
    /// `SKILL_DIR` once (old line 8) and had a plugin check (old 14) and a grep (old 18); the
    /// fix removed all three and kept the `add` examples (old 24/27, now 16/19).
    const PROOF_FIXED: &str = "---\nname: foo\ndescription: d\n---\n# Foo\n\n## Check\n\n```bash\npython3 scripts/run.py status\n```\n\n## Register\n\n```bash\npython3 \"$SKILL_DIR\"/scripts/run.py add \\\n  --cron \"x\" --prompt p\n\npython3 \"$SKILL_DIR\"/scripts/run.py add \\\n  --at \"t\" --prompt p\n```\n";
    const PROOF_OLD_BODY: &str = "# Foo\n\n```bash\nSKILL_DIR=/absolute/path/to/foo\n```\n\n## Check\n\n```bash\nclaude plugin details foo 2>&1\n```\n\n```bash\ngrep -A5 Start ~/.cfg | grep -q foo\n```\n\n## Register\n\n```bash\npython3 \"$SKILL_DIR\"/scripts/run.py add \\\n  --cron \"x\" --prompt p\n\npython3 \"$SKILL_DIR\"/scripts/run.py add \\\n  --at \"t\" --prompt p\n```";

    fn proof_log(r: &str) -> Log {
        let mut l = Log::new(r);
        l.invoke_body("s1", &format!("{r}/skills/foo"), PROOF_OLD_BODY);
        let no = "This command requires approval";
        // The construct lint flags at old :8, plus the plugin check and the grep: one call.
        l.decided("b1", &format!("SKILL_DIR={r}/skills/foo; ls \"$SKILL_DIR\"; claude plugin details foo 2>&1 | head -20; grep -A5 Start ~/.cfg | grep -q foo && echo ok"), reject(), no);
        // Absolute path, no variable: the `--at` line, and no lint finding.
        l.decided("b2", &format!("python3 {r}/skills/foo/scripts/run.py add --at 2027 --prompt x"), reject(), no);
        // Another variable name, set and used: the `--at` line; the doc set its variable at old :8.
        l.decided("b3", &format!("D={r}/skills/foo; python3 $D/scripts/run.py add --at 2027 --prompt x"), reject(), no);
        // Prescribed by nothing.
        l.decided("b4", "ls /nowhere", reject(), no);
        l
    }

    #[test]
    fn a_compound_call_is_one_failure_on_its_first_part_and_names_the_removed_variable_line() {
        let (_d, root) = repo_with(&[("skills/foo/SKILL.md", PROOF_FIXED), ("skills/foo/scripts/run.py", "")]);
        let r = root.to_string_lossy().into_owned();
        let a = with_ctx(&root, |ctx| attribute(ctx, &[proof_log(&r).session()]));
        let md = "skills/foo/SKILL.md".to_string();
        let plugin = Spot::Removed { heading: Some((7, "## Check".into())), text: "claude plugin details foo 2>&1".into() };
        let t = &a.failures[&(md.clone(), plugin)];
        assert_eq!(t.calls, 1);
        assert_eq!(t.also, BTreeMap::from([("old line 18, removed since".to_string(), 1)]));
        assert_eq!(t.lint, BTreeMap::from([("variable set at old line 8, removed since".to_string(), 1)]));
        let add = &a.failures[&(md.clone(), Spot::Line(19))];
        assert_eq!((add.calls, add.from_older), (2, 2));
        assert_eq!(add.lint, BTreeMap::from([("variable set at old line 8, removed since".to_string(), 1)]), "b3 only");
        // One call is one failure: the rows sum to the traced calls; b4 is untraced.
        assert_eq!(a.failed_calls, 4);
        assert_eq!(a.failures.values().map(|t| t.calls).sum::<u64>(), 3);
        assert_eq!(a.failures.len(), 2, "the grep part is an `also`, not a row");
        // pprof still sees each part on its line.
        assert_eq!(a.off_lines[&(md, OffLine::Removed(Some(7)), "main".into())].denials, 2);
    }

    #[test]
    fn run_evidence_names_the_lines_profile_names() {
        let (d, root) = repo_with(&[("skills/foo/SKILL.md", PROOF_FIXED), ("skills/foo/scripts/run.py", "")]);
        let r = root.to_string_lossy().into_owned();
        let l = proof_log(&r);
        let log = d.path().join("run.jsonl");
        std::fs::write(&log, l.lines.join("\n")).unwrap();
        let calls = crate::parser::parse_jsonl_file(&log).unwrap();
        let trace = crate::trace::read_claude(&log, std::time::Duration::ZERO).unwrap();
        let skills = [crate::evidence::InstalledSkill { name: "foo".into(), source: root.join("skills/foo") }];
        let ev = crate::evidence::analyze(crate::evidence::EvidenceInput {
            calls: &calls,
            trace: Some(&trace),
            skills: &skills,
            ..Default::default()
        });
        type Named = (usize, bool, Vec<String>, Option<String>);
        let got: Vec<Option<Named>> = ev
            .denials
            .iter()
            .map(|d| d.prescribed.as_ref().map(|p| (p.line, p.removed, p.also.clone(), p.needs_approval_at.clone())))
            .collect();
        let old8 = Some("SKILL.md old line 8, removed since".to_string());
        assert_eq!(
            got,
            [
                Some((14, true, vec!["SKILL.md old line 18, removed since".to_string()], old8.clone())),
                Some((19, false, vec![], None)),
                Some((19, false, vec![], old8)),
                None,
            ]
        );
        assert_eq!(ev.denials[1].prescribed.as_ref().unwrap().needs_approval, None, "no variable in the call: no lint");
        let notes = ev.notes(false);
        assert!(notes[0].contains("SKILL.md old line 14 (removed since) (foo) prescribes `claude plugin details foo 2>&1`; also SKILL.md old line 18, removed since; variable set at SKILL.md old line 8, removed since"), "{notes:?}");
        assert!(!notes[1].contains("lint"), "{notes:?}");
    }
}
