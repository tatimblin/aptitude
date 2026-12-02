//! Files a Bash command line reads with a known reader command.
//!
//! Agents often read files with `cat`, `sed -n '1,80p' f`, `head`, `grep pat f` instead of
//! the Read tool. [`bash_reads`] splits a command line into simple commands (on `&&`, `||`,
//! `;`, `|`, `&`, newlines and parentheses), recognizes these readers and returns their
//! file operands exactly as written:
//!
//! `cat`, `head`, `tail`, `less`, `more`, `bat`, `sed`, `awk`, `grep` (`egrep`, `fgrep`), `rg`.
//!
//! It is deliberately literal:
//! - Flags are skipped, including the values of flags that take one (`head -n 5`,
//!   `grep -A 3`, `rg -g '*.rs'`, `awk -F:`). The script of `sed` / `awk` and the pattern of
//!   `grep` / `rg` are not operands; files given with `-f` (a script or pattern file) are.
//! - Operands with shell expansion (`$`, backticks, `~`, glob characters) are skipped: they
//!   are not exact paths, and nothing is expanded or guessed.
//! - A directory operand (`grep -r pat dir/`) is returned as is; the files under it are not.
//! - Heredoc bodies are skipped, `<` redirections of a reader count, output redirections
//!   do not, and command substitutions are not parsed.
//! - `cd <dir>` earlier on the line is applied to later relative operands (lexically);
//!   after a `cd` to a non-literal target, relative operands are dropped.

/// A token of a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    /// A word with quotes removed. `exact` is false if it contains unquoted shell expansion
    /// (`$`, backtick, glob characters, a leading `~`).
    Word { text: String, exact: bool },
    /// A command separator: `;`, `&&`, `||`, `|`, `&`, newline.
    Sep,
    /// `(` or `)`.
    Open,
    Close,
    /// A redirection operator (`<`, `>`, `>>`, `>&`, `<<<`...). Heredocs (`<<`) are consumed
    /// by the tokenizer and never appear.
    Redirect(String),
}

/// Split `cmd` into tokens, dropping heredoc bodies.
fn tokenize(cmd: &str) -> Vec<Tok> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut word = String::new();
    let mut in_word = false;
    let mut exact = true;
    let mut heredocs: Vec<(String, bool)> = Vec::new(); // (delimiter, strip tabs)
    let mut want_heredoc_delim: Option<bool> = None;

    macro_rules! flush {
        () => {
            if in_word {
                let text = std::mem::take(&mut word);
                if let Some(strip) = want_heredoc_delim.take() {
                    heredocs.push((text, strip));
                } else {
                    out.push(Tok::Word { text, exact });
                }
                in_word = false;
                exact = true;
            }
        };
    }

    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() && "\"\\$`".contains(chars[i + 1]) {
                        i += 1;
                    } else if chars[i] == '$' || chars[i] == '`' {
                        exact = false;
                    }
                    word.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '\\' => {
                in_word = true;
                if i + 1 < chars.len() && chars[i + 1] != '\n' {
                    word.push(chars[i + 1]);
                }
                i += 2;
            }
            ' ' | '\t' => {
                flush!();
                i += 1;
            }
            '\n' => {
                flush!();
                out.push(Tok::Sep);
                i += 1;
                // Skip the bodies of heredocs opened on the line just ended.
                for (delim, strip) in std::mem::take(&mut heredocs) {
                    loop {
                        let start = i;
                        while i < chars.len() && chars[i] != '\n' {
                            i += 1;
                        }
                        let line: String = chars[start..i].iter().collect();
                        i += 1; // the newline
                        let line = if strip { line.trim_start_matches('\t') } else { line.as_str() };
                        if line == delim || i >= chars.len() {
                            break;
                        }
                    }
                }
            }
            ';' | '|' | '&' => {
                // `&>` and `&>>` redirect output.
                if c == '&' && chars.get(i + 1) == Some(&'>') {
                    flush!();
                    let mut j = i + 2;
                    if chars.get(j) == Some(&'>') {
                        j += 1;
                    }
                    out.push(Tok::Redirect(">".into()));
                    i = j;
                    continue;
                }
                flush!();
                out.push(Tok::Sep);
                i += 1;
                if i < chars.len() && (chars[i] == c || (c == ';' && chars[i] == '&')) {
                    i += 1;
                }
            }
            '(' | ')' => {
                // `$(` starts a command substitution: keep it inside the word.
                if c == '(' && in_word && word.ends_with('$') {
                    exact = false;
                    let mut depth = 1;
                    word.push('(');
                    i += 1;
                    while i < chars.len() && depth > 0 {
                        match chars[i] {
                            '(' => depth += 1,
                            ')' => depth -= 1,
                            _ => {}
                        }
                        word.push(chars[i]);
                        i += 1;
                    }
                    continue;
                }
                flush!();
                out.push(if c == '(' { Tok::Open } else { Tok::Close });
                i += 1;
            }
            '<' | '>' => {
                // A word of digits right before is a file descriptor (`2>`).
                if in_word && !word.is_empty() && word.chars().all(|d| d.is_ascii_digit()) {
                    word.clear();
                    in_word = false;
                }
                flush!();
                let mut op = String::from(c);
                i += 1;
                while i < chars.len() && (chars[i] == '<' || chars[i] == '>' || chars[i] == '&' || chars[i] == '-') {
                    // `<<-` strips tabs; `>&` / `<&` duplicate a descriptor.
                    if chars[i] == '-' && op != "<<" {
                        break;
                    }
                    op.push(chars[i]);
                    i += 1;
                }
                match op.as_str() {
                    "<<" => want_heredoc_delim = Some(false),
                    "<<-" => want_heredoc_delim = Some(true),
                    _ => out.push(Tok::Redirect(op)),
                }
            }
            '$' | '`' | '*' | '?' | '[' => {
                in_word = true;
                exact = false;
                word.push(c);
                i += 1;
            }
            '~' if !in_word => {
                in_word = true;
                exact = false;
                word.push(c);
                i += 1;
            }
            '{' if !in_word => {
                // Brace expansion (`{a,b}`) is not exact; a lone `{` is a group keyword.
                in_word = true;
                word.push(c);
                if chars.get(i + 1).is_some_and(|n| !n.is_whitespace()) {
                    exact = false;
                }
                i += 1;
            }
            _ => {
                in_word = true;
                word.push(c);
                i += 1;
            }
        }
    }
    if in_word && want_heredoc_delim.is_none() {
        out.push(Tok::Word { text: word, exact });
    }
    out
}

/// How a reader command treats its arguments.
struct Reader {
    /// Short flags that take a value (`-n 5` or `-n5`).
    short_value: &'static str,
    /// Long flags that take a value when written without `=`.
    long_value: &'static [&'static str],
    /// The first operand is a script / pattern, unless given with `-e` / `-f`.
    first_is_script: bool,
    /// Short flags whose value is a script / pattern (so there is no script operand).
    script_flags: &'static str,
    /// Short flags whose value is a file that is read (`sed -f`, `grep -f`).
    file_flags: &'static str,
    /// Long forms of `script_flags` and `file_flags`.
    long_script: &'static [&'static str],
    long_file: &'static [&'static str],
    /// `awk`: operands like `var=value` are assignments.
    assignments: bool,
    /// BSD `sed -i ''`: an empty argument after `-i` is its suffix.
    sed_inplace: bool,
    /// `less` / `more`: `+cmd` arguments are commands.
    plus_opts: bool,
}

const PLAIN: Reader = Reader {
    short_value: "",
    long_value: &[],
    first_is_script: false,
    script_flags: "",
    file_flags: "",
    long_script: &[],
    long_file: &[],
    assignments: false,
    sed_inplace: false,
    plus_opts: false,
};

fn reader(name: &str) -> Option<Reader> {
    Some(match name {
        "cat" => PLAIN,
        "more" => Reader { plus_opts: true, ..PLAIN },
        "head" | "tail" => Reader {
            short_value: "nc",
            long_value: &["--lines", "--bytes", "--pid", "--sleep-interval", "--max-unchanged-stats"],
            ..PLAIN
        },
        "less" => Reader {
            short_value: "bhjoOpPtTxyz#",
            long_value: &["--pattern", "--tag", "--log-file", "--LOG-FILE", "--tabs", "--prompt"],
            plus_opts: true,
            ..PLAIN
        },
        "bat" | "batcat" => Reader {
            short_value: "lHmr",
            long_value: &[
                "--language", "--highlight-line", "--file-name", "--map-syntax", "--line-range",
                "--style", "--theme", "--tabs", "--wrap", "--terminal-width", "--color",
                "--decorations", "--paging", "--pager", "--italic-text",
            ],
            ..PLAIN
        },
        "sed" | "gsed" => Reader {
            short_value: "l",
            long_value: &["--line-length"],
            first_is_script: true,
            script_flags: "e",
            file_flags: "f",
            long_script: &["--expression"],
            long_file: &["--file"],
            sed_inplace: true,
            ..PLAIN
        },
        "awk" | "gawk" | "mawk" | "nawk" => Reader {
            short_value: "Fv",
            long_value: &["--field-separator", "--assign"],
            first_is_script: true,
            file_flags: "f",
            long_file: &["--file"],
            assignments: true,
            ..PLAIN
        },
        "grep" | "egrep" | "fgrep" | "ggrep" => Reader {
            short_value: "mABCdD",
            long_value: &[
                "--max-count", "--after-context", "--before-context", "--context", "--include",
                "--exclude", "--exclude-dir", "--exclude-from", "--label", "--binary-files",
                "--devices", "--directories", "--group-separator",
            ],
            first_is_script: true,
            script_flags: "e",
            file_flags: "f",
            long_script: &["--regexp"],
            long_file: &["--file"],
            ..PLAIN
        },
        "rg" => Reader {
            short_value: "gtTmABCMjrdE",
            long_value: &[
                "--glob", "--iglob", "--type", "--type-not", "--type-add", "--type-clear",
                "--max-count", "--after-context", "--before-context", "--context",
                "--max-columns", "--threads", "--replace", "--max-depth", "--encoding", "--pre",
                "--pre-glob", "--sort", "--sortr", "--color", "--colors", "--path-separator",
                "--max-filesize", "--context-separator", "--field-match-separator",
                "--field-context-separator", "--engine", "--dfa-size-limit", "--regex-size-limit",
                "--ignore-file",
            ],
            first_is_script: true,
            script_flags: "e",
            file_flags: "f",
            long_script: &["--regexp"],
            long_file: &["--file"],
            ..PLAIN
        },
        _ => return None,
    })
}

/// Words that may precede the command name without being it.
const PREFIXES: &[&str] = &[
    "command", "builtin", "exec", "time", "nohup", "nice", "if", "then", "else", "elif", "do",
    "while", "until", "!", "{",
];

/// The working directory relative operands resolve against.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cwd {
    /// The command's starting directory joined with this (lexical) path; empty = itself.
    Known(String),
    /// After a `cd` to a non-literal target.
    Unknown,
}

/// The files `cmd` reads with a known reader, as written (joined onto any earlier `cd`).
pub fn bash_reads(cmd: &str) -> Vec<String> {
    let toks = tokenize(cmd);
    let mut out = Vec::new();
    let mut cwd_stack = vec![Cwd::Known(String::new())];
    let mut i = 0;
    while i < toks.len() {
        match &toks[i] {
            Tok::Sep => {
                i += 1;
                continue;
            }
            Tok::Open => {
                let top = cwd_stack.last().cloned().unwrap_or(Cwd::Known(String::new()));
                cwd_stack.push(top);
                i += 1;
                continue;
            }
            Tok::Close => {
                if cwd_stack.len() > 1 {
                    cwd_stack.pop();
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        // One simple command: tokens up to the next separator or parenthesis.
        let start = i;
        while i < toks.len() && !matches!(toks[i], Tok::Sep | Tok::Open | Tok::Close) {
            i += 1;
        }
        let cwd = cwd_stack.last_mut().expect("never empty");
        simple_command(&toks[start..i], cwd, &mut out);
    }
    out
}

/// Handle one simple command: record its reads, or apply a `cd`.
fn simple_command(toks: &[Tok], cwd: &mut Cwd, out: &mut Vec<String>) {
    // Split words from redirections.
    let mut words: Vec<(&str, bool)> = Vec::new();
    let mut inputs: Vec<(&str, bool)> = Vec::new();
    let mut k = 0;
    while k < toks.len() {
        match &toks[k] {
            Tok::Word { text, exact } => words.push((text, *exact)),
            Tok::Redirect(op) => {
                if let Some(Tok::Word { text, exact }) = toks.get(k + 1) {
                    if op == "<" {
                        inputs.push((text, *exact));
                    }
                    k += 1;
                }
            }
            _ => {}
        }
        k += 1;
    }

    // Skip env assignments and prefix words.
    let mut w = 0;
    while w < words.len() {
        let (t, _) = words[w];
        let is_assign = t.find('=').is_some_and(|eq| {
            eq > 0 && t[..eq].chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        if is_assign || PREFIXES.contains(&t) {
            w += 1;
        } else {
            break;
        }
    }
    let Some(&(name, name_exact)) = words.get(w) else { return };
    if !name_exact {
        return;
    }
    let args = &words[w + 1..];
    let base = name.rsplit('/').next().unwrap_or(name);

    if base == "cd" {
        let target = args.iter().find(|(t, _)| !t.starts_with('-') || *t == "-");
        *cwd = match (target, &*cwd) {
            (Some(&(t, true)), _) if t != "-" && t.starts_with('/') => Cwd::Known(t.to_string()),
            (Some(&(t, true)), Cwd::Known(c)) if t != "-" => Cwd::Known(join(c, t)),
            _ => Cwd::Unknown,
        };
        return;
    }

    let Some(r) = reader(base) else { return };
    let mut push = |t: &str, exact: bool| {
        if !exact || t.is_empty() || t == "-" {
            return;
        }
        if t.starts_with('/') {
            out.push(t.to_string());
        } else if let Cwd::Known(c) = &*cwd {
            out.push(join(c, t));
        }
    };

    let mut operands: Vec<(&str, bool)> = Vec::new();
    let mut have_script = false;
    let mut j = 0;
    let mut opts_done = false;
    while j < args.len() {
        let (t, exact) = args[j];
        j += 1;
        if opts_done || t == "-" || !t.starts_with('-') {
            // `less +G file`: a `+` argument is a command, not a file.
            if !(r.plus_opts && t.starts_with('+') && !opts_done) {
                operands.push((t, exact));
            }
            continue;
        }
        // `head -20`: a count, not a flag.
        if r.short_value.contains('n') && t[1..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if t == "--" {
            opts_done = true;
            continue;
        }
        if let Some(long) = t.strip_prefix("--") {
            let (flag, inline) = match long.find('=') {
                Some(eq) => (&t[..eq + 2], Some(&long[eq + 1..])),
                None => (t, None),
            };
            let is_script = r.long_script.contains(&flag);
            let is_file = r.long_file.contains(&flag);
            let takes = is_script || is_file || r.long_value.contains(&flag);
            let value = match inline {
                Some(v) => Some((v, exact)),
                None if takes => {
                    j += 1;
                    args.get(j - 1).copied()
                }
                None => None,
            };
            have_script |= is_script || is_file;
            if is_file {
                if let Some((v, e)) = value {
                    push(v, e);
                }
            }
            continue;
        }
        // A cluster of short flags: `-rn`, `-A3`, `-n 5`, `-F:`.
        let letters: Vec<char> = t[1..].chars().collect();
        for (pos, ch) in letters.iter().enumerate() {
            let is_script = r.script_flags.contains(*ch);
            let is_file = r.file_flags.contains(*ch);
            if is_script || is_file || r.short_value.contains(*ch) {
                let rest: String = letters[pos + 1..].iter().collect();
                let value = if !rest.is_empty() {
                    Some((rest, exact))
                } else {
                    j += 1;
                    args.get(j - 1).map(|(v, e)| (v.to_string(), *e))
                };
                have_script |= is_script || is_file;
                if is_file {
                    if let Some((v, e)) = &value {
                        push(v, *e);
                    }
                }
                break;
            }
            if r.sed_inplace && *ch == 'i' && pos + 1 == letters.len() {
                // BSD `sed -i ''`: the empty suffix argument is not a file.
                if args.get(j).is_some_and(|(v, _)| v.is_empty()) {
                    j += 1;
                }
            }
        }
    }

    let mut operands = operands.into_iter();
    if r.first_is_script && !have_script {
        operands.next();
    }
    for (t, exact) in operands {
        if r.assignments && t.find('=').is_some_and(|eq| eq > 0 && !t[..eq].contains('/')) {
            continue;
        }
        push(t, exact);
    }
    for (t, exact) in inputs {
        push(t, exact);
    }
}

/// `base` joined with relative `rel`, lexically normalized.
fn join(base: &str, rel: &str) -> String {
    let joined = if base.is_empty() { rel.to_string() } else { format!("{}/{}", base.trim_end_matches('/'), rel) };
    let n = crate::paths::normalize_lexical(&joined);
    if joined.ends_with('/') && !n.ends_with('/') && n != "." {
        format!("{n}/")
    } else {
        n
    }
}

#[cfg(test)]
mod tests {
    use super::bash_reads;

    fn r(cmd: &str) -> Vec<String> {
        bash_reads(cmd)
    }

    #[test]
    fn cat_head_tail_less_more_bat() {
        assert_eq!(r("cat README.md"), ["README.md"]);
        assert_eq!(r("cat -n a.txt b.txt"), ["a.txt", "b.txt"]);
        assert_eq!(r("head -n 20 src/main.rs"), ["src/main.rs"]);
        assert_eq!(r("head -20 src/main.rs"), ["src/main.rs"]);
        assert_eq!(r("head -n20 x"), ["x"]);
        assert_eq!(r("tail -f -n 5 log.txt"), ["log.txt"]);
        assert_eq!(r("tail --lines 5 log.txt"), ["log.txt"]);
        assert_eq!(r("tail --lines=5 log.txt"), ["log.txt"]);
        assert_eq!(r("less +G notes.md"), ["notes.md"]);
        assert_eq!(r("more a"), ["a"]);
        assert_eq!(r("bat -l rust --style plain src/lib.rs"), ["src/lib.rs"]);
        assert_eq!(r("bat --line-range=1:40 a.rs"), ["a.rs"]);
        assert_eq!(r("/bin/cat /etc/hosts"), ["/etc/hosts"]);
        assert_eq!(r("cat -- -weird"), ["-weird"]);
    }

    #[test]
    fn sed_and_awk_skip_the_script() {
        assert_eq!(r("sed -n '1,80p' src/lib.rs"), ["src/lib.rs"]);
        assert_eq!(r("sed -n 1,80p FILE"), ["FILE"]);
        assert_eq!(r("sed -e 's/a/b/' -e 's/c/d/' x y"), ["x", "y"]);
        assert_eq!(r("sed -f script.sed data.txt"), ["script.sed", "data.txt"]);
        assert_eq!(r("sed -i '' 's/a/b/' conf.ini"), ["conf.ini"]);
        assert_eq!(r("sed -E 's/(a|b)/c/' in.txt"), ["in.txt"]);
        assert_eq!(r("awk '{print $1}' data.csv"), ["data.csv"]);
        assert_eq!(r("awk -F: -v n=1 '{print $n}' /etc/passwd"), ["/etc/passwd"]);
        assert_eq!(r("awk -F , '{print}' a.csv"), ["a.csv"]);
        assert_eq!(r("awk -f prog.awk n=3 data"), ["prog.awk", "data"]);
    }

    #[test]
    fn grep_and_rg_skip_the_pattern() {
        assert_eq!(r("grep TODO src/main.rs"), ["src/main.rs"]);
        assert_eq!(r("grep -n 'a|b' x.txt y.txt"), ["x.txt", "y.txt"]);
        assert_eq!(r("grep -A 3 -B2 foo f"), ["f"]);
        assert_eq!(r("grep -e foo -e bar f"), ["f"]);
        assert_eq!(r("grep -f pats.txt f"), ["pats.txt", "f"]);
        assert_eq!(r("grep --include=*.rs -rn foo src/"), ["src/"]);
        assert_eq!(r("grep -r pat dir/"), ["dir/"]);
        assert!(r("grep pat").is_empty());
        assert_eq!(r("rg -n foo src/lib.rs"), ["src/lib.rs"]);
        assert_eq!(r("rg -g '*.md' -t rust foo docs"), ["docs"]);
        assert_eq!(r("rg --glob '*.md' foo docs"), ["docs"]);
        assert_eq!(r("rg -e foo -- a b"), ["a", "b"]);
        assert_eq!(r("egrep 'x+' f"), ["f"]);
    }

    #[test]
    fn splits_on_operators_and_pipes() {
        assert_eq!(r("cat a && cat b; head c || tail d"), ["a", "b", "c", "d"]);
        assert_eq!(r("cat a | grep foo | head -5"), ["a"]);
        assert_eq!(r("cat a & cat b"), ["a", "b"]);
        assert_eq!(r("cat a\ncat b"), ["a", "b"]);
        assert_eq!(r("(cat a; cat b)"), ["a", "b"]);
        assert_eq!(r("FOO=1 LC_ALL=C cat a"), ["a"]);
        assert_eq!(r("if true; then cat a; fi"), ["a"]);
        assert_eq!(r("wc -l < counts.txt"), Vec::<String>::new());
        assert_eq!(r("cat < in.txt"), ["in.txt"]);
        assert_eq!(r("cat a > out.txt 2>&1"), ["a"]);
        assert_eq!(r("cat a 2>/dev/null"), ["a"]);
        assert_eq!(r("cat a &> log"), ["a"]);
    }

    #[test]
    fn cd_applies_to_later_relative_operands() {
        assert_eq!(r("cd src && cat main.rs"), ["src/main.rs"]);
        assert_eq!(r("cd src && cat ../README.md"), ["README.md"]);
        assert_eq!(r("cd /abs && cat x"), ["/abs/x"]);
        assert_eq!(r("(cd sub && cat x); cat y"), ["sub/x", "y"]);
        assert_eq!(r("cd $DIR && cat x /abs/y"), ["/abs/y"]);
    }

    #[test]
    fn does_not_over_match() {
        assert!(r("echo cat x").is_empty());
        assert!(r("echo 'cat x'").is_empty());
        assert!(r("printf '%s' head").is_empty());
        assert!(r("git log -- cat").is_empty());
        assert!(r("ls src").is_empty());
        assert!(r("cat").is_empty());
        assert!(r("cat -").is_empty());
        // Not exact: expansions and globs.
        assert!(r("cat $FILE").is_empty());
        assert!(r("cat \"$FILE\"").is_empty());
        assert!(r("cat src/*.rs").is_empty());
        assert!(r("cat ~/notes").is_empty());
        assert!(r("cat {a,b}.txt").is_empty());
        assert!(r("cat $(ls)").is_empty());
        assert!(r("echo $(cat secret)").is_empty());
        // A reader word inside quotes is not a command.
        assert!(r("grep 'cat x; head y' z").contains(&"z".to_string()));
        assert_eq!(r("grep 'cat x; head y' z"), ["z"]);
    }

    #[test]
    fn heredoc_bodies_are_not_commands() {
        let cmd = "cat <<EOF > out.txt\ncat secret.txt\nhead -5 x\nEOF\ncat after.txt";
        assert_eq!(r(cmd), ["after.txt"]);
        let quoted = "cat <<'END'\n$(cat y)\nEND";
        assert!(r(quoted).is_empty());
        let tabs = "cat <<-EOF\n\tcat z\n\tEOF\ncat w";
        assert_eq!(r(tabs), ["w"]);
        assert!(r("cat <<< 'here string'").is_empty());
    }

    #[test]
    fn quoted_paths_keep_spaces() {
        assert_eq!(r("cat 'my file.txt' \"other file\""), ["my file.txt", "other file"]);
        assert_eq!(r("cat my\\ file.txt"), ["my file.txt"]);
    }
}
