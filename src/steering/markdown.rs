//! Line-based markdown splitter for steering files.
//!
//! Splits a file into blocks (frontmatter keys, headings, list items, paragraphs, fenced
//! code, tables) with 1-based inclusive line ranges and the enclosing heading path. It is
//! deliberately small: it knows exactly the block structure steering files use, and it never
//! treats a `#` line inside a fence as a heading.
//!
//! The same pass classifies every line once ([`LineIndex`]): prose, heading, code, or a shell
//! command line; with its fence, its `\`-joined logical line and its heading path. Lint
//! (`needs-approval`), run evidence and `profile` all read lines through it.

use super::model::ItemKind;

/// Where a line sits relative to fenced code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fence {
    /// Not in a fence.
    None,
    /// An opening or closing fence delimiter line.
    Delim,
    /// Inside a fence whose info string starts with this (lowercased) language word.
    Inside(String),
}

/// Fence languages whose lines are shell commands (`""`: an unlabeled fence).
pub const SHELL_LANGS: &[&str] =
    &["", "bash", "sh", "zsh", "shell", "console", "shell-session", "shellsession", "terminal"];

/// What one line of a markdown file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// Outside fences and not a heading (frontmatter included).
    Prose,
    /// An ATX heading of this level.
    Heading(u8),
    /// In a fenced block (delimiters included) and not a [`LineKind::Shell`] line.
    Code,
    /// A command line: inside a [`SHELL_LANGS`] fence, not a comment, not a heredoc body.
    Shell,
}

/// One fenced code block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fenced {
    /// The info string's first word, lower-cased (`""` when unlabeled).
    pub lang: String,
    /// 1-based line of the opening delimiter.
    pub open: u32,
    /// 1-based last line of the body (the line before the closing delimiter, or the last
    /// line of the file when the fence never closes).
    pub last: u32,
}

impl Fenced {
    /// The body's 1-based lines.
    pub fn body(&self) -> std::ops::RangeInclusive<u32> {
        self.open + 1..=self.last
    }
}

/// Every line of a markdown file, classified once.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LineIndex {
    /// The lines as written.
    pub lines: Vec<String>,
    /// Per line: the line joined with its `\` continuation lines (in a fence inside a
    /// blockquote, without the `>` markers).
    pub logical: Vec<String>,
    /// Per line: its kind.
    pub kinds: Vec<LineKind>,
    /// The fenced blocks, in order. Fences inside blockquotes are classified in `kinds` and
    /// `logical` but not listed: their `lines` keep the `>` markers.
    pub fences: Vec<Fenced>,
}

impl LineIndex {
    /// The index of markdown `text`.
    pub fn markdown(text: &str) -> LineIndex {
        parse(text).index
    }

    /// Line `i` (0-based) is a shell command line.
    pub fn is_shell(&self, i: usize) -> bool {
        self.kinds.get(i) == Some(&LineKind::Shell)
    }

    /// Line `i` (0-based) is in a fenced block, delimiters included.
    pub fn is_code(&self, i: usize) -> bool {
        matches!(self.kinds.get(i), Some(LineKind::Code | LineKind::Shell))
    }

    /// Line `i` (0-based) is a heading.
    pub fn is_heading(&self, i: usize) -> bool {
        matches!(self.kinds.get(i), Some(LineKind::Heading(_)))
    }

    /// The index in [`LineIndex::fences`] of the fence whose body holds 1-based `line`.
    pub fn fence_at(&self, line: u32) -> Option<usize> {
        self.fences.iter().position(|f| f.body().contains(&line))
    }

    /// The headings enclosing 1-based line `l` (itself, if a heading): `(level, line)`,
    /// outermost first.
    pub fn heading_path(&self, l: u32) -> Vec<(usize, u32)> {
        let mut path: Vec<(usize, u32)> = Vec::new();
        for (i, k) in self.kinds.iter().enumerate().take(l as usize) {
            if let LineKind::Heading(level) = *k {
                let level = level as usize;
                path.retain(|&(lv, _)| lv < level);
                path.push((level, i as u32 + 1));
            }
        }
        path
    }
}

/// Per line: the line joined with its `\` continuation lines.
fn logical_lines(lines: &[String]) -> Vec<String> {
    (0..lines.len())
        .map(|i| {
            let mut t = lines[i].clone();
            let mut j = i;
            while t.trim_end().ends_with('\\') && j + 1 < lines.len() {
                t = format!("{} {}", t.trim_end().trim_end_matches('\\'), lines[j + 1].trim());
                j += 1;
            }
            t
        })
        .collect()
}

/// The delimiter of a heredoc opened on `line` (`<<EOF`, `<<'EOF'`, `<<-"EOF"`), if any.
pub fn heredoc_delim(line: &str) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r#"(?:^|[^<])<<-?\s*['"]?([A-Za-z_][A-Za-z0-9_]*)['"]?"#).unwrap());
    re.captures(line).map(|c| c[1].to_string())
}

/// The [`LineIndex`] of `lines`, given its fences and `(line index, level)` headings; lines
/// before `start` are frontmatter.
fn index(lines: &[&str], start: usize, fences: Vec<Fenced>, headings: &[(usize, u8)]) -> LineIndex {
    let mut kinds = vec![LineKind::Prose; lines.len()];
    for &(i, level) in headings {
        kinds[i] = LineKind::Heading(level);
    }
    for f in &fences {
        let close = (f.last as usize + 1).min(lines.len());
        for k in &mut kinds[f.open as usize - 1..close] {
            *k = LineKind::Code;
        }
        if SHELL_LANGS.contains(&f.lang.as_str()) {
            mark_shell(&mut kinds, f.body().map(|l| (l as usize - 1, lines[l as usize - 1])));
        }
    }
    // Fences inside blockquotes: classified on their text without the `>` markers.
    let mut texts: Vec<&str> = lines.to_vec();
    for (lang, span) in quoted_fences(lines, start, &kinds) {
        for i in span.lines() {
            kinds[i] = LineKind::Code;
            texts[i] = unquote(lines[i], span.depth).unwrap_or(lines[i]);
        }
        if SHELL_LANGS.contains(&lang.as_str()) {
            mark_shell(&mut kinds, span.body().map(|i| (i, texts[i])));
        }
    }
    let logical = logical_lines(&texts.iter().map(|l| l.to_string()).collect::<Vec<_>>());
    let lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    LineIndex { lines, logical, kinds, fences }
}

/// Mark the command lines of a shell fence's body (`(0-based line, text)`) as
/// [`LineKind::Shell`]: not comments, not heredoc bodies.
fn mark_shell<'a>(kinds: &mut [LineKind], body: impl Iterator<Item = (usize, &'a str)>) {
    let mut delim: Option<String> = None;
    for (i, text) in body {
        if let Some(d) = &delim {
            if text.trim() == d {
                delim = None;
            }
            continue;
        }
        // A comment line documents; it runs nothing.
        if !text.trim_start().starts_with('#') {
            kinds[i] = LineKind::Shell;
        }
        delim = heredoc_delim(text);
    }
}

/// A fence inside a blockquote: 0-based lines `open..=end` (delimiters included; `closed`
/// when `end` is a closing delimiter), quoted `depth` levels deep.
struct QuotedSpan {
    open: usize,
    end: usize,
    closed: bool,
    depth: usize,
}

impl QuotedSpan {
    fn lines(&self) -> std::ops::RangeInclusive<usize> {
        self.open..=self.end
    }

    fn body(&self) -> std::ops::RangeInclusive<usize> {
        self.open + 1..=if self.closed { self.end - 1 } else { self.end }
    }
}

/// `l` without `depth` blockquote markers (each: up to three spaces, `>`, one optional
/// space); `None` when it has fewer.
fn unquote(l: &str, depth: usize) -> Option<&str> {
    let mut t = l;
    for _ in 0..depth {
        if indent(t) > 3 {
            return None;
        }
        let r = t.trim_start_matches(' ').strip_prefix('>')?;
        t = r.strip_prefix(' ').unwrap_or(r);
    }
    Some(t)
}

/// The blockquote depth of `l` and its text inside the quotes.
fn quote_depth(l: &str) -> (usize, &str) {
    let mut depth = 0;
    let mut t = l;
    while let Some(r) = unquote(t, 1) {
        depth += 1;
        t = r;
    }
    (depth, t)
}

/// The fences that open inside a blockquote (`> ```bash`) among prose lines from `start`.
/// The fence ends at its closing delimiter or where the quote does.
fn quoted_fences(lines: &[&str], start: usize, kinds: &[LineKind]) -> Vec<(String, QuotedSpan)> {
    let mut out = Vec::new();
    let mut i = start;
    while i < lines.len() {
        let (depth, rest) = quote_depth(lines[i]);
        let open = (depth > 0 && kinds[i] == LineKind::Prose && indent(rest) <= 3)
            .then(|| fence_open(rest))
            .flatten();
        let Some((c, run, lang)) = open else {
            i += 1;
            continue;
        };
        let mut span = QuotedSpan { open: i, end: i, closed: false, depth };
        for (j, l) in lines.iter().enumerate().skip(i + 1) {
            let Some(r) = unquote(l, depth) else { break };
            span.end = j;
            if fence_close(r, c, run) {
                span.closed = true;
                break;
            }
        }
        i = span.end + 1;
        out.push((lang, span));
    }
    out
}

/// One source line of a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// 1-based line number.
    pub no: u32,
    /// Raw text (without the newline).
    pub text: String,
    /// Fence position of the line.
    pub fence: Fence,
}

/// One block of a markdown file; becomes one [`super::Item`].
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// Item kind.
    pub kind: ItemKind,
    /// 1-based inclusive line range (trailing blank lines excluded).
    pub start: u32,
    /// Last line of the block.
    pub end: u32,
    /// Enclosing heading titles, outermost first.
    pub section: Vec<String>,
    /// The block's lines, `start..=end`.
    pub lines: Vec<Line>,
}

impl Block {
    /// The raw text of the block: its lines joined with `\n`.
    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// A parsed markdown file.
#[derive(Debug, Clone, PartialEq)]
pub struct Doc {
    /// The frontmatter parsed as YAML into JSON; `None` if absent or not valid YAML.
    pub frontmatter: Option<serde_json::Value>,
    /// Blocks in line order.
    pub blocks: Vec<Block>,
    /// Every line, classified.
    pub index: LineIndex,
}

/// Split `src` into lines without line terminators (a trailing newline adds no line).
pub fn split_lines(src: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = src
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

fn is_blank(l: &str) -> bool {
    l.trim().is_empty()
}

/// Leading indentation width (tab = 4).
pub(crate) fn indent(l: &str) -> usize {
    let mut n = 0;
    for c in l.chars() {
        match c {
            ' ' => n += 1,
            '\t' => n += 4,
            _ => break,
        }
    }
    n
}

/// An opening fence: `(char, run length, info language)`.
fn fence_open(l: &str) -> Option<(char, usize, String)> {
    let t = l.trim_start();
    let c = t.chars().next()?;
    if c != '`' && c != '~' {
        return None;
    }
    let run = t.chars().take_while(|&x| x == c).count();
    if run < 3 {
        return None;
    }
    let info = &t[run..];
    if c == '`' && info.contains('`') {
        return None;
    }
    // `bash{1,3}` and `bash,ignore` are bash.
    let lang = info
        .split(|c: char| c.is_whitespace() || c == '{' || c == ',')
        .find(|w| !w.is_empty())
        .unwrap_or("")
        .to_lowercase();
    Some((c, run, lang))
}

fn fence_close(l: &str, c: char, run: usize) -> bool {
    let t = l.trim();
    let n = t.chars().take_while(|&x| x == c).count();
    n >= run && t.chars().all(|x| x == c)
}

/// ATX heading: `(level, title)`.
fn heading(l: &str) -> Option<(usize, String)> {
    if indent(l) > 3 {
        return None;
    }
    let t = l.trim_start();
    let level = t.chars().take_while(|&c| c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &t[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let title = rest.trim().trim_end_matches('#').trim_end().to_string();
    Some((level, title))
}

fn is_table(l: &str) -> bool {
    l.trim_start().starts_with('|')
}

fn is_hr(l: &str) -> bool {
    if indent(l) > 3 {
        return false;
    }
    let t: String = l.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(c) = t.chars().next() else {
        return false;
    };
    matches!(c, '-' | '*' | '_') && t.len() >= 3 && t.chars().all(|x| x == c)
}

/// A list marker: returns the content indent (column where the item's text starts).
pub(crate) fn list_marker(l: &str) -> Option<usize> {
    let ind = indent(l);
    let t = l.trim_start();
    let marker_len = if t.starts_with(['-', '*', '+']) {
        1
    } else {
        let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 || digits > 9 {
            return None;
        }
        match t[digits..].chars().next() {
            Some('.') | Some(')') => digits + 1,
            _ => return None,
        }
    };
    let rest = &t[marker_len..];
    if rest.is_empty() {
        return Some(ind + marker_len + 1);
    }
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let spaces = rest.chars().take_while(|c| *c == ' ').count().clamp(1, 4);
    Some(ind + marker_len + spaces)
}

/// A line that starts a new block (and so cannot be a lazy continuation).
fn is_block_start(l: &str) -> bool {
    (indent(l) <= 3 && fence_open(l).is_some())
        || heading(l).is_some()
        || is_table(l)
        || is_hr(l)
        || list_marker(l).is_some()
}

struct Parser<'a> {
    lines: Vec<&'a str>,
    stack: Vec<(usize, String)>,
    blocks: Vec<Block>,
    fences: Vec<Fenced>,
    headings: Vec<(usize, u8)>,
}

impl<'a> Parser<'a> {
    fn section(&self) -> Vec<String> {
        self.stack.iter().map(|(_, t)| t.clone()).collect()
    }

    fn line(&self, i: usize, fence: Fence) -> Line {
        Line {
            no: (i + 1) as u32,
            text: self.lines[i].to_string(),
            fence,
        }
    }

    /// Push a block over `start..=end` (0-based) with explicit per-line fence states.
    fn push(&mut self, kind: ItemKind, start: usize, end: usize, fences: Vec<Fence>) {
        let section = self.section();
        let lines = (start..=end)
            .zip(fences)
            .map(|(i, f)| self.line(i, f))
            .collect();
        self.blocks.push(Block {
            kind,
            start: (start + 1) as u32,
            end: (end + 1) as u32,
            section,
            lines,
        });
    }

    fn push_plain(&mut self, kind: ItemKind, start: usize, end: usize) {
        let fences = vec![Fence::None; end - start + 1];
        self.push(kind, start, end, fences);
    }

    /// Consume a fence opening at `i`; returns the index of its closing line (or the last
    /// line) and appends fence states for `i..=close` to `out`.
    fn fence(&mut self, i: usize, out: &mut Vec<Fence>) -> usize {
        let (c, run, lang) = fence_open(self.lines[i]).expect("fence");
        out.push(Fence::Delim);
        // A closing delimiter is indented at most 3 columns past the opening one: a deeper
        // one is the fence's text (a template that quotes a fence of its own).
        let max_indent = indent(self.lines[i]) + 3;
        let mut j = i + 1;
        while j < self.lines.len() {
            if indent(self.lines[j]) <= max_indent && fence_close(self.lines[j], c, run) {
                out.push(Fence::Delim);
                self.fences.push(Fenced { lang, open: (i + 1) as u32, last: j as u32 });
                return j;
            }
            out.push(Fence::Inside(lang.clone()));
            j += 1;
        }
        self.fences.push(Fenced { lang, open: (i + 1) as u32, last: j as u32 });
        j - 1
    }

    fn run(mut self, start: usize) -> (Vec<Block>, LineIndex) {
        let n = self.lines.len();
        let mut i = start;
        while i < n {
            let l = self.lines[i];
            if is_blank(l) {
                i += 1;
                continue;
            }
            if indent(l) <= 3 && fence_open(l).is_some() {
                let mut fences = Vec::new();
                let close = self.fence(i, &mut fences);
                self.push(ItemKind::Code, i, close, fences);
                i = close + 1;
                continue;
            }
            if let Some((level, title)) = heading(l) {
                while self.stack.last().is_some_and(|(lv, _)| *lv >= level) {
                    self.stack.pop();
                }
                self.push_plain(ItemKind::Heading, i, i);
                self.headings.push((i, level as u8));
                self.stack.push((level, title));
                i += 1;
                continue;
            }
            if is_table(l) {
                let mut j = i;
                while j + 1 < n && is_table(self.lines[j + 1]) {
                    j += 1;
                }
                self.push_plain(ItemKind::Table, i, j);
                i = j + 1;
                continue;
            }
            if is_hr(l) {
                i += 1;
                continue;
            }
            if list_marker(l).is_some() {
                i = self.list_item(i);
                continue;
            }
            // Paragraph.
            let mut j = i;
            while j + 1 < n && !is_blank(self.lines[j + 1]) && !is_block_start(self.lines[j + 1]) {
                j += 1;
            }
            self.push_plain(ItemKind::Paragraph, i, j);
            i = j + 1;
        }
        let index = index(&self.lines, start, self.fences, &self.headings);
        (self.blocks, index)
    }

    /// Parse the list item starting at `i`; returns the index to continue from.
    fn list_item(&mut self, i: usize) -> usize {
        let n = self.lines.len();
        let marker_indent = indent(self.lines[i]);
        let mut fences = vec![Fence::None];
        let mut end = i;
        let mut j = i + 1;
        let mut blank_seen = false;
        while j < n {
            let l = self.lines[j];
            if is_blank(l) {
                blank_seen = true;
                j += 1;
                continue;
            }
            if list_marker(l).is_some() && !is_hr(l) {
                break;
            }
            let ind = indent(l);
            if ind > marker_indent && fence_open(l).is_some() {
                // Blank lines between the last content line and this fence.
                fences.extend(std::iter::repeat_n(Fence::None, j - end - 1));
                let close = self.fence(j, &mut fences);
                end = close;
                j = close + 1;
                blank_seen = false;
                continue;
            }
            if is_table(l) {
                break;
            }
            let continues = if ind > marker_indent {
                heading(l).is_none() || ind > 3
            } else {
                !blank_seen && !is_block_start(l)
            };
            if !continues {
                break;
            }
            fences.extend(std::iter::repeat_n(Fence::None, j - end));
            end = j;
            blank_seen = false;
            j += 1;
        }
        self.push(ItemKind::Bullet, i, end, fences);
        j.max(end + 1)
    }
}

/// The frontmatter block: `(closing line index, yaml text)` if the file starts with `---`.
fn frontmatter_span(lines: &[&str]) -> Option<usize> {
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return None;
    }
    (1..lines.len()).find(|&j| matches!(lines[j].trim_end(), "---" | "..."))
}

/// Parse only the frontmatter of `src` (as JSON), if any.
pub fn frontmatter(src: &str) -> Option<serde_json::Value> {
    let lines = split_lines(src);
    let close = frontmatter_span(&lines)?;
    parse_yaml(&lines[1..close])
}

/// Parse frontmatter lines as YAML. Agents read frontmatter leniently (an unquoted
/// `description:` containing `: ` is common and is not valid YAML), so when strict parsing
/// fails, fall back to `key: rest of line` pairs (continuation lines folded in).
fn parse_yaml(lines: &[&str]) -> Option<serde_json::Value> {
    let yaml = lines.join("\n");
    if let Ok(v) = serde_yaml::from_str::<serde_yaml::Value>(&yaml) {
        if v.is_null() {
            return None;
        }
        return serde_json::to_value(v).ok();
    }
    let mut map = serde_json::Map::new();
    let mut key: Option<String> = None;
    for l in lines {
        if is_yaml_key(l) {
            let (k, v) = l.split_once(':').unwrap_or((l, ""));
            let k = k.trim().to_string();
            map.insert(k.clone(), serde_json::Value::String(v.trim().to_string()));
            key = Some(k);
        } else if let (Some(k), false) = (&key, is_blank(l)) {
            if let Some(serde_json::Value::String(s)) = map.get_mut(k) {
                if !s.is_empty() {
                    s.push(' ');
                }
                s.push_str(l.trim());
            }
        }
    }
    (!map.is_empty()).then_some(serde_json::Value::Object(map))
}

/// A top-level YAML key line (`key:` at column 0).
fn is_yaml_key(l: &str) -> bool {
    let Some(c) = l.chars().next() else {
        return false;
    };
    if c.is_whitespace() || matches!(c, '#' | '-' | '{' | '[') {
        return false;
    }
    l.contains(':')
}

/// Parse a markdown file into blocks.
pub fn parse(src: &str) -> Doc {
    let lines = split_lines(src);
    let mut blocks = Vec::new();
    let mut frontmatter = None;
    let mut start = 0;
    if let Some(close) = frontmatter_span(&lines) {
        frontmatter = parse_yaml(&lines[1..close]);
        let keys: Vec<usize> = (1..close).filter(|&k| is_yaml_key(lines[k])).collect();
        for (n, &k) in keys.iter().enumerate() {
            let mut end = keys.get(n + 1).map_or(close - 1, |&next| next - 1);
            while end > k && is_blank(lines[end]) {
                end -= 1;
            }
            blocks.push(Block {
                kind: ItemKind::Frontmatter,
                start: (k + 1) as u32,
                end: (end + 1) as u32,
                section: Vec::new(),
                lines: (k..=end)
                    .map(|i| Line {
                        no: (i + 1) as u32,
                        text: lines[i].to_string(),
                        fence: Fence::None,
                    })
                    .collect(),
            });
        }
        start = close + 1;
    }
    let parser = Parser {
        lines,
        stack: Vec::new(),
        blocks,
        fences: Vec::new(),
        headings: Vec::new(),
    };
    let (blocks, index) = parser.run(start);
    Doc {
        frontmatter,
        blocks,
        index,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(d: &Doc) -> Vec<(ItemKind, u32, u32)> {
        d.blocks.iter().map(|b| (b.kind, b.start, b.end)).collect()
    }

    #[test]
    fn frontmatter_keys_become_items() {
        let d = parse("---\nname: x\ndescription: >\n  long\n  text\n---\n# T\n");
        assert_eq!(d.frontmatter.as_ref().unwrap()["name"], "x");
        assert_eq!(
            d.frontmatter.as_ref().unwrap()["description"]
                .as_str()
                .unwrap()
                .trim_end(),
            "long text"
        );
        assert_eq!(
            kinds(&d),
            vec![
                (ItemKind::Frontmatter, 2, 2),
                (ItemKind::Frontmatter, 3, 5),
                (ItemKind::Heading, 7, 7)
            ]
        );
    }

    #[test]
    fn lenient_frontmatter() {
        let d = parse("---\nname: x\ndescription: Has two modes: a and b.\n  More.\n---\n");
        let fm = d.frontmatter.unwrap();
        assert_eq!(fm["description"], "Has two modes: a and b. More.");
        assert_eq!(d.blocks.len(), 2);
    }

    #[test]
    fn no_frontmatter_without_closing() {
        let d = parse("---\nname: x\n");
        assert!(d.frontmatter.is_none());
    }

    #[test]
    fn headings_build_section_paths() {
        let d = parse("# A\n\n## B\n\npara\n\n## C\n\n### D\n\n- x\n\n# E\n\ny\n");
        let secs: Vec<_> = d
            .blocks
            .iter()
            .map(|b| (b.kind, b.section.join("/")))
            .collect();
        assert_eq!(
            secs,
            vec![
                (ItemKind::Heading, "".into()),
                (ItemKind::Heading, "A".into()),
                (ItemKind::Paragraph, "A/B".into()),
                (ItemKind::Heading, "A".into()),
                (ItemKind::Heading, "A/C".into()),
                (ItemKind::Bullet, "A/C/D".into()),
                (ItemKind::Heading, "".into()),
                (ItemKind::Paragraph, "E".into()),
            ]
        );
    }

    #[test]
    fn hash_lines_in_fences_are_not_headings() {
        let d = parse("# A\n\n```bash\n# comment\nmake x\n```\n\ntext\n");
        assert_eq!(
            kinds(&d),
            vec![
                (ItemKind::Heading, 1, 1),
                (ItemKind::Code, 3, 6),
                (ItemKind::Paragraph, 8, 8)
            ]
        );
        assert_eq!(d.blocks[2].section, vec!["A"]);
        assert_eq!(d.blocks[1].lines[1].fence, Fence::Inside("bash".into()));
        assert_eq!(d.blocks[1].lines[0].fence, Fence::Delim);
    }

    #[test]
    fn tilde_fences() {
        let d = parse("~~~\n```\n# no\n~~~\nafter\n");
        assert_eq!(
            kinds(&d),
            vec![(ItemKind::Code, 1, 4), (ItemKind::Paragraph, 5, 5)]
        );
    }

    #[test]
    fn list_item_owns_indented_fence() {
        let src = "- step one\n  ```bash\n  # comment\n  run it\n\n  # another\n  ```\n- step two\n\nPara\n";
        let d = parse(src);
        assert_eq!(
            kinds(&d),
            vec![
                (ItemKind::Bullet, 1, 7),
                (ItemKind::Bullet, 8, 8),
                (ItemKind::Paragraph, 10, 10)
            ]
        );
        assert_eq!(d.blocks[0].lines.len(), 7);
        assert_eq!(d.blocks[0].lines[2].fence, Fence::Inside("bash".into()));
        assert_eq!(d.blocks[0].lines[4].fence, Fence::Inside("bash".into()));
    }

    #[test]
    fn list_item_fence_after_blank() {
        let src = "1. Do it:\n\n   ```\n   x\n   ```\n\n2. Next\n";
        let d = parse(src);
        assert_eq!(
            kinds(&d),
            vec![(ItemKind::Bullet, 1, 5), (ItemKind::Bullet, 7, 7)]
        );
        assert_eq!(d.blocks[0].lines[1].fence, Fence::None);
        assert_eq!(d.blocks[0].lines[2].fence, Fence::Delim);
    }

    #[test]
    fn list_continuations() {
        let src =
            "- one\n  indented\nlazy\n\n  more para\n\nnot in list\n* two\n+ three\n1) four\n";
        let d = parse(src);
        assert_eq!(
            kinds(&d),
            vec![
                (ItemKind::Bullet, 1, 5),
                (ItemKind::Paragraph, 7, 7),
                (ItemKind::Bullet, 8, 8),
                (ItemKind::Bullet, 9, 9),
                (ItemKind::Bullet, 10, 10),
            ]
        );
    }

    #[test]
    fn nested_bullets_are_separate_items() {
        let d = parse("- a\n  - b\n    more b\n- c\n");
        assert_eq!(
            kinds(&d),
            vec![
                (ItemKind::Bullet, 1, 1),
                (ItemKind::Bullet, 2, 3),
                (ItemKind::Bullet, 4, 4)
            ]
        );
    }

    #[test]
    fn tables_and_paragraphs() {
        let d = parse("Intro line\nsecond line\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\n\nend\n");
        assert_eq!(
            kinds(&d),
            vec![
                (ItemKind::Paragraph, 1, 2),
                (ItemKind::Table, 3, 5),
                (ItemKind::Paragraph, 9, 9)
            ]
        );
    }

    #[test]
    fn paragraph_per_line() {
        let d = parse("One fact.\n\nTwo fact.\n\nThree fact.\n");
        assert_eq!(
            kinds(&d),
            vec![
                (ItemKind::Paragraph, 1, 1),
                (ItemKind::Paragraph, 3, 3),
                (ItemKind::Paragraph, 5, 5)
            ]
        );
    }

    #[test]
    fn crlf_and_text() {
        let d = parse("- a\r\n  b\r\n");
        assert_eq!(d.blocks[0].text(), "- a\n  b");
    }

    use LineKind::{Code, Heading, Prose, Shell};

    #[test]
    fn shell_lines_skip_comments_heredoc_bodies_and_other_languages() {
        let md = "# T\n\n```bash\n# note\nmake x\ncat > f <<'EOF'\nmake y\nEOF\nmake z\n```\n\n```python\nprint(1)\n```\n\n```\nnpm test\n```\n";
        let ix = LineIndex::markdown(md);
        assert_eq!(
            ix.kinds,
            [
                Heading(1), Prose, Code, Code, Shell, Shell, Code, Code, Shell, Code, Prose, Code,
                Code, Code, Prose, Code, Shell, Code
            ]
        );
        assert!(ix.is_code(2) && !ix.is_shell(2), "a delimiter is code, not a command");
        assert!(ix.is_heading(0));
        let langs: Vec<(&str, u32, u32)> = ix.fences.iter().map(|f| (f.lang.as_str(), f.open, f.last)).collect();
        assert_eq!(langs, [("bash", 3, 9), ("python", 12, 13), ("", 16, 17)]);
        assert_eq!((ix.fence_at(5), ix.fence_at(10), ix.fence_at(17)), (Some(0), None, Some(2)));
    }

    #[test]
    fn continuations_join_into_logical_lines() {
        let ix = LineIndex::markdown("```bash\npython3 x.py add \\\n  --at 1 \\\n  --name n\n```\n");
        assert_eq!(ix.logical[1], "python3 x.py add  --at 1  --name n", "the space before `\\` stays");
        assert_eq!(ix.logical[2], "  --at 1  --name n");
        assert_eq!(ix.logical[3], "  --name n");
    }

    #[test]
    fn heading_paths() {
        let md = "# A\n\n## B\n\n```bash\n# not a heading\n```\n\n### C\n\n## D\n\nx\n";
        let ix = LineIndex::markdown(md);
        assert_eq!(ix.heading_path(7), [(1, 1), (2, 3)]);
        assert_eq!(ix.heading_path(9), [(1, 1), (2, 3), (3, 9)], "a heading encloses itself");
        assert_eq!(ix.heading_path(13), [(1, 1), (2, 11)]);
    }

    #[test]
    fn fences_inside_blockquotes() {
        let md = "> Run:\n>\n> ```bash\n> # note\n> make x \\\n>   --fast\n> ```\n\n> > ```python\n> > print(1)\n\nafter\n";
        let ix = LineIndex::markdown(md);
        assert_eq!(ix.kinds, [Prose, Prose, Code, Code, Shell, Shell, Code, Prose, Code, Code, Prose, Prose]);
        assert_eq!(ix.logical[4], "make x  --fast", "the `> ` markers are stripped");
        assert_eq!(ix.lines[4], "> make x \\", "lines stay as written");
        // The quote ending closes an unclosed fence; the blocks are unchanged.
        assert!(ix.fences.is_empty());
        assert_eq!(kinds(&parse(md)), [(ItemKind::Paragraph, 1, 7), (ItemKind::Paragraph, 9, 10), (ItemKind::Paragraph, 12, 12)]);
        // A `>` line inside a top-level fence is code, not a quote.
        let ix = LineIndex::markdown("```bash\n> ```bash\nmake\n```\n");
        assert_eq!(ix.kinds, [Code, Shell, Shell, Code]);
    }

    /// Where the old classifiers disagreed (the former `shell::fenced_lines`, `prescribe::line_kinds`,
    /// `attrib::heading_path`, `prescribe::Doc`'s top-level-only `code`), the index keeps
    /// the markdown parser's view.
    #[test]
    fn one_answer_where_old_classifiers_disagreed() {
        // `bash{1,3}` is bash (fenced_lines split the info string at `{` and `,`).
        let ix = LineIndex::markdown("```bash{1,3}\nmake\n```\n");
        assert_eq!((ix.fences[0].lang.as_str(), ix.kinds[1]), ("bash", Shell));
        // `terminal` and `shellsession` are both shell (each old list had one of them).
        for lang in ["terminal", "shellsession"] {
            let ix = LineIndex::markdown(&format!("```{lang}\nmake\n```\n"));
            assert_eq!(ix.kinds[1], Shell, "{lang}");
        }
        // A fence a list item owns is code too, and a `# ` line in it is no heading.
        let ix = LineIndex::markdown("# A\n\n- step\n  ```python\n# x\n  ```\n");
        assert_eq!(ix.kinds[2..], [Prose, Code, Code, Code]);
        assert_eq!(ix.heading_path(5), [(1, 1)]);
        // A `# ` line in frontmatter is a YAML comment, not a heading.
        let ix = LineIndex::markdown("---\n# c\nname: x\n---\n# T\n");
        assert_eq!(ix.kinds, [Prose, Prose, Prose, Prose, Heading(1)]);
        // A fence indented four spaces at top level is an indented paragraph, not a fence.
        let ix = LineIndex::markdown("    ```bash\n    make\n    ```\n");
        assert!(ix.fences.is_empty() && !ix.is_shell(1));
        // A template quoting a fence of its own, indented four or more: the inner delimiters
        // are the template's text; the fence ends at the outer one.
        let ix = LineIndex::markdown("```text\nprompt: |\n    ```bash\n    git diff\n    ```\n    more\n```\nafter\n");
        assert_eq!(ix.fences.iter().map(|f| (f.open, f.last)).collect::<Vec<_>>(), [(1, 6)]);
        assert_eq!(ix.kinds[5..], [Code, Code, Prose]);
    }
}
