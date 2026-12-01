//! References: paths, scripts, commands, make targets, npm scripts, skills and URLs found in
//! steering text, resolved against the repo.
//!
//! Refs come from inline backtick spans, markdown links, and command lines inside shell
//! fences. Resolution is conservative: [`Resolved::Missing`] only when the reference is
//! clearly meant to exist in this repo and does not; anything else that cannot be found is
//! [`Resolved::Unknown`].

use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;

use super::markdown::{Block, Fence};
use super::model::{Qualifier, Ref, RefKind, Resolved};

/// Common CLIs recognized as commands in inline spans and untyped fences.
const KNOWN_CLIS: &[&str] = &[
    "git",
    "cargo",
    "rustc",
    "rustup",
    "npm",
    "pnpm",
    "yarn",
    "npx",
    "bun",
    "bunx",
    "deno",
    "node",
    "python",
    "python3",
    "pip",
    "pip3",
    "uv",
    "uvx",
    "pytest",
    "make",
    "gmake",
    "docker",
    "go",
    "bash",
    "sh",
    "zsh",
    "gh",
    "curl",
    "wget",
    "ffmpeg",
    "ffprobe",
    "brew",
    "kubectl",
    "terraform",
    "jq",
    "rg",
    "grep",
    "sed",
    "awk",
    "ls",
    "cat",
    "cp",
    "mv",
    "rm",
    "mkdir",
    "tsc",
    "eslint",
    "prettier",
    "jest",
    "vitest",
    "claude",
    "aptitude",
    "wrangler",
    "tmux",
    "ruby",
    "perl",
    "java",
    "mvn",
    "gradle",
    "swift",
    "xcodebuild",
    "sqlite3",
    "psql",
    "ssh",
    "scp",
    "rsync",
    "tar",
    "unzip",
    "zip",
    "chmod",
    "open",
    "kiro",
    "pre-commit",
    "just",
];

/// Interpreters whose first non-flag argument is a script.
pub(crate) const INTERPRETERS: &[&str] = &[
    "node", "python", "python3", "bash", "sh", "zsh", "deno", "bun", "ruby", "perl", "tsx",
    "ts-node",
];

/// Fence languages whose lines are shell commands.
pub(crate) const SHELL_LANGS: &[&str] = &[
    "bash",
    "sh",
    "shell",
    "zsh",
    "console",
    "shell-session",
    "terminal",
    "fish",
    "shellsession",
];

/// File extensions that make a token look like a file.
const KNOWN_EXTS: &[&str] = &[
    "md",
    "mdx",
    "rs",
    "ts",
    "tsx",
    "js",
    "jsx",
    "mjs",
    "cjs",
    "py",
    "sh",
    "bash",
    "zsh",
    "json",
    "jsonl",
    "yaml",
    "yml",
    "toml",
    "txt",
    "lock",
    "html",
    "css",
    "scss",
    "go",
    "rb",
    "java",
    "kt",
    "swift",
    "c",
    "h",
    "cc",
    "cpp",
    "hpp",
    "sql",
    "graphql",
    "gql",
    "env",
    "ini",
    "cfg",
    "conf",
    "xml",
    "csv",
    "tsv",
    "zip",
    "wav",
    "mp3",
    "mp4",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "svg",
    "pdf",
    "ipynb",
    "lua",
    "proto",
    "tf",
    "vue",
    "svelte",
    "php",
    "cs",
    "ex",
    "exs",
    "erl",
    "dart",
    "scala",
    "r",
    "pl",
    "ps1",
    "bat",
    "dockerfile",
    "mk",
    "plist",
    "db",
    "sqlite",
    "log",
];

/// File names without an extension that still look like files.
pub(crate) const KNOWN_NAMES: &[&str] = &[
    "Makefile",
    "GNUmakefile",
    "Dockerfile",
    "Justfile",
    "Procfile",
    "Gemfile",
    "Rakefile",
    "LICENSE",
];

/// Script extensions (a path with one, invoked by an interpreter, is a script).
const SCRIPT_EXTS: &[&str] = &[
    "sh", "py", "mjs", "js", "ts", "cjs", "rb", "pl", "bash", "zsh",
];

/// Package-manager subcommands that are not package.json scripts.
const PM_BUILTINS: &[&str] = &[
    "install",
    "i",
    "add",
    "remove",
    "rm",
    "uninstall",
    "update",
    "up",
    "upgrade",
    "exec",
    "dlx",
    "create",
    "init",
    "publish",
    "link",
    "unlink",
    "list",
    "ls",
    "outdated",
    "audit",
    "why",
    "info",
    "view",
    "config",
    "store",
    "prune",
    "dedupe",
    "import",
    "pack",
    "version",
    "login",
    "logout",
    "whoami",
    "cache",
    "setup",
    "env",
    "help",
    "ci",
    "x",
    "global",
    "workspace",
    "workspaces",
    "patch",
    "rebuild",
    "fetch",
];

/// Qualifier prefixes: (prefix, qualifier). The value is what follows the prefix.
const QUALIFIERS: &[(&str, Qualifier)] = &[
    ("${CLAUDE_SKILL_DIR}/", Qualifier::SkillDir),
    ("$CLAUDE_SKILL_DIR/", Qualifier::SkillDir),
    ("${SKILL_DIR}/", Qualifier::SkillDir),
    ("$SKILL_DIR/", Qualifier::SkillDir),
    ("${CLAUDE_PLUGIN_ROOT}/", Qualifier::PluginRoot),
    ("$CLAUDE_PLUGIN_ROOT/", Qualifier::PluginRoot),
    ("~/", Qualifier::Home),
];

/// The source a block belongs to, for resolving relative references.
#[derive(Debug, Clone, Copy)]
pub struct SourceCtx<'a> {
    /// Repo-relative source path.
    pub path: &'a Path,
    /// Repo-relative directory of the owning skill, if the source belongs to one.
    pub skill_dir: Option<&'a Path>,
}

impl SourceCtx<'_> {
    fn dir(&self) -> PathBuf {
        self.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default)]
struct MakeInfo {
    targets: BTreeSet<String>,
    /// Has `include` or pattern rules, so a missing target may still exist.
    open: bool,
}

/// Resolves references against one repo. Caches Makefile targets and package.json scripts.
#[derive(Debug)]
pub struct Resolver {
    root: PathBuf,
    skills: BTreeSet<String>,
    skill_dirs: Vec<PathBuf>,
    make: HashMap<PathBuf, Option<MakeInfo>>,
    npm: HashMap<PathBuf, Option<BTreeSet<String>>>,
    /// Every file and directory of the repo (same skips as discovery), by final name; built on
    /// first use.
    index: OnceCell<HashMap<String, Vec<String>>>,
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*://").unwrap())
}

fn link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"\[[^\]]*\]\(\s*<?([^)\s>]+)>?(?:\s+"[^"]*")?\s*\)"#).unwrap())
}

fn line_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r":L?\d+(?:-L?\d+)?$").unwrap())
}

fn is_url(s: &str) -> bool {
    url_re().is_match(s)
}

/// True if `w` is a common CLI or interpreter name (`git`, `npm`, `python`, ...).
pub fn is_known_cli(w: &str) -> bool {
    KNOWN_CLIS.contains(&w) || INTERPRETERS.contains(&w)
}

/// Placeholder or pattern text that can never be resolved.
pub fn is_placeholder(s: &str) -> bool {
    s.contains(['<', '>', '{', '}', '*', '?', '[', ']', '…', '$'])
        || s.contains("...")
        || s.contains("YYYY")
        || s.contains("Www")
        || s.contains("XXX")
}

fn ext(s: &str) -> Option<&str> {
    let name = s.trim_end_matches('/').rsplit('/').next()?;
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() && !name.starts_with('.') {
        return None;
    }
    Some(ext)
}

/// A path whose file stem is a stock placeholder (`./x.js`, `src/foo.ts`, `example.md`).
pub(crate) fn is_placeholder_name(s: &str) -> bool {
    let name = final_segment(s);
    let stem = name.split('.').next().unwrap_or(name);
    (stem.len() == 1 && stem.chars().all(|c| c.is_ascii_alphabetic()))
        || matches!(stem, "foo" | "bar" | "baz" | "example" | "sample")
}

pub(crate) fn has_known_ext(s: &str) -> bool {
    ext(s).is_some_and(|e| KNOWN_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

pub(crate) fn final_segment(s: &str) -> &str {
    s.trim_end_matches('/').rsplit('/').next().unwrap_or(s)
}

/// Does `s` look like a file path?
pub(crate) fn is_pathlike(s: &str) -> bool {
    if s.is_empty() || s.starts_with('-') || s.chars().any(char::is_whitespace) {
        return false;
    }
    if s.contains([
        '(', ')', '"', '\'', '`', '=', ',', ';', '|', '&', '!', '^', '#', ':',
    ]) {
        return false;
    }
    if s.contains('/') {
        // Fractions and the like (`1/2`) are not paths.
        return !s
            .split('/')
            .filter(|p| !p.is_empty())
            .all(|p| p.chars().all(|c| c.is_ascii_digit()));
    }
    has_known_ext(s) || KNOWN_NAMES.contains(&s)
}

pub(crate) fn is_script_path(s: &str) -> bool {
    let segs: Vec<&str> = s.split('/').collect();
    segs.len() > 1 && segs[..segs.len() - 1].contains(&"scripts")
}

fn has_script_ext(s: &str) -> bool {
    ext(s).is_some_and(|e| SCRIPT_EXTS.contains(&e))
}

/// Lexically join `rel` onto repo-relative `base`; `None` if it escapes the repo.
pub(crate) fn join_rel(base: &Path, rel: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in base.join(rel).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Split a shell command line into segments (on `&&`, `||`, `;`, `|`) of unquoted words.
/// Stops at an unquoted `#` comment.
pub(crate) fn shell_segments(cmd: &str) -> Vec<Vec<String>> {
    let mut segs = vec![Vec::new()];
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    let flush = |segs: &mut Vec<Vec<String>>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            segs.last_mut().unwrap().push(std::mem::take(word));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                word.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                in_word = true;
            }
            '#' if !in_word => break,
            c if c.is_whitespace() => flush(&mut segs, &mut word, &mut in_word),
            ';' | '|' | '&' | '(' | ')' => {
                flush(&mut segs, &mut word, &mut in_word);
                while matches!(chars.peek(), Some('|') | Some('&')) {
                    chars.next();
                }
                segs.push(Vec::new());
            }
            '\\' => {
                if let Some(n) = chars.next() {
                    word.push(n);
                    in_word = true;
                }
            }
            _ => {
                word.push(c);
                in_word = true;
            }
        }
    }
    flush(&mut segs, &mut word, &mut in_word);
    segs.retain(|s| !s.is_empty());
    segs
}

pub(crate) fn is_env_assignment(w: &str) -> bool {
    let Some((name, _)) = w.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_command_name(w: &str) -> bool {
    !w.is_empty()
        && w.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'))
}

/// Inline backtick spans of a line, as `(content)`.
pub(crate) fn inline_spans(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '`' {
            i += 1;
            continue;
        }
        let run = chars[i..].iter().take_while(|&&c| c == '`').count();
        let start = i + run;
        let mut j = start;
        let mut found = None;
        while j < chars.len() {
            if chars[j] == '`' {
                let r = chars[j..].iter().take_while(|&&c| c == '`').count();
                if r == run {
                    found = Some(j);
                    break;
                }
                j += r;
            } else {
                j += 1;
            }
        }
        match found {
            Some(end) => {
                let s: String = chars[start..end].iter().collect();
                let s = if run > 1 { s.trim().to_string() } else { s };
                out.push(s);
                i = end + run;
            }
            None => i = start,
        }
    }
    out
}

impl Resolver {
    /// A resolver for the repo at `root` knowing these skills (names and repo-relative
    /// directories).
    pub fn new(root: &Path, skills: BTreeSet<String>, skill_dirs: Vec<PathBuf>) -> Self {
        Self {
            root: root.to_path_buf(),
            skills,
            skill_dirs,
            make: HashMap::new(),
            npm: HashMap::new(),
            index: OnceCell::new(),
        }
    }

    /// The repo root.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Repo files and directories by final name (`/`-separated repo-relative paths).
    fn index(&self) -> &HashMap<String, Vec<String>> {
        self.index.get_or_init(|| {
            let root = &self.root;
            let mut out: HashMap<String, Vec<String>> = HashMap::new();
            let walker = walkdir::WalkDir::new(root).into_iter().filter_entry(|e| {
                if e.depth() == 0 || !e.file_type().is_dir() {
                    return true;
                }
                let rel = e.path().strip_prefix(root).unwrap_or(e.path());
                !super::load::skip_dir(rel, &e.file_name().to_string_lossy())
            });
            for e in walker.filter_map(Result::ok).filter(|e| e.depth() > 0) {
                let Ok(rel) = e.path().strip_prefix(root) else {
                    continue;
                };
                out.entry(e.file_name().to_string_lossy().to_string())
                    .or_default()
                    .push(super::load::rel_str(rel));
            }
            out
        })
    }

    /// True if `rel` (written without `./` or `../`) names an existing path below some other
    /// directory of the repo: `defaults/main.yml` for `roles/web/defaults/main.yml`. Such a
    /// ref is relative to a folder the surrounding prose names, not missing.
    fn exists_elsewhere(&self, rel: &str) -> bool {
        let rel = rel.trim_end_matches('/');
        if rel.starts_with("./") || rel.starts_with("../") || !rel.contains('/') {
            return false;
        }
        let suffix = format!("/{rel}");
        self.index()
            .get(final_segment(rel))
            .is_some_and(|ps| ps.iter().any(|p| p.ends_with(&suffix)))
    }

    /// True if git ignores `rel` (build output, runtime state); false outside git.
    pub(crate) fn git_ignored(&self, rel: &str) -> bool {
        Command::new("git")
            .args(["check-ignore", "-q", "--"])
            .arg(rel)
            .current_dir(&self.root)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    /// True if git history (any ref) has seen `rel`; false outside git.
    fn in_git_history(&self, rel: &str) -> bool {
        Command::new("git")
            .args(["log", "--all", "-1", "--format=%h", "--"])
            .arg(rel.trim_end_matches('/'))
            .current_dir(&self.root)
            .output()
            .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
    }

    pub(crate) fn exists(&self, rel: &Path) -> bool {
        self.root.join(rel).exists()
    }

    /// All refs of `block`, deduplicated, in line order.
    pub fn refs(&mut self, block: &Block, src: &SourceCtx) -> Vec<Ref> {
        let mut out: Vec<Ref> = Vec::new();
        let mut continued = false;
        for line in &block.lines {
            match &line.fence {
                Fence::Delim => continued = false,
                Fence::Inside(lang) => {
                    let shell = SHELL_LANGS.contains(&lang.as_str());
                    if !shell && !lang.is_empty() {
                        continue;
                    }
                    let mut t = line.text.trim();
                    let was_continued = continued;
                    continued = t.ends_with('\\');
                    if let Some(rest) = t.strip_prefix("$ ") {
                        t = rest;
                    } else if lang == "console" && !was_continued {
                        continue;
                    }
                    if t.is_empty() || (t.starts_with('#') && !was_continued) {
                        continue;
                    }
                    let strict = lang.is_empty();
                    out.extend(self.command_refs(t, line.no, true, src, strict, was_continued));
                }
                Fence::None => {
                    for span in inline_spans(&line.text) {
                        out.extend(self.span_refs(&span, line.no, src));
                    }
                    for cap in link_re().captures_iter(&line.text) {
                        if let Some(r) = self.link_ref(&cap[1], line.no, src) {
                            out.push(r);
                        }
                    }
                }
            }
        }
        let mut seen = BTreeSet::new();
        out.retain(|r| seen.insert((r.line, format!("{:?}{:?}{}", r.kind, r.qualifier, r.value))));
        out
    }

    pub(crate) fn mk(
        kind: RefKind,
        value: &str,
        line: u32,
        in_fence: bool,
        qualifier: Option<Qualifier>,
        resolved: Resolved,
    ) -> Ref {
        Ref {
            kind,
            value: value.to_string(),
            line,
            in_fence,
            qualifier,
            resolved,
        }
    }

    /// Refs from one inline code span.
    fn span_refs(&mut self, span: &str, line: u32, src: &SourceCtx) -> Vec<Ref> {
        let s = span.trim();
        if s.is_empty() {
            return Vec::new();
        }
        if !s.contains(char::is_whitespace) {
            return self.word_ref(s, line, false, src).into_iter().collect();
        }
        let first = s.split_whitespace().next().unwrap_or("");
        if first.starts_with('/') && !first[1..].contains('/') {
            return self.word_ref(first, line, false, src).into_iter().collect();
        }
        self.command_refs(s, line, false, src, true, false)
    }

    /// A single-word reference (inline span or link-free word).
    fn word_ref(&mut self, w: &str, line: u32, in_fence: bool, src: &SourceCtx) -> Option<Ref> {
        if is_url(w) {
            return Some(Self::mk(
                RefKind::Url,
                w,
                line,
                in_fence,
                None,
                Resolved::Unknown,
            ));
        }
        if let Some(name) = w.strip_prefix('/') {
            if name.is_empty() || name.chars().all(|c| c.is_ascii_digit()) {
                return Some(Self::mk(
                    RefKind::Path,
                    w,
                    line,
                    in_fence,
                    None,
                    Resolved::Unknown,
                ));
            }
            let slash_name = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'));
            if slash_name {
                let short = name.rsplit(':').next().unwrap_or(name);
                if self.skills.contains(name) || self.skills.contains(short) {
                    return Some(Self::mk(
                        RefKind::Skill,
                        name,
                        line,
                        in_fence,
                        Some(Qualifier::SlashCommand),
                        Resolved::Exists,
                    ));
                }
                return Some(Self::mk(
                    RefKind::Command,
                    name,
                    line,
                    in_fence,
                    Some(Qualifier::SlashCommand),
                    Resolved::Unknown,
                ));
            }
        }
        if KNOWN_CLIS.contains(&w) || INTERPRETERS.contains(&w) {
            return Some(Self::mk(
                RefKind::Command,
                w,
                line,
                in_fence,
                None,
                Resolved::Unknown,
            ));
        }
        self.path_ref(w, None, line, in_fence, src, false)
    }

    fn link_ref(&mut self, target: &str, line: u32, src: &SourceCtx) -> Option<Ref> {
        if target.starts_with('#') {
            return None;
        }
        if is_url(target) {
            return Some(Self::mk(
                RefKind::Url,
                target,
                line,
                false,
                None,
                Resolved::Unknown,
            ));
        }
        if target.contains(':') {
            return None; // mailto:, tel:, ...
        }
        let t = target
            .split(['#', '?'])
            .next()
            .unwrap_or(target)
            .replace("%20", " ");
        if t.is_empty() {
            return None;
        }
        self.path_ref(&t, None, line, false, src, true)
    }

    /// Classify and resolve a path-like token. `kind` forces Script (interpreter argument).
    fn path_ref(
        &mut self,
        raw: &str,
        kind: Option<RefKind>,
        line: u32,
        in_fence: bool,
        src: &SourceCtx,
        link: bool,
    ) -> Option<Ref> {
        let tok = line_suffix_re().replace(raw.trim(), "").to_string();
        if is_url(&tok) {
            return Some(Self::mk(
                RefKind::Url,
                &tok,
                line,
                in_fence,
                None,
                Resolved::Unknown,
            ));
        }
        let mut qualifier = None;
        let mut value = tok.as_str();
        for (prefix, q) in QUALIFIERS {
            if let Some(rest) = tok.strip_prefix(prefix) {
                qualifier = Some(*q);
                value = rest;
                break;
            }
        }
        if value.is_empty() {
            return None;
        }
        if qualifier.is_none() && !link && !is_pathlike(value) {
            return None;
        }
        if qualifier.is_some() && value.contains(char::is_whitespace) {
            return None;
        }
        let kind = kind.unwrap_or(if is_script_path(value) {
            RefKind::Script
        } else {
            RefKind::Path
        });
        let unknown = |v: &str| {
            Some(Self::mk(
                kind,
                v,
                line,
                in_fence,
                qualifier,
                Resolved::Unknown,
            ))
        };

        if qualifier == Some(Qualifier::Home)
            || value.starts_with('@')
            || value.starts_with('~')
            || is_placeholder(value)
        {
            return unknown(value);
        }
        let resolved = match qualifier {
            Some(Qualifier::SkillDir) | Some(Qualifier::PluginRoot) => {
                let Some(skill_dir) = src.skill_dir else {
                    return unknown(value);
                };
                match join_rel(skill_dir, value) {
                    Some(p) if self.exists(&p) => Resolved::Exists,
                    Some(_) => Resolved::Missing,
                    None => Resolved::Unknown,
                }
            }
            _ => self.resolve_plain(value, src, link),
        };
        Some(Self::mk(kind, value, line, in_fence, qualifier, resolved))
    }

    /// Resolve an unqualified path: source dir, then skill dir, then repo root.
    fn resolve_plain(&self, value: &str, src: &SourceCtx, link: bool) -> Resolved {
        let (bases, rel): (Vec<PathBuf>, &str) = if let Some(abs) = value.strip_prefix('/') {
            if !link || abs.is_empty() {
                return Resolved::Unknown; // absolute filesystem path, or bare `/`
            }
            (vec![PathBuf::new()], abs)
        } else if link {
            (vec![src.dir()], value)
        } else {
            let mut b = vec![src.dir()];
            if let Some(sd) = src.skill_dir {
                b.push(sd.to_path_buf());
            }
            b.push(PathBuf::new());
            (b, value)
        };
        let mut escaped = false;
        for base in &bases {
            match join_rel(base, rel) {
                Some(p) if self.exists(&p) => return Resolved::Exists,
                Some(_) => {}
                None => escaped = true,
            }
        }
        if escaped && !link {
            return Resolved::Unknown;
        }
        if link {
            return Resolved::Missing;
        }
        if !rel.trim_end_matches('/').contains('/') {
            // A bare file name may live anywhere; never claim it is missing.
            return Resolved::Unknown;
        }
        let in_skill = src.skill_dir.is_some();
        if in_skill
            && self
                .skill_dirs
                .iter()
                .any(|d| join_rel(d, rel).is_some_and(|p| self.exists(&p)))
        {
            // Names a file of another skill (e.g. "ea-email `references/signals.md`").
            return Resolved::Unknown;
        }
        // Missing only when the path is clearly meant to be in this repo: its first segment
        // exists as a directory (for skills: inside the skill), or, outside skills, it looks
        // like a file. Skills otherwise talk about the user's project.
        let first = rel.split('/').next().unwrap_or("");
        let partial_bases = if in_skill {
            &bases[..bases.len() - 1]
        } else {
            &bases[..]
        };
        // A skill that names a path inside this repo's own skills folder (e.g.
        // `skills/old-name/references/x.md`) means this repo, not the user's project.
        let in_skills_folder = in_skill
            && self.skill_dirs.iter().any(|d| {
                d.parent()
                    .is_some_and(|p| !p.as_os_str().is_empty() && Path::new(rel).starts_with(p))
            });
        let partial = in_skills_folder
            || !first.is_empty()
            && first != "."
            && first != ".."
            && rel.trim_end_matches('/') != first
            && partial_bases
                .iter()
                .any(|b| join_rel(b, first).is_some_and(|p| self.root.join(&p).is_dir()));
        let filelike =
            has_known_ext(rel) || rel.ends_with('/') || KNOWN_NAMES.contains(&final_segment(rel));
        // A skill naming a repo-root path (`sonos-api/examples/x.rs`): a file of this repo,
        // not of the user's project, when its first segment is a repo-root directory and git
        // history has seen the path. Neither base has it, so it is gone.
        let root_path = in_skill
            && !partial
            && filelike
            && rel.trim_end_matches('/') != first
            && self.root.join(first).is_dir()
            && self.in_git_history(rel);
        if !(partial || root_path || (!in_skill && filelike))
            || is_placeholder_name(rel)
            || self.exists_elsewhere(rel)
            || self.git_ignored(rel)
        {
            Resolved::Unknown
        } else {
            Resolved::Missing
        }
    }

    /// Refs from one shell command line.
    ///
    /// `strict`: only recognize a command when its first word is a known CLI, an
    /// interpreter, or a path (inline spans, untyped fences). `continued`: the line continues
    /// a previous one (`\`), so its first word is an argument.
    fn command_refs(
        &mut self,
        cmd: &str,
        line: u32,
        in_fence: bool,
        src: &SourceCtx,
        strict: bool,
        continued: bool,
    ) -> Vec<Ref> {
        let mut out = Vec::new();
        for (si, toks) in shell_segments(cmd).into_iter().enumerate() {
            let mut k = 0;
            while k < toks.len()
                && (is_env_assignment(&toks[k])
                    || matches!(
                        toks[k].as_str(),
                        "sudo" | "env" | "time" | "exec" | "command" | "nohup"
                    ))
            {
                k += 1;
            }
            let mut used = None;
            if continued && si == 0 {
                k = 0;
            } else if k < toks.len() {
                let first = toks[k].as_str();
                let args = &toks[k + 1..];
                let qualified = QUALIFIERS.iter().any(|(p, _)| first.starts_with(p));
                let known = KNOWN_CLIS.contains(&first) || INTERPRETERS.contains(&first);
                let path_first = qualified
                    || (first.contains('/')
                        && is_pathlike(first)
                        && (has_script_ext(first)
                            || is_script_path(first)
                            || first.starts_with("./")));
                if strict && !known && !path_first {
                    continue;
                }
                if path_first {
                    let unqualified = QUALIFIERS
                        .iter()
                        .find_map(|(p, _)| first.strip_prefix(p))
                        .unwrap_or(first);
                    let script = has_script_ext(unqualified) || is_script_path(unqualified);
                    let kind = script.then_some(RefKind::Script);
                    if let Some(r) = self.path_ref(first, kind, line, in_fence, src, false) {
                        out.push(r);
                    }
                    used = Some(k);
                } else if matches!(first, "make" | "gmake") {
                    match args
                        .iter()
                        .find(|a| !a.starts_with('-') && !a.contains('='))
                    {
                        Some(t) => out.push(self.make_ref(t, line, in_fence, src)),
                        None => out.push(Self::mk(
                            RefKind::Command,
                            first,
                            line,
                            in_fence,
                            None,
                            Resolved::Unknown,
                        )),
                    }
                } else if let Some(a) = bun_file_arg(first, args) {
                    // `bun run src/cli.ts` / `bun src/cli.ts` runs a file, not a script.
                    out.push(Self::mk(
                        RefKind::Command,
                        first,
                        line,
                        in_fence,
                        None,
                        Resolved::Unknown,
                    ));
                    if let Some(r) =
                        self.path_ref(&args[a], Some(RefKind::Script), line, in_fence, src, false)
                    {
                        out.push(r);
                    }
                    used = Some(k + 1 + a);
                } else if matches!(first, "npm" | "pnpm" | "yarn" | "bun") {
                    out.push(self.npm_ref(first, args, line, in_fence, src));
                } else if is_command_name(first) {
                    out.push(Self::mk(
                        RefKind::Command,
                        first,
                        line,
                        in_fence,
                        None,
                        Resolved::Unknown,
                    ));
                    if INTERPRETERS.contains(&first) {
                        let mut a = k + 1;
                        while a < toks.len() && toks[a].starts_with('-') {
                            if matches!(
                                toks[a].as_str(),
                                "-m" | "-c" | "-e" | "--eval" | "-p" | "--print"
                            ) {
                                a = toks.len();
                                break;
                            }
                            a += 1;
                        }
                        if let Some(script) = toks.get(a) {
                            if is_pathlike(script)
                                && (script.contains('/') || has_script_ext(script))
                            {
                                if let Some(r) = self.path_ref(
                                    script,
                                    Some(RefKind::Script),
                                    line,
                                    in_fence,
                                    src,
                                    false,
                                ) {
                                    out.push(r);
                                }
                                used = Some(a);
                            }
                        }
                    }
                } else {
                    continue;
                }
                k += 1;
            }
            // Qualified arguments ($SKILL_DIR/..., ~/...) are references wherever they appear.
            for (a, tok) in toks.iter().enumerate().skip(k) {
                if Some(a) == used || !QUALIFIERS.iter().any(|(p, _)| tok.starts_with(p)) {
                    continue;
                }
                if let Some(r) = self.path_ref(tok, None, line, in_fence, src, false) {
                    out.push(r);
                }
            }
        }
        out
    }

    /// Nearest file named one of `names` from the source dir up to the repo root.
    fn nearest(&self, src: &SourceCtx, names: &[&str]) -> Option<PathBuf> {
        let mut dir = Some(src.dir());
        while let Some(d) = dir {
            for n in names {
                let p = d.join(n);
                if self.exists(&p) {
                    return Some(p);
                }
            }
            dir = if d.as_os_str().is_empty() {
                None
            } else {
                Some(d.parent().map(Path::to_path_buf).unwrap_or_default())
            };
        }
        None
    }

    fn make_ref(&mut self, target: &str, line: u32, in_fence: bool, src: &SourceCtx) -> Ref {
        let mk = |r| Self::mk(RefKind::MakeTarget, target, line, in_fence, None, r);
        if is_placeholder(target) {
            return mk(Resolved::Unknown);
        }
        let Some(file) = self.nearest(src, &["GNUmakefile", "makefile", "Makefile"]) else {
            return mk(Resolved::Unknown);
        };
        let root = self.root.clone();
        let info = self.make.entry(file.clone()).or_insert_with(|| {
            std::fs::read_to_string(root.join(&file))
                .ok()
                .map(|s| parse_makefile(&s))
        });
        match info {
            Some(i) if i.targets.contains(target) => mk(Resolved::Exists),
            Some(i) if !i.open => mk(Resolved::Missing),
            _ => mk(Resolved::Unknown),
        }
    }

    fn npm_ref(
        &mut self,
        pm: &str,
        args: &[String],
        line: u32,
        in_fence: bool,
        src: &SourceCtx,
    ) -> Ref {
        let command = || {
            Self::mk(
                RefKind::Command,
                pm,
                line,
                in_fence,
                None,
                Resolved::Unknown,
            )
        };
        let scripts = self.package_scripts(src);
        let script = match args.first().map(String::as_str) {
            Some("run") | Some("run-script") => {
                match args[1..].iter().find(|a| !a.starts_with('-')) {
                    Some(s) => s.clone(),
                    None => return command(),
                }
            }
            Some(s @ ("test" | "start" | "stop" | "restart")) if pm != "bun" => s.to_string(),
            // `pnpm <script>` / `yarn <script>`: only when package.json defines it.
            Some(s)
                if pm != "npm"
                    && !s.starts_with('-')
                    && !PM_BUILTINS.contains(&s)
                    && scripts.as_ref().is_some_and(|set| set.contains(s)) =>
            {
                s.to_string()
            }
            _ => return command(),
        };
        let resolved = if is_placeholder(&script) {
            Resolved::Unknown
        } else {
            match scripts {
                Some(set) if set.contains(&script) => Resolved::Exists,
                Some(_) => Resolved::Missing,
                None => Resolved::Unknown,
            }
        };
        Self::mk(RefKind::NpmScript, &script, line, in_fence, None, resolved)
    }

    fn package_scripts(&mut self, src: &SourceCtx) -> Option<BTreeSet<String>> {
        let file = self.nearest(src, &["package.json"])?;
        let root = self.root.clone();
        self.npm
            .entry(file.clone())
            .or_insert_with(|| {
                let s = std::fs::read_to_string(root.join(&file)).ok()?;
                let v: serde_json::Value = serde_json::from_str(&s).ok()?;
                Some(
                    v.get("scripts")
                        .and_then(|s| s.as_object())
                        .map(|o| o.keys().cloned().collect())
                        .unwrap_or_default(),
                )
            })
            .clone()
    }
}

/// Index into `args` of the file `bun` runs (`bun [run] <file>`), if the argument is a file
/// path rather than a package.json script name.
fn bun_file_arg(pm: &str, args: &[String]) -> Option<usize> {
    if pm != "bun" {
        return None;
    }
    let skip = usize::from(args.first().is_some_and(|a| a == "run"));
    let a = skip + args[skip..].iter().position(|a| !a.starts_with('-'))?;
    let t = args[a].as_str();
    (is_pathlike(t) && (t.contains('/') || has_script_ext(t))).then_some(a)
}

/// Targets defined in a Makefile.
fn parse_makefile(src: &str) -> MakeInfo {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^([^:=#\t][^:=#]*?)\s*::?(?:[^=]|$)").unwrap());
    let mut info = MakeInfo::default();
    for l in src.lines() {
        if l.starts_with("include") || l.starts_with("-include") || l.starts_with("sinclude") {
            info.open = true;
            continue;
        }
        if let Some(c) = re.captures(l) {
            for t in c[1].split_whitespace() {
                if t.contains('%') || t.contains('$') {
                    info.open = true;
                } else {
                    info.targets.insert(t.to_string());
                }
            }
        }
        if let Some(rest) = l.strip_prefix(".PHONY:") {
            info.targets
                .extend(rest.split_whitespace().map(str::to_string));
        }
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans() {
        assert_eq!(
            inline_spans("a `x` b ``y ` z`` `unclosed"),
            vec!["x", "y ` z"]
        );
    }

    #[test]
    fn shell_split() {
        let s = shell_segments(
            r#"FOO=1 node "$SKILL_DIR"/scripts/x.mjs --a 'b c' && make test # note"#,
        );
        assert_eq!(
            s,
            vec![
                vec!["FOO=1", "node", "$SKILL_DIR/scripts/x.mjs", "--a", "b c"],
                vec!["make", "test"],
            ]
        );
    }

    #[test]
    fn makefile_targets() {
        let m = parse_makefile("A := 1\nbuild: dep\n\tcc\ncheck test:\n.PHONY: lint\n%.o: %.c\n");
        assert!(
            m.targets.contains("build")
                && m.targets.contains("check")
                && m.targets.contains("test")
        );
        assert!(m.targets.contains("lint"));
        assert!(!m.targets.contains("A"));
        assert!(m.open);
    }

    #[test]
    fn placeholders() {
        for p in [
            "plans/YYYY-Www.md",
            "domains/<name>.md",
            "{a,b}.md",
            "x/*.md",
            "a/…",
            "a/...",
            "XXX.md",
            "$HOME/x",
        ] {
            assert!(is_placeholder(p), "{p}");
        }
        assert!(!is_placeholder("src/lib.rs"));
    }

    #[test]
    fn pathlike() {
        for p in ["src/lib.rs", "CLAUDE.md", "Makefile", "a/b"] {
            assert!(is_pathlike(p), "{p}");
        }
        for p in [
            "e.g.",
            "--out",
            "1/2",
            "foo()",
            "KeyA",
            "games.scores",
            "a b/c",
        ] {
            assert!(!is_pathlike(p), "{p}");
        }
    }
}
