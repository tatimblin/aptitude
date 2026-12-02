//! The shell lexer: a command line as [`Tok`]s with byte spans into the source.
//!
//! Words keep their span as written and carry their text with quotes removed and escapes
//! resolved. `$(...)`, `` `...` ``, `<(...)` and `>(...)` stay inside their word; their
//! bodies are recorded so [`super::Script`] can open them up. Heredoc bodies are data: they
//! are skipped after the newline that ends the line opening them, and never become tokens.
//! A `\` continuation is whitespace; a `#` at a token start comments out the rest of the line.

use std::ops::Range;

/// A byte range of the source.
pub type Span = Range<usize>;

/// One word as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    /// The word as written, quotes included.
    pub span: Span,
    /// Quotes removed, escapes resolved, `\` continuations dropped. Expansions stay as
    /// written (`$X`, `$(cmd)`).
    pub text: String,
    /// No shell expansion: no unquoted or double-quoted `$` or backtick, no glob character
    /// (`*`, `?`, `[`), no leading `~`, no brace expansion. Its text is the literal argument.
    pub exact: bool,
    /// Some part of it is quoted (`'`, `"` or `\`).
    pub quoted: bool,
    /// The bodies of its `$(...)` / `$((...))`, backtick and `<(...)` / `>(...)`
    /// substitutions, outermost only.
    pub subs: Vec<Span>,
}

/// A redirection: `[fd]op [target]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// From the fd (if any) to the end of the target.
    pub span: Span,
    /// The file descriptor written before the operator (`2>`), if any.
    pub fd: Option<u32>,
    /// `<`, `>`, `>>`, `>|`, `<>`, `<&`, `>&`, `&>`, `&>>`, `<<`, `<<-`, `<<<`.
    pub op: &'static str,
    /// The file, descriptor, heredoc delimiter or here-string.
    pub target: Option<Word>,
}

impl Redirect {
    /// Writes to a file: `>`, `>>`, `>|`, `&>`, `&>>` (not a descriptor duplication).
    pub fn is_output(&self) -> bool {
        matches!(self.op, ">" | ">>" | ">|" | "&>" | "&>>")
    }
}

/// A heredoc body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heredoc {
    /// The delimiter, quotes removed.
    pub delim: String,
    /// `<<-`: leading tabs are stripped.
    pub strip_tabs: bool,
    /// The body, from the line after the opening one up to (not including) the delimiter
    /// line; to the end of the source when the delimiter never comes.
    pub body: Span,
}

/// A control operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `;` (and `;;`, `;&`, `;;&`).
    Seq,
    /// `&&`.
    And,
    /// `||`.
    Or,
    /// `|`, `|&`.
    Pipe,
    /// `&`.
    Bg,
    /// A newline.
    Newline,
}

/// A token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tok {
    Word(Word),
    Op(Op, Span),
    /// `(`.
    Open(Span),
    /// `)`.
    Close(Span),
    Redirect(Redirect),
}

/// Lexes `src[range]`; spans are into the whole `src`.
pub struct Lexer<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
    end: usize,
    /// Heredocs opened on the current line: `(delimiter, strip tabs)`.
    pending: Vec<(String, bool)>,
    /// The heredoc bodies skipped so far.
    pub heredocs: Vec<Heredoc>,
    /// The `#` comments skipped so far.
    pub comments: Vec<Span>,
    /// The next word starts a command: a `(` there opens a subshell.
    cmd_start: bool,
}

fn is_meta(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>')
}

impl<'a> Lexer<'a> {
    pub fn new(s: &'a str, range: Span) -> Self {
        let end = range.end.min(s.len());
        Lexer { s, b: s.as_bytes(), i: range.start.min(end), end, pending: Vec::new(), heredocs: Vec::new(), comments: Vec::new(), cmd_start: true }
    }

    fn peek(&self, k: usize) -> Option<u8> {
        let j = self.i + k;
        (j < self.end).then(|| self.b[j])
    }

    /// The length of a `\` continuation at `j` (`\` + newline, or + CRLF), else 0.
    fn continuation(&self, j: usize) -> usize {
        match (self.b.get(j), self.b.get(j + 1), self.b.get(j + 2)) {
            (Some(b'\\'), Some(b'\n'), _) if j + 1 < self.end => 2,
            (Some(b'\\'), Some(b'\r'), Some(b'\n')) if j + 2 < self.end => 3,
            // A `\` ending the text continues onto a line not given.
            (Some(b'\\'), _, _) if j + 1 == self.end => 1,
            _ => 0,
        }
    }

    /// The length of a `<name>` placeholder at `j` (docs' usage lines: `<file>`,
    /// `<session.jsonl>`), else 0. Not a redirection: nothing in shell writes `<x>` glued.
    fn placeholder(&self, j: usize) -> usize {
        if self.b.get(j) != Some(&b'<') || !self.b.get(j + 1).is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') {
            return 0;
        }
        let mut k = j + 1;
        while k < self.end && !is_meta(self.b[k]) && !matches!(self.b[k], b'\'' | b'"' | b'`' | b'$') {
            k += 1;
        }
        let glued = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'_' | b'-' | b'$' | b'~' | b'(');
        if k < self.end && self.b[k] == b'>' && !(k + 1 < self.end && glued(self.b[k + 1])) {
            k + 1 - j
        } else {
            0
        }
    }

    /// Skips blanks and continuations (not newlines).
    fn skip_blanks(&mut self) {
        while self.i < self.end {
            match self.b[self.i] {
                b' ' | b'\t' | b'\r' => self.i += 1,
                b'\\' => match self.continuation(self.i) {
                    0 => return,
                    n => self.i += n,
                },
                _ => return,
            }
        }
    }

    /// The length of the UTF-8 character at `j`.
    fn char_len(&self, j: usize) -> usize {
        self.s[j..].chars().next().map_or(1, char::len_utf8)
    }

    /// The index of the `)` closing the `(` at `open` (or the end).
    fn close_paren(&self, open: usize) -> usize {
        self.close_of(open, b'(', b')')
    }

    fn close_of(&self, open: usize, o: u8, c: u8) -> usize {
        let mut depth = 0usize;
        let mut j = open;
        while j < self.end {
            let x = self.b[j];
            if x == b'\\' {
                j += 2;
                continue;
            }
            if x == b'\'' {
                j = self.find_byte(j + 1, b'\'') + 1;
                continue;
            }
            if x == b'"' {
                j = self.dquote_end(j + 1) + 1;
                continue;
            }
            if x == b'`' && o != b'`' {
                j = self.backtick_end(j + 1) + 1;
                continue;
            }
            if x == o {
                depth += 1;
            } else if x == c {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return j;
                }
            }
            j += 1;
        }
        self.end
    }

    /// The index of the next `c` from `j` (or the end).
    fn find_byte(&self, j: usize, c: u8) -> usize {
        (j..self.end).find(|&k| self.b[k] == c).unwrap_or(self.end)
    }

    /// The index of the `"` closing a double-quoted string whose content starts at `j`.
    fn dquote_end(&self, mut j: usize) -> usize {
        while j < self.end {
            match self.b[j] {
                b'\\' => j += 2,
                b'"' => return j,
                b'$' if self.b.get(j + 1) == Some(&b'(') => j = self.close_paren(j + 1) + 1,
                b'`' => j = self.backtick_end(j + 1) + 1,
                _ => j += 1,
            }
        }
        self.end
    }

    /// The index of the backtick closing one whose content starts at `j`.
    fn backtick_end(&self, mut j: usize) -> usize {
        while j < self.end {
            match self.b[j] {
                b'\\' => j += 2,
                b'`' => return j,
                _ => j += 1,
            }
        }
        self.end
    }

    /// The heredocs: those skipped, then those opened on the last line (an empty body at
    /// the end).
    pub fn finish(self) -> Vec<Heredoc> {
        let mut out = self.heredocs;
        let end = self.end;
        out.extend(self.pending.into_iter().map(|(delim, strip_tabs)| Heredoc { delim, strip_tabs, body: end..end }));
        out
    }

    /// Skips the bodies of the heredocs opened on the line just ended.
    fn heredoc_bodies(&mut self) {
        for (delim, strip_tabs) in std::mem::take(&mut self.pending) {
            let start = self.i;
            let mut body = start..self.end;
            while self.i < self.end {
                let line_start = self.i;
                let e = self.find_byte(self.i, b'\n');
                self.i = (e + 1).min(self.end);
                if self.s[line_start..e].trim() == delim {
                    body = start..line_start;
                    break;
                }
            }
            self.heredocs.push(Heredoc { delim, strip_tabs, body });
        }
    }

    /// An expansion starting at `self.i`: `$(...)`, `${...}`, a backtick, `<(...)`,
    /// `>(...)`. Appends its raw text to `text`, records the body of a command substitution,
    /// advances past it.
    fn substitution(&mut self, text: &mut String, subs: &mut Vec<Span>) {
        let start = self.i;
        let (body, close) = match self.b[start] {
            b'`' => {
                let close = self.backtick_end(start + 1);
                (Some(start + 1..close), close)
            }
            b'$' if self.peek(1) == Some(b'{') => (None, self.close_of(start + 1, b'{', b'}')),
            _ => {
                let close = self.close_paren(start + 1);
                (Some((start + 2).min(close)..close), close)
            }
        };
        subs.extend(body);
        let next = (close + 1).min(self.end);
        text.push_str(&self.s[start..next]);
        self.i = next;
    }

    /// One word starting at `self.i`.
    fn word(&mut self) -> Word {
        let start = self.i;
        let mut text = String::new();
        let (mut exact, mut quoted) = (true, false);
        let mut subs = Vec::new();
        if matches!(self.b[start], b'<' | b'>') && self.peek(1) == Some(b'(') {
            // A process substitution: `<(...)`, `>(...)`.
            exact = false;
            self.substitution(&mut text, &mut subs);
        }
        while self.i < self.end {
            let c = self.b[self.i];
            match c {
                b'(' => {
                    // Not at a command start, so not a subshell: an array assignment
                    // (`A=(x y)`), a function name (`f()`), or text (`see (below)`).
                    let close = self.close_paren(self.i);
                    let next = (close + 1).min(self.end);
                    text.push_str(&self.s[self.i..next]);
                    self.i = next;
                }
                b'<' if self.placeholder(self.i) > 0 => {
                    let n = self.placeholder(self.i);
                    exact = false;
                    text.push_str(&self.s[self.i..self.i + n]);
                    self.i += n;
                }
                _ if is_meta(c) => break,
                b'\'' => {
                    quoted = true;
                    let close = self.find_byte(self.i + 1, b'\'');
                    text.push_str(&self.s[self.i + 1..close]);
                    self.i = (close + 1).min(self.end);
                }
                b'"' => {
                    quoted = true;
                    self.i += 1;
                    while self.i < self.end && self.b[self.i] != b'"' {
                        match self.b[self.i] {
                            b'\\' if self.i + 1 < self.end && matches!(self.b[self.i + 1], b'"' | b'\\' | b'$' | b'`' | b'\n') => {
                                if self.b[self.i + 1] != b'\n' {
                                    text.push(self.b[self.i + 1] as char);
                                }
                                self.i += 2;
                            }
                            b'$' if matches!(self.peek(1), Some(b'(' | b'{')) => {
                                exact = false;
                                self.substitution(&mut text, &mut subs);
                            }
                            b'`' => {
                                exact = false;
                                self.substitution(&mut text, &mut subs);
                            }
                            x => {
                                if x == b'$' {
                                    exact = false;
                                }
                                let n = self.char_len(self.i);
                                text.push_str(&self.s[self.i..self.i + n]);
                                self.i += n;
                            }
                        }
                    }
                    self.i = (self.i + 1).min(self.end);
                }
                b'\\' => match self.continuation(self.i) {
                    0 => {
                        quoted = true;
                        let n = self.char_len(self.i + 1);
                        text.push_str(&self.s[self.i + 1..self.i + 1 + n]);
                        self.i += 1 + n;
                    }
                    n => self.i += n,
                },
                b'$' if matches!(self.peek(1), Some(b'(' | b'{')) => {
                    exact = false;
                    self.substitution(&mut text, &mut subs);
                }
                b'`' => {
                    exact = false;
                    self.substitution(&mut text, &mut subs);
                }
                _ => {
                    match c {
                        b'$' | b'*' | b'?' | b'[' => exact = false,
                        b'~' if self.i == start => exact = false,
                        // Brace expansion (`{a,b}`); a lone `{` is the group keyword.
                        b'{' if self.i == start && self.peek(1).is_some_and(|n| !is_meta(n)) => exact = false,
                        _ => {}
                    }
                    let n = self.char_len(self.i);
                    text.push_str(&self.s[self.i..self.i + n]);
                    self.i += n;
                }
            }
        }
        Word { span: start..self.i, text, exact, quoted, subs }
    }

    /// A redirection whose operator starts at `self.i` (`fd` and `start` from a digit word
    /// right before it).
    fn redirect(&mut self, fd: Option<u32>, start: usize) -> Redirect {
        let two = |l: &Self, a: u8| l.peek(1) == Some(a);
        let (op, n): (&'static str, usize) = match self.b[self.i] {
            b'&' if self.peek(2) == Some(b'>') => ("&>>", 3),
            b'&' => ("&>", 2),
            b'<' if two(self, b'<') && self.peek(2) == Some(b'<') => ("<<<", 3),
            b'<' if two(self, b'<') && self.peek(2) == Some(b'-') => ("<<-", 3),
            b'<' if two(self, b'<') => ("<<", 2),
            b'<' if two(self, b'>') => ("<>", 2),
            b'<' if two(self, b'&') => ("<&", 2),
            b'<' => ("<", 1),
            _ if two(self, b'>') => (">>", 2),
            _ if two(self, b'|') => (">|", 2),
            _ if two(self, b'&') => (">&", 2),
            _ => (">", 1),
        };
        self.i += n;
        let op_end = self.i;
        self.skip_blanks();
        let target = match self.peek(0) {
            Some(b'<' | b'>') if self.peek(1) == Some(b'(') || self.placeholder(self.i) > 0 => Some(self.word()),
            Some(c) if !is_meta(c) && !(c == b'#' && self.i > op_end) => Some(self.word()),
            _ => None,
        };
        if matches!(op, "<<" | "<<-") {
            if let Some(t) = &target {
                self.pending.push((t.text.clone(), op == "<<-"));
            }
        }
        let end = target.as_ref().map_or(op_end, |t| t.span.end);
        Redirect { span: start..end, fd, op, target }
    }
}

/// Words after which a command starts.
const LEADERS: &[&str] = &["if", "then", "else", "elif", "do", "while", "until", "!", "{", "time"];

impl Iterator for Lexer<'_> {
    type Item = Tok;

    fn next(&mut self) -> Option<Tok> {
        let tok = self.token()?;
        self.cmd_start = match &tok {
            Tok::Op(..) | Tok::Open(_) => true,
            Tok::Close(_) => false,
            Tok::Word(w) => !w.quoted && LEADERS.contains(&w.text.as_str()),
            Tok::Redirect(_) => self.cmd_start,
        };
        Some(tok)
    }
}

impl Lexer<'_> {
    fn token(&mut self) -> Option<Tok> {
        loop {
            self.skip_blanks();
            if self.i >= self.end {
                return None;
            }
            let s = self.i;
            let c = self.b[s];
            let op = |l: &mut Self, op: Op, n: usize| {
                l.i += n;
                Some(Tok::Op(op, s..s + n))
            };
            return match c {
                b'#' => {
                    self.i = self.find_byte(s, b'\n');
                    self.comments.push(s..self.i);
                    continue;
                }
                b'\n' => {
                    self.i += 1;
                    self.heredoc_bodies();
                    Some(Tok::Op(Op::Newline, s..s + 1))
                }
                b';' => {
                    let n = match (self.peek(1), self.peek(2)) {
                        (Some(b';'), Some(b'&')) => 3,
                        (Some(b';' | b'&'), _) => 2,
                        _ => 1,
                    };
                    op(self, Op::Seq, n)
                }
                b'&' => match self.peek(1) {
                    Some(b'&') => op(self, Op::And, 2),
                    Some(b'>') => Some(Tok::Redirect(self.redirect(None, s))),
                    _ => op(self, Op::Bg, 1),
                },
                b'|' => match self.peek(1) {
                    Some(b'|') => op(self, Op::Or, 2),
                    Some(b'&') => op(self, Op::Pipe, 2),
                    _ => op(self, Op::Pipe, 1),
                },
                b'(' if self.cmd_start => {
                    self.i += 1;
                    Some(Tok::Open(s..s + 1))
                }
                b')' => {
                    self.i += 1;
                    Some(Tok::Close(s..s + 1))
                }
                b'<' | b'>' if self.peek(1) != Some(b'(') && self.placeholder(s) == 0 => {
                    Some(Tok::Redirect(self.redirect(None, s)))
                }
                _ => {
                    let w = self.word();
                    // A descriptor right before a redirection: `2>`, `0<`.
                    if !w.quoted
                        && !w.text.is_empty()
                        && w.text.bytes().all(|d| d.is_ascii_digit())
                        && matches!(self.peek(0), Some(b'<' | b'>'))
                        && self.peek(1) != Some(b'(')
                    {
                        let fd = w.text.parse().ok();
                        return Some(Tok::Redirect(self.redirect(fd, s)));
                    }
                    Some(Tok::Word(w))
                }
            };
        }
    }
}
