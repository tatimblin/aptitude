//! Shell commands, lexed once: [`Script::parse`] turns a command line (or a whole shell
//! block) into the simple commands it runs. Every caller that splits a shell command
//! (`lint`'s `needs-approval`, refs, shell reads, `profile`, the ledger's denial shapes)
//! reads this. The one exception is prescription's part splitting
//! ([`crate::attribute::command::parts`]), which keeps 0.6's text splitter until a
//! deliberate behaviour change: the lexer moves real calls to other lines.
//!
//! - Quotes, `\` escapes and `\` continuations; a `#` at a word start comments out the rest
//!   of the line.
//! - Split at `;`, `&&`, `||`, `|`, `|&`, `&` and newlines. Redirections (`2>&1`, `&>`,
//!   `>&2`) are [`Redirect`]s, not splits.
//! - Heredoc bodies are data ([`Script::heredocs`]), never commands.
//! - A `(` opens a subshell only where a command starts (elsewhere it is text: `see (x)`,
//!   `f()`, `A=(x y)`), and a glued `<name>` is a docs placeholder word, not redirections.
//! - Subshells `( ... )` and `{ ...; }` groups are opened up: their commands are parts with
//!   a greater [`Simple::depth`]. The commands inside `$(...)`, backticks and `<(...)` come
//!   right after the part holding them ([`Simple::subs`]).
//! - [`Script::items`]: the top-level commands as written (a subshell or group is one item),
//!   the way Claude Code's permission checker lists them.

mod lex;

pub use lex::{Heredoc, Op, Redirect, Span, Word};
use lex::{Lexer, Tok};

/// Nesting beyond this is not opened up.
const MAX_DEPTH: usize = 8;

/// A parsed command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Script {
    src: String,
    /// The simple commands, in order (substitutions right after the part holding them).
    pub parts: Vec<Simple>,
    /// The spans of the top-level commands: split at every control operator outside
    /// subshells and groups.
    pub items: Vec<Span>,
    /// The heredocs, in order. One opened on the last line has an empty body at the end.
    pub heredocs: Vec<Heredoc>,
    /// The `#` comments, each to the end of its line.
    pub comments: Vec<Span>,
    /// The parent of each subshell ([`Simple::scope`]); the top level (0) is its own.
    pub scopes: Vec<usize>,
}

/// One simple command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Simple {
    /// Leading `NAME=value` / `NAME+=value` words.
    pub assigns: Vec<Word>,
    /// The command word and its arguments.
    pub words: Vec<Word>,
    pub redirects: Vec<Redirect>,
    /// From its first token to its last (heredoc bodies and comments excluded).
    pub span: Span,
    /// The source of `span`, `\` continuations replaced by a space.
    pub text: String,
    /// Subshells, groups and substitutions it sits in.
    pub depth: usize,
    /// The substitutions it sits in, outermost first (empty: not in one).
    pub subs: Vec<SubKind>,
    /// The subshell it runs in ([`Script::scopes`]; 0: the top level). A substitution body
    /// is a subshell too.
    pub scope: usize,
    /// The index of the [`Script::items`] entry it belongs to.
    pub item: usize,
}

/// The variable a word assigns (`NAME=...`, `NAME+=...`), as written.
pub fn assigned_name(word: &str) -> Option<&str> {
    let eq = word.find('=')?;
    let name = word[..eq].strip_suffix('+').unwrap_or(&word[..eq]);
    let mut cs = name.chars();
    let ok = cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_');
    ok.then_some(name)
}

/// `path` without its directory (`/bin/rm` gives `rm`).
pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether `text` expands `$name` or `${name...}` (outside single quotes).
pub fn expands(text: &str, name: &str) -> bool {
    let b = text.as_bytes();
    let (mut single, mut double, mut i) = (false, false, 0);
    while i < b.len() {
        match b[i] {
            b'\\' if !single => i += 1,
            b'\'' if !double => single = !single,
            b'"' if !single => double = !double,
            b'$' if !single => {
                let start = if b.get(i + 1) == Some(&b'{') { i + 2 } else { i + 1 };
                let rest = &b[start.min(b.len())..];
                let n = rest.iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_').count();
                if &rest[..n] == name.as_bytes() {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// What a substitution is written with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubKind {
    /// `$(...)` (and `$((...))`).
    Dollar,
    /// `` `...` ``.
    Backtick,
    /// `<(...)`, `>(...)`.
    Process,
}

impl Simple {
    /// Inside a substitution: part of a word of the part holding it.
    pub fn in_sub(&self) -> bool {
        !self.subs.is_empty()
    }

    /// Inside a backtick substitution, at any depth.
    pub fn in_backticks(&self) -> bool {
        self.subs.contains(&SubKind::Backtick)
    }

    /// Its words with the assignments first, in source order.
    pub fn all_words(&self) -> impl Iterator<Item = &Word> {
        self.assigns.iter().chain(&self.words)
    }

    /// The program it runs: its command word without a directory.
    pub fn program(&self) -> Option<&str> {
        self.words.first().map(|w| basename(&w.text))
    }

    /// The text of its words (assignments excluded).
    pub fn argv(&self) -> Vec<&str> {
        self.words.iter().map(|w| w.text.as_str()).collect()
    }
}

/// State kept per subshell while walking a script's parts in order (a working directory): a
/// subshell starts with a copy of its parent's, taken when its first part asks.
pub struct Scoped<T> {
    parents: Vec<usize>,
    vals: std::collections::HashMap<usize, T>,
}

impl<T: Clone> Scoped<T> {
    /// The top level starts with `root`.
    pub fn new(script: &Script, root: T) -> Self {
        Scoped { parents: script.scopes.clone(), vals: std::collections::HashMap::from([(0, root)]) }
    }

    /// The state of `scope`.
    pub fn get(&mut self, scope: usize) -> &mut T {
        if !self.vals.contains_key(&scope) {
            let parent = self.parents.get(scope).copied().filter(|p| *p != scope).unwrap_or(0);
            let start = self.get(parent).clone();
            self.vals.insert(scope, start);
        }
        self.vals.get_mut(&scope).expect("inserted")
    }
}

impl Script {
    /// Lexes and parses `src`. Never fails: unclosed quotes and parentheses run to the end.
    pub fn parse(src: &str) -> Script {
        let mut out = Script { src: src.to_string(), scopes: vec![0], ..Script::default() };
        let mut p = Parser { src, out: &mut out };
        p.run(0..src.len(), Ctx::default());
        out
    }

    /// The source.
    pub fn src(&self) -> &str {
        &self.src
    }

    /// The text of `span`.
    pub fn text(&self, span: &Span) -> &str {
        &self.src[span.clone()]
    }

    /// The top-level commands as written ([`Script::items`]).
    pub fn item_texts(&self) -> Vec<&str> {
        self.items.iter().map(|s| self.text(s)).collect()
    }

    /// The delimiter of the first heredoc.
    pub fn heredoc_delimiter(&self) -> Option<&str> {
        self.heredocs.first().map(|h| h.delim.as_str())
    }

    /// The source up to its first comment, trailing blanks removed.
    pub fn without_comment(&self) -> &str {
        match self.comments.first() {
            Some(c) => self.src[..c.start].trim_end(),
            None => &self.src,
        }
    }

    /// The shape of a command, never its arguments: the first script it runs (by file name)
    /// plus its subcommand when the next word is one (`local_routine.py add`), else the first
    /// command word (`grep`). `, variable set` is appended when a statement assigns a shell
    /// variable.
    pub fn shape(&self) -> String {
        const SCRIPT_EXTS: [&str; 8] = [".py", ".sh", ".js", ".mjs", ".ts", ".rb", ".pl", ".bash"];
        fn is_assign(t: &str) -> bool {
            assigned_name(t).is_some_and(|n| t.as_bytes().get(n.len()) == Some(&b'='))
        }
        let statements: Vec<Vec<&str>> = self
            .parts
            .iter()
            .map(|p| p.all_words().map(|w| w.text.as_str()).filter(|w| !w.is_empty()).collect::<Vec<_>>())
            .filter(|w| !w.is_empty())
            .collect();
        let assigns = statements.iter().any(|w| {
            let first = if w[0] == "export" { w.get(1).copied().unwrap_or("") } else { w[0] };
            is_assign(first)
        });
        let script = statements.iter().find_map(|words| {
            words.iter().enumerate().find_map(|(i, w)| {
                let b = basename(w);
                if is_assign(w) || !SCRIPT_EXTS.iter().any(|e| b.ends_with(e)) {
                    return None;
                }
                let sub = words.get(i + 1).filter(|n| {
                    n.starts_with(|c: char| c.is_ascii_lowercase())
                        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                });
                Some(match sub {
                    Some(s) => format!("{b} {s}"),
                    None => b.to_string(),
                })
            })
        });
        let mut shape = script.unwrap_or_else(|| {
            statements
                .iter()
                .flatten()
                .find(|w| !is_assign(w) && **w != "export")
                .map(|w| basename(w).to_string())
                .unwrap_or_default()
        });
        if assigns {
            shape.push_str(", variable set");
        }
        shape
    }
}

struct Parser<'a, 'b> {
    src: &'a str,
    out: &'b mut Script,
}

#[derive(Default)]
struct Building {
    assigns: Vec<Word>,
    words: Vec<Word>,
    redirects: Vec<Redirect>,
    span: Option<Span>,
}

impl Building {
    fn is_empty(&self) -> bool {
        self.span.is_none()
    }
    fn extend(&mut self, s: &Span) {
        self.span = Some(match &self.span {
            Some(a) => a.start..s.end,
            None => s.clone(),
        });
    }
}

impl Parser<'_, '_> {
    /// Parses `range` in context `ctx`. Items are recorded at the top level only.
    fn run(&mut self, range: Span, ctx: Ctx) {
        let mut lx = Lexer::new(self.src, range);
        let mut cur = Building::default();
        // `(` opens a subshell (a new scope); `{` a group (the same scope).
        let mut nest: Vec<Option<usize>> = Vec::new();
        let mut item_span: Option<Span> = None;
        let top = ctx.item.is_none();
        let at_depth = |nest: &Vec<Option<usize>>| {
            let scope = nest.iter().rev().find_map(|s| *s).unwrap_or(ctx.scope);
            Ctx { depth: ctx.depth + nest.len(), scope, ..ctx.clone() }
        };
        for tok in lx.by_ref() {
            let at = match &tok {
                Tok::Word(w) => w.span.clone(),
                Tok::Op(_, s) | Tok::Open(s) | Tok::Close(s) => s.clone(),
                Tok::Redirect(r) => r.span.clone(),
            };
            let here = Ctx { item: Some(ctx.item.unwrap_or(self.out.items.len())), ..at_depth(&nest) };
            if top && !(matches!(tok, Tok::Op(..)) && nest.is_empty()) {
                item_span = Some(match item_span {
                    Some(a) => a.start..at.end,
                    None => at.clone(),
                });
            }
            match tok {
                Tok::Word(w) => {
                    let raw = &self.src[w.span.clone()];
                    let start = cur.words.is_empty() && cur.assigns.is_empty();
                    if cur.is_empty() && raw == "{" {
                        nest.push(None);
                    } else if start && raw == "}" && nest.last() == Some(&None) {
                        self.finish(&mut cur, &here);
                        nest.pop();
                    } else {
                        cur.extend(&w.span);
                        if cur.words.is_empty() && assigned_name(raw).is_some() {
                            cur.assigns.push(w);
                        } else {
                            cur.words.push(w);
                        }
                    }
                }
                Tok::Redirect(r) => {
                    cur.extend(&r.span);
                    cur.redirects.push(r);
                }
                Tok::Op(..) => {
                    self.finish(&mut cur, &here);
                    if top && nest.is_empty() {
                        if let Some(s) = item_span.take() {
                            self.out.items.push(s);
                        }
                    }
                }
                Tok::Open(_) => {
                    self.finish(&mut cur, &here);
                    nest.push(Some(self.new_scope(here.scope)));
                }
                Tok::Close(_) => {
                    self.finish(&mut cur, &here);
                    // Close the innermost subshell (and any group left open in it).
                    while let Some(s) = nest.pop() {
                        if s.is_some() {
                            break;
                        }
                    }
                }
            }
        }
        let here = Ctx { item: Some(ctx.item.unwrap_or(self.out.items.len())), ..at_depth(&nest) };
        self.finish(&mut cur, &here);
        if let Some(s) = item_span.take() {
            self.out.items.push(s);
        }
        if top {
            self.out.comments.append(&mut lx.comments);
            self.out.heredocs.extend(lx.finish());
        }
    }

    fn new_scope(&mut self, parent: usize) -> usize {
        self.out.scopes.push(parent);
        self.out.scopes.len() - 1
    }

    fn finish(&mut self, cur: &mut Building, ctx: &Ctx) {
        let b = std::mem::take(cur);
        let Some(span) = b.span else { return };
        let text = self.src[span.clone()].replace("\\\r\n", " ").replace("\\\n", " ");
        let subs: Vec<Span> = b
            .assigns
            .iter()
            .chain(&b.words)
            .chain(b.redirects.iter().filter_map(|r| r.target.as_ref()))
            .flat_map(|w| w.subs.iter().cloned())
            .collect();
        self.out.parts.push(Simple {
            assigns: b.assigns,
            words: b.words,
            redirects: b.redirects,
            span,
            text,
            depth: ctx.depth,
            subs: ctx.subs.clone(),
            scope: ctx.scope,
            item: ctx.item.unwrap_or(0),
        });
        if ctx.depth < MAX_DEPTH {
            for s in subs {
                let kind = match self.src.as_bytes()[s.start - 1] {
                    b'`' => SubKind::Backtick,
                    _ if self.src.as_bytes()[s.start - 2] == b'$' => SubKind::Dollar,
                    _ => SubKind::Process,
                };
                let mut chain = ctx.subs.clone();
                chain.push(kind);
                let scope = self.new_scope(ctx.scope);
                self.run(s, Ctx { depth: ctx.depth + 1, subs: chain, scope, item: ctx.item });
            }
        }
    }
}

/// Where a range of the source sits.
#[derive(Debug, Clone, Default)]
struct Ctx {
    /// Subshells, groups and substitutions around it.
    depth: usize,
    subs: Vec<SubKind>,
    scope: usize,
    /// The item of a substitution body (None at the top level).
    item: Option<usize>,
}

#[cfg(test)]
mod tests;
