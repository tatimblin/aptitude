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
//!   reasons behind them: what `profile`'s findings list. A hit in a session whose copy of
//!   the file (the logged `instructions`/`nested_memory` content, or the injected SKILL.md
//!   body) differs from the working tree is kept under the file only (line `None`): its line
//!   numbers belong to another version.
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
//! - **Bash.** The command (heredoc bodies dropped) is split into simple commands on
//!   unquoted `;`, `&&`, `||`, `|`, newlines; each lands on its own unique best line (a call
//!   running two prescribed commands counts once on each). One that mentions a script (a
//!   file of an in-context skill, or a `script`/`path` reference of an in-context line)
//!   matches the lines mentioning that script, command lines first, then inline code, then
//!   the rest. They are scored by [`crate::evidence::prescription_score`]: subcommand 4,
//!   each shared `--flag` 1, same shape 1, then fewer flags the line has and the command
//!   lacks; flag values never count; a line continued with `\` is scored as one. A
//!   subcommand that no candidate shares matches nothing. Any other simple command matches
//!   command lines that run the same command word and subcommand, scored by shared flags.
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
    /// Of the attributed calls, those the user approved at a permission prompt.
    pub prompts: u64,
}

/// Failed calls or answered permission prompts that landed on one line (or, line `None`, on
/// another version of the file).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CallTally {
    /// Calls.
    pub calls: u64,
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
    fn add(&mut self, s: &Session, c: &Call) {
        self.calls += 1;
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
    /// `(repo-relative path, line)` → failed calls (denied or errored) attributed there; line
    /// `None`: the session had another version of the file.
    pub failures: BTreeMap<(String, Option<u32>), CallTally>,
    /// The same for calls the user approved at a permission prompt.
    pub prompts: BTreeMap<(String, Option<u32>), CallTally>,
    /// Failed calls (denied or errored) in all sessions, attributed or not.
    pub failed_calls: u64,
    /// Calls the user approved at a permission prompt, attributed or not.
    pub prompted_calls: u64,
}

/// One steering source as attribution sees it.
struct Src {
    /// Repo-relative path (the key).
    key: String,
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

/// Fence languages whose lines are shell commands (`""`: an unlabeled fence).
const SHELL_LANGS: &[&str] = &["", "bash", "sh", "zsh", "shell", "console", "shell-session", "terminal"];

/// Per line of a markdown file: `(shell command line, heading)`. A command line is inside a
/// fence in [`SHELL_LANGS`] and not inside a heredoc body there.
fn line_kinds(text: &str, n: usize) -> (Vec<bool>, Vec<bool>) {
    use crate::steering::markdown::{parse, Fence};
    let mut shell = vec![false; n];
    let mut heading = vec![false; n];
    for b in parse(text).blocks {
        if b.kind == ItemKind::Heading {
            if let Some(h) = heading.get_mut(b.start as usize - 1) {
                *h = true;
            }
        }
        let mut delim: Option<String> = None;
        for l in &b.lines {
            let Fence::Inside(lang) = &l.fence else { continue };
            if !SHELL_LANGS.contains(&lang.as_str()) {
                continue;
            }
            if let Some(d) = &delim {
                if l.text.trim() == d {
                    delim = None;
                }
                continue;
            }
            // A comment line documents; it runs nothing.
            if !l.text.trim_start().starts_with('#') {
                if let Some(x) = shell.get_mut(l.no as usize - 1) {
                    *x = true;
                }
            }
            delim = heredoc_delim(&l.text);
        }
    }
    (shell, heading)
}

/// The delimiter of a heredoc opened on `line` (`<<EOF`, `<<'EOF'`, `<<-"EOF"`), if any.
fn heredoc_delim(line: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r#"(?:^|[^<])<<-?\s*['"]?([A-Za-z_][A-Za-z0-9_]*)['"]?"#).unwrap());
    re.captures(line).map(|c| c[1].to_string())
}

/// `text` without heredoc bodies: the opening line stays, the body and its delimiter go.
fn strip_heredocs(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut delim: Option<String> = None;
    for line in text.lines() {
        if let Some(d) = &delim {
            if line.trim() == d {
                delim = None;
            }
            continue;
        }
        out.push(line);
        delim = heredoc_delim(line);
    }
    out.join("\n")
}

/// The simple commands of shell `text`, split on unquoted newlines, `;`, `|`, `&` (and,
/// with `parens`, `(` and `)`). A `\` line continuation joins lines.
fn split_commands(text: &str, parens: bool) -> Vec<String> {
    let text = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    for c in text.chars() {
        if esc {
            esc = false;
            cur.push(c);
            continue;
        }
        match (quote, c) {
            (Some('"'), '\\') => esc = true,
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\\') => esc = true,
            (None, '"' | '\'') => quote = Some(c),
            (None, '\n' | ';' | '|' | '&') => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            (None, '(' | ')') if parens => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    out.push(cur);
    out.retain(|s| !s.trim().is_empty());
    out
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
            let key = s.path.to_string_lossy().into_owned();
            let skill_dir = ctx.skills.iter().find(|d| s.path.starts_with(&d.dir)).map(|d| d.dir.clone());
            let text = std::fs::read_to_string(ctx.root.join(&s.path)).unwrap_or_default();
            let lines: Vec<String> = text.lines().map(String::from).collect();
            let mut code = vec![false; lines.len()];
            let (shell, heading) = line_kinds(&text, lines.len());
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
            let mut templates = Vec::new();
            let mut dir_ref = Vec::new();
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
                        let is_dir = r.value.ends_with('/') || cands.iter().any(|p| ctx.root.join(p).is_dir());
                        templates.push(cands.iter().filter_map(|p| template(p)).collect());
                        dir_ref.push(is_dir);
                        refs.push((r.line, cands));
                    }
                }
            }
            by_key.insert(key.clone(), srcs.len());
            let hash = if s.kind == SourceKind::Skill { text_hash(skill_body(&text)) } else { text_hash(&text) };
            srcs.push(Src {
                key,
                hash,
                kind: s.kind,
                tokens: s.tokens,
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

/// How much line `l` (0-based) of `src` reads as a command for `needle`: 2 on a shell
/// command line, 1 when `needle` sits in an inline code span outside fences, else 0 (prose,
/// other fences, heredoc bodies).
fn code_tier(src: &Src, l: usize, needle: &str) -> u8 {
    if src.shell.get(l).copied().unwrap_or(false) {
        2
    } else if !src.code.get(l).copied().unwrap_or(false) && code_spans(&src.lines[l]).iter().any(|s| mentions_script(s, needle)) {
        1
    } else {
        0
    }
}

/// Shell builtins that never identify a prescribing line.
const TRIVIAL: &[&str] = &["cd", "echo", "printf", "export", "set", "true", "false", "sleep", "test", "[", "exit", "source", "."];

/// `(command word, subcommand, --flags)` of one simple command.
fn parse_simple(simple: &str) -> Option<(String, Option<String>, Vec<String>)> {
    let words: Vec<&str> = simple
        .split_whitespace()
        .map(|w| w.trim_matches(|c| c == '"' || c == '\''))
        .skip_while(|w| *w == "$" || (w.contains('=') && !w.starts_with('-')) || *w == "sudo" || *w == "env")
        // A trailing `# comment` is not part of the command.
        .take_while(|w| !w.starts_with('#'))
        .collect();
    let first = words.first()?;
    let word = first.rsplit('/').next().unwrap_or(first).to_string();
    if word.is_empty() || TRIVIAL.contains(&word.as_str()) || !word.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return None;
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
    Some((word, sub.map(|s| s.to_string()), flags))
}

/// `(command word, subcommand, --flags)` of each simple command in `text` (heredoc bodies
/// are data, never commands).
fn simple_commands(text: &str) -> Vec<(String, Option<String>, Vec<String>)> {
    split_commands(&strip_heredocs(text), true).iter().filter_map(|s| parse_simple(s)).collect()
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

/// One simple command that runs a known script, against the lines mentioning it.
fn script_match(ix: &Index, active: &[usize], cmd: &str, names: &[String]) -> Match {
    // Per line, the best score over the names it mentions.
    let mut cands: Vec<(u32, usize, u32)> = Vec::new();
    for name in names {
        let mut found: Vec<(usize, usize)> = Vec::new();
        for &a in active {
            for (l, text) in ix.srcs[a].lines.iter().enumerate() {
                if mentions_script(text, name) {
                    found.push((a, l));
                }
            }
        }
        // Prescriptions first: shell command lines, then inline code, then the rest.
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
    unique_best(cands)
}

/// One plain simple command against shell command lines and inline code spans: same
/// command word and subcommand, scored by shared flags.
fn plain_match(ix: &Index, active: &[usize], (word, sub, flags): &(String, Option<String>, Vec<String>)) -> Match {
    let mut cands: Vec<(u32, usize, u32)> = Vec::new();
    for &a in active {
        let src = &ix.srcs[a];
        for (l, text) in src.lines.iter().enumerate() {
            let segs: Vec<&str> = if src.shell[l] {
                vec![src.logical[l].as_str()]
            } else if src.code[l] {
                Vec::new()
            } else {
                // A one-word span names a thing (`git`, `fixture`); a command has arguments.
                code_spans(text).into_iter().filter(|s| s.split_whitespace().nth(1).is_some()).collect()
            };
            let best = segs
                .iter()
                .flat_map(|seg| simple_commands(seg))
                .filter(|(w, s, _)| w == word && s == sub)
                // No subcommand: the flags must agree (`claude --version` is not `claude --print`).
                .filter(|(_, s, f)| s.is_some() || (f.is_empty() && flags.is_empty()) || f.iter().any(|x| flags.contains(x)))
                .map(|(_, s, f)| 2 + if s.is_some() { 4 } else { 0 } + f.iter().filter(|x| flags.contains(x)).count() as u32)
                .max();
            if let Some(score) = best {
                cands.push((score, a, l as u32 + 1));
            }
        }
    }
    unique_best(cands)
}

/// A Bash command: each simple command lands on its own unique best line (a call running
/// two prescribed commands counts once on each). A simple command that runs a known
/// script is matched as a script command, any other as a plain command.
fn bash_match(ix: &Index, active: &[usize], cmd: &str) -> Match {
    let cmd = strip_heredocs(cmd);
    let names = script_names(ix, active, &cmd);
    let mut matched: Vec<(usize, u32)> = Vec::new();
    let mut tie = false;
    let mut take = |m: Match| match m {
        Match::Lines(v) => {
            for x in v {
                if !matched.contains(&x) {
                    matched.push(x);
                }
            }
        }
        Match::Tie(_) => tie = true,
        _ => {}
    };
    for seg in split_commands(&cmd, false) {
        let ours: Vec<String> = names.iter().filter(|n| mentions_script(&seg, n)).cloned().collect();
        if !ours.is_empty() {
            take(script_match(ix, active, &seg, &ours));
        } else {
            for simple in split_commands(&seg, true).iter().filter_map(|s| parse_simple(s)) {
                take(plain_match(ix, active, &simple));
            }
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
    let ix = Index::new(ctx);
    let mut out = Attribution::default();
    for s in sessions {
        attribute_one(&ix, s, &mut out);
    }
    out
}

/// Per-session state of [`attribute_one`].
struct Walk<'s> {
    s: &'s Session,
    /// In-context source indices.
    active: Vec<usize>,
    /// Per skill dir: the most recent line a call was attributed to.
    hot: HashMap<PathBuf, (usize, u32)>,
    /// Source indices whose in-session copy (the latest one logged) differs from the
    /// working tree.
    other_version: std::collections::HashSet<usize>,
}

impl Walk<'_> {
    /// Source `i` entered context with logged text of hash `hash`.
    fn version(&mut self, ix: &Index, i: usize, hash: u64) {
        if ix.srcs[i].hash == hash {
            self.other_version.remove(&i);
        } else {
            self.other_version.insert(i);
        }
    }

    fn activate(&mut self, i: usize) {
        if !self.active.contains(&i) {
            self.active.push(i);
        }
    }

    /// A read of `range` of source `i` (absolute path `target`) by `c` that ran: reads on
    /// its lines; for a skill file, the edge that led to it, residency, and context.
    fn read(&mut self, ix: &Index, out: &mut Attribution, c: &Call, i: usize, range: std::ops::RangeInclusive<u32>, target: &str) {
        let src = &ix.srcs[i];
        let agent = if c.subagent { "subagent" } else { "main" };
        for l in range.clone() {
            out.lines.entry((src.key.clone(), l, agent.to_string())).or_default().reads += 1;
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
                if let Some((a, l)) = edge {
                    *out.edges.entry((ix.srcs[a].key.clone(), l, src.key.clone())).or_insert(0) += 1;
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

fn attribute_one(ix: &Index, s: &Session, out: &mut Attribution) {
    let cwd = s.cwd.as_deref();
    let mut w = Walk { s, active: Vec::new(), hot: HashMap::new(), other_version: Default::default() };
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
            w.version(ix, i, hash);
            w.activate(i);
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
                    let h = out.lines.entry((ix.srcs[a].key.clone(), l, agent(c).to_string())).or_default();
                    h.actions += 1;
                    match c.outcome {
                        Some(ToolOutcome::Denied) => h.denials += 1,
                        Some(ToolOutcome::Error) => h.errors += 1,
                        _ => {}
                    }
                    h.prompts += u64::from(prompted);
                    let key = (ix.srcs[a].key.clone(), (!w.other_version.contains(&a)).then_some(l));
                    if failed {
                        out.failures.entry(key.clone()).or_default().add(s, c);
                    }
                    if prompted {
                        out.prompts.entry(key).or_default().add(s, c);
                    }
                    hot_now.push((a, l));
                }
            }
        }
        // Reads: Read, and Bash `cat` / `head` / `sed -n` of a steering file.
        if ran(c) {
            if matches!(c.name.as_str(), "Read" | "NotebookRead") {
                if let Some(t) = target_path(c, cwd) {
                    if let Some(i) = ix.source_of(&t, s) {
                        let range = read_range(c, ix.srcs[i].lines.len());
                        w.read(ix, out, c, i, range, &t);
                    }
                }
            } else if c.name == "Bash" {
                let cmd = c.input.get("command").and_then(Value::as_str).unwrap_or("");
                for (p, off, lim) in bash_reads(cmd) {
                    let t = abs(&p);
                    if let Some(i) = ix.source_of(&t, s) {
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
            if let Some(i) = ix.source_of(p, s) {
                out.lines.entry((ix.srcs[i].key.clone(), *l, agent(c).to_string())).or_default().reads += 1;
            }
        }
        // A skill's body enters context at its invocation.
        if c.name == "Skill" && c.outcome != Some(ToolOutcome::Denied) {
            if let Some(i) = ix.skill_md_of(c, s) {
                if let Some(&h) = s.injected_hash.get(&c.id) {
                    w.version(ix, i, h);
                }
                if !c.subagent {
                    let tokens = u64::from(ix.srcs[i].tokens);
                    add_residency(out, &ix.srcs[i].key, tokens, calls_resident(s, &c.ts));
                }
                w.activate(i);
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
        let p = &a.prompts[&(md.clone(), Some(8))];
        assert_eq!((p.calls, p.sessions.len()), (2, 1));
        assert_eq!(p.decided_by, BTreeMap::from([("user_once".into(), 1), ("user_session".into(), 1)]));
        let f = &a.failures[&(md.clone(), Some(8))];
        assert_eq!((f.denied, f.errored), (1, 0));
        // The session's cwd reads as `.`; the reason is the result's first line.
        assert_eq!(f.targets.keys().next().unwrap(), "D=skills/foo; python3 $D/scripts/run.py add");
        assert_eq!(f.reasons.keys().next().unwrap(), "A variable set in this command can't be checked before it runs");
        let e = &a.failures[&(md.clone(), Some(9))];
        assert_eq!((e.denied, e.errored, e.reasons.keys().next().map(String::as_str)), (0, 1, Some("boom: no such list")));
        // `ls /nowhere` failed but names no line: counted, not placed.
        assert_eq!(a.failures.values().map(|t| t.calls).sum::<u64>(), 2);
    }

    #[test]
    fn hits_from_an_older_version_stay_off_current_lines() {
        let (_d, root) = repo();
        let r = root.to_string_lossy().into_owned();
        let mut l = Log::new(&r);
        let reject = json!({"decision":"reject","source":"user_reject"});
        // Old SKILL.md body, then the current one; old CLAUDE.md content at startup.
        l.startup(&format!("{r}/CLAUDE.md"), "# Proj\n\nRun `make check` first.\n");
        l.invoke_body("s1", &format!("{r}/skills/foo"), "# Foo\n\nan older body");
        l.decided("b1", "python3 scripts/run.py add --at 1", reject.clone(), "no");
        l.decided("m1", "make check", reject.clone(), "no");
        l.invoke_body("s2", &format!("{r}/skills/foo"), current_body());
        l.decided("b2", "python3 scripts/run.py add --at 2", reject, "no");
        let a = with_ctx(&root, |ctx| attribute(ctx, &[l.session()]));
        let md = "skills/foo/SKILL.md".to_string();
        assert_eq!(a.failures[&(md.clone(), None)].calls, 1, "{:?}", a.failures.keys().collect::<Vec<_>>());
        assert_eq!(a.failures[&(md.clone(), Some(8))].calls, 1);
        assert_eq!(a.failures[&("CLAUDE.md".to_string(), None)].calls, 1);
        assert!(!a.failures.contains_key(&("CLAUDE.md".to_string(), Some(3))));
        // pprof's hot lines are unchanged: both denials on line 8.
        assert_eq!(hits(&a, &md, 8).denials, 2);
        // A user rejection is a failure, not an approved prompt.
        assert_eq!(a.prompted_calls, 0);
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
}
