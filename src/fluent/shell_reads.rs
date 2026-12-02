//! Files a Bash command line reads with a known reader command.
//!
//! Agents often read files with `cat`, `sed -n '1,80p' f`, `head`, `grep pat f` instead of
//! the Read tool. [`bash_reads`] reads a command line's simple commands ([`Script::parts`]:
//! split on `&&`, `||`, `;`, `|`, `&` and newlines, subshells opened), recognizes these
//! readers and returns their file operands exactly as written:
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

use std::collections::HashMap;

use crate::command::{Script, SubKind};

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
    let script = Script::parse(cmd);
    let mut out = Vec::new();
    // The working directory of each subshell, set when its first command runs.
    let mut cwds: HashMap<usize, Cwd> = HashMap::new();
    for p in &script.parts {
        // `$(...)` and backticks are not parsed; `<(...)` runs like a subshell.
        if p.subs.iter().any(|k| *k != SubKind::Process) {
            continue;
        }
        let words: Vec<(&str, bool)> = p.all_words().map(|w| (w.text.as_str(), w.exact)).collect();
        let inputs: Vec<(&str, bool)> = p
            .redirects
            .iter()
            .filter(|r| r.op == "<")
            .filter_map(|r| r.target.as_ref())
            .map(|t| (t.text.as_str(), t.exact))
            .collect();
        let cwd = cwd_of(p.scope, &script.scopes, &mut cwds);
        simple_command(&words, &inputs, cwd, &mut out);
    }
    out
}

/// The working directory of subshell `scope`: its parent's when first asked.
fn cwd_of<'a>(scope: usize, parents: &[usize], cwds: &'a mut HashMap<usize, Cwd>) -> &'a mut Cwd {
    if !cwds.contains_key(&scope) {
        let parent = parents.get(scope).copied().unwrap_or(0);
        let start = if scope == 0 || parent == scope {
            Cwd::Known(String::new())
        } else {
            cwd_of(parent, parents, cwds).clone()
        };
        cwds.insert(scope, start);
    }
    cwds.get_mut(&scope).expect("inserted")
}

/// Handle one simple command (its words and `<` inputs, `(text, exact)`): record its reads,
/// or apply a `cd`.
fn simple_command(words: &[(&str, bool)], inputs: &[(&str, bool)], cwd: &mut Cwd, out: &mut Vec<String>) {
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
    for &(t, exact) in inputs {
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
        // A comment is not an operand.
        assert_eq!(r("cat a # b.md"), ["a"]);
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
