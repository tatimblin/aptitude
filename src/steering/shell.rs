//! Shell commands as Claude Code's Bash permission checker sees them: one definition shared
//! by `lint` (the `needs-approval` rule: commands steering tells the agent to run) and run
//! evidence (commands the agent ran and was denied).
//!
//! - [`shell_blocks`]: the commands in a markdown file's fenced shell blocks (fences per
//!   [`LineIndex`]; comments, heredoc bodies and `console` output skipped, `\` continuations
//!   joined).
//! - [`simple_commands`]: a command's top-level commands ([`Script::items`]: split at `;`,
//!   `&&`, `||`, `|`, `&` and newlines outside quotes, subshells and groups).
//! - [`always_asks`] / [`block_asks`]: the constructs Claude Code asks approval for whatever
//!   the allow rules say ([`AskKind`]; the reason strings are Claude Code's own, verified in
//!   `tests/fixtures/claude-2.1.332/FACTS.md` §8 against [`CLAUDE_VERSION`]).
//! - [`rule_matches`]: an approximation of permission-rule matching for a tool call.

use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::command::{assigned_name, basename, expands, Script, Simple};
use crate::parser::ToolCall;
use crate::steering::markdown::{LineIndex, SHELL_LANGS};

/// The Claude Code version the [`AskKind`] reasons were read from.
pub const CLAUDE_VERSION: &str = "2.1.334";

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
    let ix = LineIndex::markdown(text);
    let mut out = Vec::new();
    for f in ix.fences.iter().filter(|f| SHELL_LANGS.contains(&f.lang.as_str())) {
        let group: Vec<(usize, &str)> = f.body().map(|l| (l as usize, ix.lines[l as usize - 1].as_str())).collect();
        if group.is_empty() {
            continue;
        }
        let joined: Vec<&str> = group.iter().map(|l| l.1).collect();
        if crate::steering::is_layout_tree(&joined.join("\n")) {
            continue;
        }
        out.push(block_commands(&f.lang, &group));
    }
    out
}

/// The commands of one shell fence's body, `(1-based line, text)` per line.
fn block_commands(lang: &str, group: &[(usize, &str)]) -> Vec<BlockCommand> {
    // A transcript: lines without a `$ ` prompt are output.
    let console = matches!(lang, "console" | "shellsession" | "shell-session" | "terminal");
    let mut out = Vec::new();
    let mut heredoc: Option<String> = None;
    let mut pending: Option<BlockCommand> = None;
    for &(line, text) in group {
        if let Some(delim) = &heredoc {
            if text.trim() == delim {
                heredoc = None;
            }
            continue;
        }
        let mut t = text.trim();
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
        let line_script = Script::parse(t);
        let code = line_script.without_comment();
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
            None => BlockCommand { line, text: code.to_string() },
        };
        if cont {
            pending = Some(cmd);
            continue;
        }
        heredoc = Script::parse(&cmd.text).heredoc_delimiter().map(str::to_string);
        if !cmd.text.trim().is_empty() {
            out.push(cmd);
        }
    }
    if let Some(p) = pending {
        out.push(p);
    }
    out
}

/// The top-level commands of `cmd` ([`Script::items`]): split at `;`, `&&`, `||`, `|`,
/// `|&`, `&` and newlines outside quotes, subshells, groups and substitutions.
/// Redirections (`>&2`, `&>`) are not splits; heredoc bodies and comments are not commands.
pub fn simple_commands(cmd: &str) -> Vec<String> {
    Script::parse(cmd).item_texts().into_iter().map(str::to_string).collect()
}

/// `(variable, index of the assigning word)` for each assignment in a simple command
/// (`words`: its words as written): `NAME=value` prefixes, and the operands of `export` /
/// `local` / `declare` / `typeset` / `readonly`.
fn assignments(w: &[&str]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut k = 0;
    while k < w.len() {
        match assigned_name(w[k]) {
            Some(n) => out.push((n.to_string(), k)),
            None => break,
        }
        k += 1;
    }
    if w.get(k).is_some_and(|p| matches!(*p, "export" | "local" | "declare" | "typeset" | "readonly")) {
        for (j, word) in w.iter().enumerate().skip(k + 1) {
            if let Some(n) = assigned_name(word) {
                out.push((n.to_string(), j));
            }
        }
    }
    out
}

/// Uses a shell variable, assignment prefix or command substitution.
pub fn uses_shell_vars(cmd: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$\{?[A-Za-z_]|\$\(|`|(^|[\s;&])[A-Z_][A-Z0-9_]*=").unwrap()).is_match(cmd)
}

/// The output redirect targets of a simple command, as written (`> f`, `>> f`, `2> f`,
/// `&> f`); fd duplications (`2>&1`) and process substitutions are not targets.
fn redirect_targets<'a>(script: &'a Script, simple: &Simple) -> Vec<&'a str> {
    simple
        .redirects
        .iter()
        .filter(|r| r.is_output())
        .filter_map(|r| r.target.as_ref())
        .map(|t| script.text(&t.span))
        .filter(|t| !t.starts_with(['<', '>']))
        .collect()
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
    let parsed: Vec<Script> = block.iter().map(|c| Script::parse(&c.text)).collect();
    let mut out: Vec<(usize, Ask)> = Vec::new();
    let mut push = |line: usize, kind: AskKind, subject: String, used_on: Vec<usize>| {
        if !out.iter().any(|(l, a)| *l == line && a.kind == kind && a.subject == subject) {
            out.push((line, Ask { kind, subject, used_on }));
        }
    };
    for (ci, cmd) in block.iter().enumerate() {
        let script = &parsed[ci];
        // The commands it runs; those inside a substitution are part of their word.
        let simples: Vec<&Simple> = script.parts.iter().filter(|p| !p.in_sub()).collect();
        // assigned-variable
        for (si, s) in simples.iter().enumerate() {
            let w: Vec<&crate::command::Word> = s.all_words().collect();
            let raw: Vec<&str> = w.iter().map(|x| script.text(&x.span)).collect();
            for (name, k) in assignments(&raw) {
                let same = expands(&script.src()[w[k].span.end..s.span.end], &name)
                    || simples[si + 1..].iter().any(|x| expands(&x.text, &name));
                let later: Vec<usize> =
                    block[ci + 1..].iter().filter(|c| expands(&c.text, &name)).map(|c| c.line).collect();
                if same {
                    push(cmd.line, AskKind::AssignedVariable, name, Vec::new());
                } else if !later.is_empty() {
                    push(cmd.line, AskKind::AssignedVariable, name, later);
                }
            }
        }
        let progs: Vec<&str> =
            simples.iter().filter_map(|s| s.words.first()).map(|w| basename(script.text(&w.span))).collect();
        let cds = progs.iter().filter(|p| **p == "cd").count();
        if cds >= 2 {
            push(cmd.line, AskKind::MultiCd, format!("{cds}"), Vec::new());
        }
        if cds >= 1 && simples.len() >= 2 {
            for p in progs.iter().filter(|p| WRITE_COMMANDS.contains(p)) {
                push(cmd.line, AskKind::CdCompoundWrite, p.to_string(), Vec::new());
            }
            for s in &simples {
                for t in redirect_targets(script, s).into_iter().filter(|t| *t != "/dev/null") {
                    push(cmd.line, AskKind::CdCompoundRedirect, t.to_string(), Vec::new());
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
    fn terminal_fences_are_transcripts_and_info_strings_stop_at_braces() {
        // `terminal` is shell (prescription always had it): `$ ` lines run, the rest is output.
        let asks = doc_asks("```terminal\n$ cd a && cd b\ncd c && cd d\n```\n");
        assert_eq!(asks.iter().map(|(l, a)| (*l, a.kind.code())).collect::<Vec<_>>(), [(2, "multi-cd")]);
        let blocks = shell_blocks("```bash{1}\nmake\n```\n\n```\n```\n");
        assert_eq!(blocks.len(), 1, "an empty fence holds no block");
        assert_eq!((blocks[0][0].line, blocks[0][0].text.as_str()), (2, "make"));
    }

    #[test]
    fn rule_specs() {
        assert!(bash_spec_matches("npm test:*", "cd a && npm test -- -x"));
        assert!(!bash_spec_matches("npm test:*", "echo 'x && npm test'"));
        assert!(bash_spec_matches("git *", "git status"));
    }
}
