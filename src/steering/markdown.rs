//! Line-based markdown splitter for steering files.
//!
//! Splits a file into blocks (frontmatter keys, headings, list items, paragraphs, fenced
//! code, tables) with 1-based inclusive line ranges and the enclosing heading path. It is
//! deliberately small: it knows exactly the block structure steering files use, and it never
//! treats a `#` line inside a fence as a heading.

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
    let lang = info.split_whitespace().next().unwrap_or("").to_lowercase();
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
    fn fence(&self, i: usize, out: &mut Vec<Fence>) -> usize {
        let (c, run, lang) = fence_open(self.lines[i]).expect("fence");
        out.push(Fence::Delim);
        let mut j = i + 1;
        while j < self.lines.len() {
            if fence_close(self.lines[j], c, run) {
                out.push(Fence::Delim);
                return j;
            }
            out.push(Fence::Inside(lang.clone()));
            j += 1;
        }
        j - 1
    }

    fn run(mut self, start: usize) -> Vec<Block> {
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
        self.blocks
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
    };
    let blocks = parser.run(start);
    Doc {
        frontmatter,
        blocks,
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
}
