//! Shell commands as Claude Code's Bash permission checker sees them: one definition shared
//! by `lint` (the `needs-approval` rule: commands steering tells the agent to run) and run
//! evidence (commands the agent ran and was denied).
//!
//! - [`fenced_lines`] / [`shell_blocks`]: the commands in a markdown file's fenced shell
//!   blocks (comments, heredoc bodies and `console` output skipped, `\` continuations joined).
//! - [`simple_commands`]: a command split at `;`, `&&`, `||`, `|`, `&` and newlines, outside
//!   quotes and parentheses.
//! - [`always_asks`] / [`block_asks`]: the constructs Claude Code asks approval for whatever
//!   the allow rules say ([`AskKind`]; the reason strings are Claude Code's own, verified in
//!   `tests/fixtures/claude-2.1.332/FACTS.md` §8 against [`CLAUDE_VERSION`]).
//! - [`rule_matches`]: an approximation of permission-rule matching for a tool call.

use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::parser::ToolCall;

/// The Claude Code version the [`AskKind`] reasons were read from.
pub const CLAUDE_VERSION: &str = "2.1.334";

/// One line inside a fenced code block of a markdown file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FencedLine {
    /// 1-based line in the file.
    pub line: usize,
    /// The fence's info string, first word, lower-cased (`""` when unlabeled).
    pub lang: String,
    /// Index of the block in the file (0-based).
    pub block: usize,
    /// The line as written.
    pub text: String,
}

/// Every line inside a fenced code block (```` ``` ```` or `~~~`, three or more; a fence
/// closes on a line of the same marker, at least as long, and nothing else).
pub fn fenced_lines(text: &str) -> Vec<FencedLine> {
    let mut out = Vec::new();
    let mut fence: Option<(String, String)> = None;
    let mut block = 0;
    for (i, line) in text.lines().enumerate() {
        let t = line.trim_start();
        let marker: String = t.chars().take_while(|c| *c == '`' || *c == '~').collect();
        if marker.len() >= 3 {
            match &fence {
                None => {
                    let lang = t[marker.len()..]
                        .split(|c: char| c.is_whitespace() || c == '{' || c == ',')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    fence = Some((marker, lang));
                    continue;
                }
                Some((open, _)) if marker.starts_with(open.as_str()) && t.trim() == marker => {
                    fence = None;
                    block += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some((_, lang)) = &fence {
            out.push(FencedLine { line: i + 1, lang: lang.clone(), block, text: line.to_string() });
        }
    }
    out
}

/// Fence labels whose lines are shell commands (unlabeled blocks too).
pub fn is_shell_lang(lang: &str) -> bool {
    matches!(lang, "" | "bash" | "sh" | "zsh" | "shell" | "console" | "shellsession" | "shell-session")
}

/// A command a fenced shell block tells the agent to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockCommand {
    /// 1-based line where the command starts.
    pub line: usize,
    /// The command, continuation lines joined, trailing comment removed.
    pub text: String,
}

/// The commands of each fenced shell block of a markdown file, in order. Skipped: comment
/// lines, heredoc bodies, `console` lines without a `$ ` prompt (output), directory trees.
pub fn shell_blocks(text: &str) -> Vec<Vec<BlockCommand>> {
    let lines = fenced_lines(text);
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let block = lines[i].block;
        let end = lines[i..].iter().position(|l| l.block != block).map_or(lines.len(), |p| i + p);
        let group = &lines[i..end];
        i = end;
        if !is_shell_lang(&group[0].lang) {
            continue;
        }
        let joined: Vec<&str> = group.iter().map(|l| l.text.as_str()).collect();
        if crate::steering::is_layout_tree(&joined.join("\n")) {
            continue;
        }
        out.push(block_commands(group));
    }
    out
}

fn block_commands(group: &[FencedLine]) -> Vec<BlockCommand> {
    let console = matches!(group[0].lang.as_str(), "console" | "shellsession" | "shell-session");
    let mut out = Vec::new();
    let mut heredoc: Option<String> = None;
    let mut pending: Option<BlockCommand> = None;
    for l in group {
        if let Some(delim) = &heredoc {
            if l.text.trim() == delim {
                heredoc = None;
            }
            continue;
        }
        let mut t = l.text.trim();
        if pending.is_none() {
            match t.strip_prefix("$ ") {
                Some(rest) => t = rest.trim_start(),
                None if console => continue,
                None => {}
            }
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
        }
        let code = strip_comment(t);
        let (code, cont) = match code.strip_suffix('\\') {
            Some(c) => (c.trim_end(), true),
            None => (code, false),
        };
        let cmd = match pending.take() {
            Some(mut p) => {
                p.text.push(' ');
                p.text.push_str(code);
                p
            }
            None => BlockCommand { line: l.line, text: code.to_string() },
        };
        if cont {
            pending = Some(cmd);
            continue;
        }
        heredoc = heredoc_delimiter(&cmd.text);
        if !cmd.text.trim().is_empty() {
            out.push(cmd);
        }
    }
    if let Some(p) = pending {
        out.push(p);
    }
    out
}

/// `text` without a trailing `# comment` (a `#` outside quotes, at a word start).
fn strip_comment(text: &str) -> &str {
    let mut q = Quotes::default();
    let mut prev = ' ';
    for (i, c) in text.char_indices() {
        if !q.inside() && c == '#' && prev.is_whitespace() {
            return text[..i].trim_end();
        }
        q.step(c);
        prev = c;
    }
    text
}

/// The delimiter of a heredoc the command opens (`<<EOF`, `<<-'EOF'`, `<< "EOF"`).
fn heredoc_delimiter(cmd: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"(?:^|[^<])<<-?\s*(?:'(\w+)'|"(\w+)"|\\?(\w+))"#).unwrap());
    let c = re.captures(cmd)?;
    c.get(1).or(c.get(2)).or(c.get(3)).map(|m| m.as_str().to_string())
}

/// Quote state while scanning a command left to right.
#[derive(Debug, Default, Clone, Copy)]
struct Quotes {
    single: bool,
    double: bool,
    escape: bool,
}

impl Quotes {
    fn inside(&self) -> bool {
        self.single || self.double || self.escape
    }
    /// Advance over `c`.
    fn step(&mut self, c: char) {
        if self.escape {
            self.escape = false;
        } else if self.single {
            self.single = c != '\'';
        } else if c == '\\' {
            self.escape = true;
        } else if c == '\'' && !self.double {
            self.single = true;
        } else if c == '"' {
            self.double = !self.double;
        }
    }
}

/// The simple commands of `cmd`: split at `;`, `&&`, `||`, `|`, `|&`, `&` and newlines
/// outside quotes, parentheses and backticks. Redirections (`>&2`, `&>`) are not splits.
pub fn simple_commands(cmd: &str) -> Vec<String> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q = Quotes::default();
    let (mut depth, mut backtick) = (0usize, false);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if q.inside() {
            q.step(c);
            cur.push(c);
            i += 1;
            continue;
        }
        let top = depth == 0 && !backtick;
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '`' => backtick = !backtick,
            _ => {}
        }
        let prev = if i > 0 { chars[i - 1] } else { ' ' };
        let next = chars.get(i + 1).copied().unwrap_or(' ');
        let split = top
            && match c {
                ';' | '\n' => true,
                '|' => true,
                '&' => !matches!(prev, '>' | '<') && next != '>',
                _ => false,
            };
        if split {
            if (c == '|' && matches!(next, '|' | '&')) || (c == '&' && next == '&') {
                i += 1;
            }
            push_trimmed(&mut out, &cur);
            cur.clear();
        } else {
            q.step(c);
            cur.push(c);
        }
        i += 1;
    }
    push_trimmed(&mut out, &cur);
    out
}

fn push_trimmed(out: &mut Vec<String>, s: &str) {
    let t = s.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
}

/// The words of a simple command, split at whitespace outside quotes (quotes kept).
pub fn words(simple: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q = Quotes::default();
    for c in simple.chars() {
        if !q.inside() && c.is_whitespace() {
            push_trimmed(&mut out, &cur);
            cur.clear();
            continue;
        }
        q.step(c);
        cur.push(c);
    }
    push_trimmed(&mut out, &cur);
    out
}

/// The variable a word assigns (`NAME=...`, `NAME+=...`).
fn assigned_name(word: &str) -> Option<&str> {
    let eq = word.find('=')?;
    let name = word[..eq].strip_suffix('+').unwrap_or(&word[..eq]);
    let mut cs = name.chars();
    let ok = cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_');
    ok.then_some(name)
}

/// The program a simple command runs: its first word after `NAME=value` prefixes, without
/// a directory (`/bin/rm` gives `rm`).
pub fn program(simple: &str) -> Option<String> {
    let w = words(simple);
    let first = w.iter().find(|w| assigned_name(w).is_none())?;
    Some(first.rsplit('/').next().unwrap_or(first).to_string())
}

/// `(variable, index of the assigning word)` for each assignment in a simple command:
/// `NAME=value` prefixes, and the operands of `export` / `local` / `declare` / `typeset` /
/// `readonly`.
fn assignments(w: &[String]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut k = 0;
    while k < w.len() {
        match assigned_name(&w[k]) {
            Some(n) => out.push((n.to_string(), k)),
            None => break,
        }
        k += 1;
    }
    if w.get(k).is_some_and(|p| matches!(p.as_str(), "export" | "local" | "declare" | "typeset" | "readonly")) {
        for (j, word) in w.iter().enumerate().skip(k + 1) {
            if let Some(n) = assigned_name(word) {
                out.push((n.to_string(), j));
            }
        }
    }
    out
}

/// Whether `text` expands `$name` or `${name...}` (outside single quotes).
pub fn uses_var(text: &str, name: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut q = Quotes::default();
    for i in 0..chars.len() {
        let c = chars[i];
        if c == '$' && !q.single && !q.escape {
            let start = if chars.get(i + 1) == Some(&'{') { i + 2 } else { i + 1 };
            let word: String =
                chars[start.min(chars.len())..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').collect();
            if word == name {
                return true;
            }
        }
        q.step(c);
    }
    false
}

/// Uses a shell variable, assignment prefix or command substitution.
pub fn uses_shell_vars(cmd: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\{?[A-Za-z_]|\$\(|`|(^|[\s;&])[A-Z_][A-Z0-9_]*=").unwrap()).is_match(cmd)
}

/// The output redirect targets of a simple command (`> f`, `>> f`, `2> f`, `&> f`); fd
/// duplications (`2>&1`) and process substitutions are not targets.
fn redirect_targets(simple: &str) -> Vec<String> {
    let chars: Vec<char> = simple.chars().collect();
    let mut out = Vec::new();
    let mut q = Quotes::default();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if q.inside() || c != '>' || (i > 0 && chars[i - 1] == '<') {
            q.step(c);
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if matches!(chars.get(j), Some('>') | Some('|')) {
            j += 1;
        }
        if matches!(chars.get(j), Some('&') | Some('(')) {
            i = j + 1;
            continue;
        }
        while chars.get(j).is_some_and(|c| c.is_whitespace()) {
            j += 1;
        }
        let rest: String = chars[j..].iter().collect();
        if let Some(target) = words(&rest).into_iter().next() {
            let target = target.trim_end_matches([';', ')']).to_string();
            if !target.is_empty() {
                out.push(target);
            }
        }
        i = j;
    }
    out
}

/// A construct Claude Code asks approval for whatever the allow rules say (FACTS.md §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AskKind {
    /// A variable set in the command and then used (`D=/x; python3 "$D"/y.py`).
    AssignedVariable,
    /// Two or more `cd`s in one command.
    MultiCd,
    /// `cd` with a file-writing command (`mkdir`, `touch`, `rm`, `rmdir`, `mv`, `cp`).
    CdCompoundWrite,
    /// `cd` with an output redirect to a file other than `/dev/null`.
    CdCompoundRedirect,
    /// `<(...)` or `>>(...)` / `> >(...)`.
    ProcessSubstitution,
}

impl AskKind {
    /// Claude Code's `bashMissKind` for this construct.
    pub fn code(self) -> &'static str {
        match self {
            AskKind::AssignedVariable => "assigned-variable",
            AskKind::MultiCd => "multi-cd",
            AskKind::CdCompoundWrite => "cd-compound-write",
            AskKind::CdCompoundRedirect => "cd-compound-redirect",
            AskKind::ProcessSubstitution => "process-substitution",
        }
    }

    /// Claude Code's reason text (`decisionReason.reason`).
    pub fn reason(self) -> &'static str {
        match self {
            AskKind::AssignedVariable => "A variable set in this command can't be checked before it runs",
            AskKind::MultiCd => "Multiple directory changes in one command require approval for clarity",
            AskKind::CdCompoundWrite => {
                "Compound command contains cd with write operation - manual approval required to prevent path resolution bypass"
            }
            AskKind::CdCompoundRedirect => {
                "Compound command contains cd with output redirection - manual approval required to prevent path resolution bypass"
            }
            AskKind::ProcessSubstitution => "Process substitution requires manual approval",
        }
    }
}

/// One construct of a command that always asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub kind: AskKind,
    /// What triggers it: the variable, the write command, the redirect target, `<(`.
    pub subject: String,
    /// For a variable set on one line and used only on later ones: those lines.
    pub used_on: Vec<usize>,
}

/// File commands Claude Code's path check classes as `create` or `write`.
const WRITE_COMMANDS: &[&str] = &["mkdir", "touch", "rm", "rmdir", "mv", "cp"];

/// The constructs of `cmd` that always ask, in [`AskKind`] order (one per kind and subject).
pub fn always_asks(cmd: &str) -> Vec<Ask> {
    block_asks(&[BlockCommand { line: 0, text: cmd.to_string() }]).into_iter().map(|(_, a)| a).collect()
}

/// [`always_asks`] for each command of a sequence, as `(line, ask)`. A variable assigned in
/// one command and used only in later ones counts too: separate Bash calls do not share
/// variables, so an agent following the steering runs them as one command.
pub fn block_asks(block: &[BlockCommand]) -> Vec<(usize, Ask)> {
    static PROCSUB: OnceLock<Regex> = OnceLock::new();
    let procsub = PROCSUB.get_or_init(|| Regex::new(r">>\s*>\s*\(|>\s*>\s*\(|<\s*\(").unwrap());
    let parsed: Vec<Vec<Vec<String>>> =
        block.iter().map(|c| simple_commands(&c.text).iter().map(|s| words(s)).collect()).collect();
    let mut out: Vec<(usize, Ask)> = Vec::new();
    let mut push = |line: usize, kind: AskKind, subject: String, used_on: Vec<usize>| {
        if !out.iter().any(|(l, a)| *l == line && a.kind == kind && a.subject == subject) {
            out.push((line, Ask { kind, subject, used_on }));
        }
    };
    for (ci, cmd) in block.iter().enumerate() {
        let simples = &parsed[ci];
        // assigned-variable
        for (si, w) in simples.iter().enumerate() {
            for (name, k) in assignments(w) {
                let same = w[k + 1..].iter().any(|x| uses_var(x, &name))
                    || simples[si + 1..].iter().flatten().any(|x| uses_var(x, &name));
                let later: Vec<usize> =
                    block[ci + 1..].iter().filter(|c| uses_var(&c.text, &name)).map(|c| c.line).collect();
                if same {
                    push(cmd.line, AskKind::AssignedVariable, name, Vec::new());
                } else if !later.is_empty() {
                    push(cmd.line, AskKind::AssignedVariable, name, later);
                }
            }
        }
        let progs: Vec<String> = simples
            .iter()
            .filter_map(|w| w.iter().find(|x| assigned_name(x).is_none()))
            .map(|p| p.rsplit('/').next().unwrap_or(p).to_string())
            .collect();
        let cds = progs.iter().filter(|p| *p == "cd").count();
        if cds >= 2 {
            push(cmd.line, AskKind::MultiCd, format!("{cds}"), Vec::new());
        }
        if cds >= 1 && simples.len() >= 2 {
            for p in progs.iter().filter(|p| WRITE_COMMANDS.contains(&p.as_str())) {
                push(cmd.line, AskKind::CdCompoundWrite, p.clone(), Vec::new());
            }
            for s in simple_commands(&cmd.text) {
                for t in redirect_targets(&s).into_iter().filter(|t| t != "/dev/null") {
                    push(cmd.line, AskKind::CdCompoundRedirect, t, Vec::new());
                }
            }
        }
        if let Some(m) = procsub.find(&cmd.text) {
            push(cmd.line, AskKind::ProcessSubstitution, m.as_str().split_whitespace().collect(), Vec::new());
        }
    }
    out.sort_by_key(|a| (a.0, a.1.kind));
    out
}

/// [`block_asks`] over the commands of every fenced shell block of a markdown file, as one
/// sequence: a variable set in one block and used in a later one counts.
pub fn doc_asks(text: &str) -> Vec<(usize, Ask)> {
    block_asks(&shell_blocks(text).concat())
}

/// Simple wildcard match: `*` matches any run of characters (including `/` and spaces).
pub fn wildcard(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || text.len() < first.len() + last.len() || !text.ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// Whether the spec of a `Bash(spec)` rule matches `cmd`: `prefix:*` is a prefix of the
/// command or of one of its [`simple_commands`]; other specs are `*` wildcards over them.
pub fn bash_spec_matches(spec: &str, cmd: &str) -> bool {
    let mut parts = vec![cmd.trim().to_string()];
    parts.extend(simple_commands(cmd));
    parts.iter().any(|p| match spec.strip_suffix(":*") {
        Some(prefix) => p.starts_with(prefix),
        None => wildcard(spec, p),
    })
}

/// Approximates Claude Code's permission-rule matching: `Tool` matches the tool name (an
/// `mcp__server` rule matches its tools); `Bash(spec)` per [`bash_spec_matches`]; other
/// `Tool(spec)` specs are `*` wildcards over the path (absolute or workspace-relative) or URL.
pub fn rule_matches(rule: &str, call: &ToolCall, workdir: Option<&Path>) -> bool {
    let rule = rule.trim();
    let (name, spec) = match rule.find('(') {
        Some(i) if rule.ends_with(')') => (&rule[..i], Some(&rule[i + 1..rule.len() - 1])),
        _ => (rule, None),
    };
    let name_ok = call.name == name
        || (name.starts_with("mcp__") && name.matches("__").count() == 1 && call.name.starts_with(&format!("{name}__")))
        || (name == "Agent" && call.name == "Task")
        || (name == "Task" && call.name == "Agent");
    if !name_ok {
        return false;
    }
    let Some(spec) = spec.filter(|s| !s.is_empty() && *s != "*") else { return true };
    let param = |k: &str| call.params.get(k).and_then(Value::as_str);
    if call.name == "Bash" {
        return param("command").is_some_and(|cmd| bash_spec_matches(spec, cmd));
    }
    if let Some(domain) = spec.strip_prefix("domain:") {
        return param("url").is_some_and(|u| u.contains(domain));
    }
    let target = call.target().to_string();
    if target.is_empty() {
        return true;
    }
    let spec = spec.replace("**", "*");
    let spec = spec.strip_prefix("//").map(|s| format!("/{s}")).unwrap_or(spec);
    let spec = spec.strip_prefix("./").unwrap_or(&spec).to_string();
    let rel = workdir.and_then(|w| crate::paths::relativize(&target, w));
    wildcard(&spec, &target) || rel.is_some_and(|r| wildcard(&spec, &r))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(cmd: &str) -> Vec<(&'static str, String)> {
        always_asks(cmd).into_iter().map(|a| (a.kind.code(), a.subject)).collect()
    }

    #[test]
    fn splits_simple_commands() {
        assert_eq!(
            simple_commands("a 'x;y' && b \"p|q\" | c; d & e 2>&1 &> f || g $(h; i) `j;k`"),
            ["a 'x;y'", "b \"p|q\"", "c", "d", "e 2>&1 &> f", "g $(h; i) `j;k`"]
        );
        assert_eq!(words("python3 \"$D\"/x.py 'a b'"), ["python3", "\"$D\"/x.py", "'a b'"]);
        assert_eq!(program("FOO=1 /bin/rm -f x").as_deref(), Some("rm"));
    }

    #[test]
    fn assigned_variable() {
        assert_eq!(kinds("SKILL_DIR=/abs/path; python3 \"$SKILL_DIR\"/x.py"), [("assigned-variable", "SKILL_DIR".into())]);
        assert_eq!(kinds("cd /w && D=$(mktemp -d) && cp a \"${D}/b\"")[0], ("assigned-variable", "D".into()));
        assert_eq!(kinds("export S=.claude/skills/x && node $S/run.mjs"), [("assigned-variable", "S".into())]);
        // A placeholder (no assignment), a prefix nobody reads, a single-quoted `$`: not flagged.
        assert!(kinds("python3 \"$SKILL_DIR\"/scripts/x.py --go").is_empty());
        assert!(kinds("FOO=1 make test").is_empty());
        assert!(kinds("A=1; echo '$A'").is_empty());
        // Reading the old value in the assignment itself is not a use of the new one.
        assert!(kinds("export PATH=\"$HOME/bin:$PATH\"").is_empty());
    }

    #[test]
    fn cd_kinds_and_process_substitution() {
        assert_eq!(kinds("cd /tmp && make && cd -"), [("multi-cd", "2".into())]);
        assert_eq!(kinds("mkdir -p out && cd out && rm -f a.db"), [("cd-compound-write", "mkdir".into()), ("cd-compound-write", "rm".into())]);
        assert_eq!(kinds("cd out && ls > list.txt 2>&1"), [("cd-compound-redirect", "list.txt".into())]);
        assert!(kinds("cd out && make 2>/dev/null").is_empty());
        assert!(kinds("cd build && make").is_empty());
        assert!(kinds("rm -f a && mkdir b").is_empty());
        assert_eq!(kinds("diff <(sort a) <(sort b)"), [("process-substitution", "<(".into())]);
        // Claude Code's regex allows a space.
        assert_eq!(kinds("cat < (x)").len(), 1);
        assert!(kinds("echo a > b").is_empty());
    }

    #[test]
    fn shell_blocks_skip_comments_heredocs_output_and_other_languages() {
        let md = "# T\n\n```bash\n# D=1; echo $D\nD=/x  # set it\n$ python3 \"$D\"/a.py \\\n  --flag\ncat > f <<'EOF'\nA=1; echo $A\nEOF\n```\n\n```python\nA=1; print($A)\n```\n\n```console\n$ cd a && cd b\ncd c && cd d\n```\n";
        let blocks = shell_blocks(md);
        assert_eq!(blocks.len(), 2);
        let texts: Vec<(usize, &str)> = blocks[0].iter().map(|c| (c.line, c.text.as_str())).collect();
        assert_eq!(texts, [(5, "D=/x"), (6, "python3 \"$D\"/a.py --flag"), (8, "cat > f <<'EOF'")]);
        let asks = doc_asks(md);
        let got: Vec<(usize, &str, &[usize])> = asks.iter().map(|(l, a)| (*l, a.kind.code(), a.used_on.as_slice())).collect();
        assert_eq!(got, [(5, "assigned-variable", &[6][..]), (18, "multi-cd", &[][..])]);
        // Set in one block, used in a later one.
        let md = "```bash\nSKILL_DIR=/abs/path   # this skill's directory\n```\n\ntext\n\n```bash\npython3 \"$SKILL_DIR\"/x.py\n```\n";
        let asks = doc_asks(md);
        assert_eq!((asks[0].0, asks[0].1.used_on.as_slice()), (2, &[8][..]));
    }

    #[test]
    fn rule_specs() {
        assert!(bash_spec_matches("npm test:*", "cd a && npm test -- -x"));
        assert!(!bash_spec_matches("npm test:*", "echo 'x && npm test'"));
        assert!(bash_spec_matches("git *", "git status"));
    }
}
