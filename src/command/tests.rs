use super::*;
use proptest::prelude::*;

fn parts(cmd: &str) -> Vec<String> {
    Script::parse(cmd).parts.into_iter().map(|p| p.text).collect()
}

fn items(cmd: &str) -> Vec<String> {
    Script::parse(cmd).item_texts().into_iter().map(str::to_string).collect()
}

fn argv(cmd: &str) -> Vec<Vec<String>> {
    Script::parse(cmd).parts.iter().map(|p| p.all_words().map(|w| w.text.clone()).collect()).collect()
}

#[test]
fn splits_at_operators_outside_quotes() {
    assert_eq!(
        items("a 'x;y' && b \"p|q\" | c; d & e 2>&1 &> f || g $(h; i) `j;k`"),
        ["a 'x;y'", "b \"p|q\"", "c", "d", "e 2>&1 &> f", "g $(h; i) `j;k`"]
    );
    assert_eq!(items("a |& b ;; c"), ["a", "b", "c"]);
    assert_eq!(items("(cd a && make) | tee log"), ["(cd a && make)", "tee log"]);
    assert_eq!(items("{ a; b; } > out"), ["{ a; b; } > out"]);
    // A `(` opens a subshell only where a command starts; elsewhere it is text.
    assert_eq!(parts("see (below) && f() x"), ["see (below)", "f() x"]);
    assert_eq!(parts("if (a) then (b; c) fi"), ["if", "a", "then", "b", "c", "fi"]);
    // A comment is not a redirect target.
    assert_eq!(parts("a <x <in.txt  # out"), ["a <x <in.txt"]);
}

#[test]
fn placeholders_trailing_backslashes_and_backticks() {
    // A docs placeholder is a word, not two redirections.
    assert_eq!(argv("aptitude analyze <test.yaml> <session.jsonl> [--x <ref>]"), [["aptitude", "analyze", "<test.yaml>", "<session.jsonl>", "[--x", "<ref>]"]]);
    assert!(!Script::parse("cat <file>").parts[0].words[1].exact);
    assert_eq!(Script::parse("sort <in >out").parts[0].redirects.len(), 2);
    // A line ending in `\` continues; the `\` is no word.
    assert_eq!(argv("python3 x.py \\"), [["python3", "x.py"]]);
    let s = Script::parse("a `b $(c)` $(d)");
    let t: Vec<(&str, bool)> = s.parts.iter().map(|p| (p.text.as_str(), p.in_backticks())).collect();
    assert_eq!(t, [("a `b $(c)` $(d)", false), ("b $(c)", true), ("c", true), ("d", false)]);
}

#[test]
fn opens_subshells_groups_and_substitutions() {
    assert_eq!(parts("D=$(mktemp -d) && (cd a && make)"), ["D=$(mktemp -d)", "mktemp -d", "cd a", "make"]);
    assert_eq!(parts("{ a; b; }"), ["a", "b"]);
    assert_eq!(parts("echo `date` <(sort x)"), ["echo `date` <(sort x)", "date", "sort x"]);
    assert_eq!(parts("x=\"$(git rev-parse HEAD)\""), ["x=\"$(git rev-parse HEAD)\"", "git rev-parse HEAD"]);
    let s = Script::parse("(a; $(b))");
    let d: Vec<(usize, bool)> = s.parts.iter().map(|p| (p.depth, p.in_sub())).collect();
    assert_eq!(d, [(1, false), (1, false), (2, true)]);
    // Subshells (and substitution bodies) are scopes; groups are not.
    let s = Script::parse("a; (b; (c)); { d; }; (e) $(f) `g` <(h)");
    let sc: Vec<(&str, usize, Vec<SubKind>)> = s.parts.iter().map(|p| (p.text.as_str(), p.scope, p.subs.clone())).collect();
    use SubKind::*;
    assert_eq!(
        sc,
        [
            ("a", 0, vec![]),
            ("b", 1, vec![]),
            ("c", 2, vec![]),
            ("d", 0, vec![]),
            ("e", 3, vec![]),
            ("$(f) `g` <(h)", 0, vec![]),
            ("f", 4, vec![Dollar]),
            ("g", 5, vec![Backtick]),
            ("h", 6, vec![Process]),
        ]
    );
    assert_eq!(s.scopes, [0, 0, 1, 0, 0, 0, 0]);
}

#[test]
fn heredoc_bodies_are_data() {
    let s = Script::parse("cat > f <<'EOF'\nmake deploy\nEOF\nmake check");
    assert_eq!(s.parts.iter().map(|p| p.text.as_str()).collect::<Vec<_>>(), ["cat > f <<'EOF'", "make check"]);
    assert_eq!(s.heredocs.len(), 1);
    assert_eq!((s.heredocs[0].delim.as_str(), s.text(&s.heredocs[0].body)), ("EOF", "make deploy\n"));
    assert_eq!(parts("cat <<-EOF\n\tcat z\n\tEOF\ncat w"), ["cat <<-EOF", "cat w"]);
    assert_eq!(parts("a <<< \"$x\"\nb"), ["a <<< \"$x\"", "b"], "a here-string has no body");
    assert_eq!(Script::parse("cat <<\\END").heredoc_delimiter(), Some("END"));
    assert_eq!(Script::parse("cat << \"E1\" | x").heredoc_delimiter(), Some("E1"));
    assert_eq!(Script::parse("echo '<<EOF'").heredoc_delimiter(), None);
}

#[test]
fn words_unquote_and_know_when_they_are_exact() {
    assert_eq!(argv("FOO=1 node \"$D\"/x.mjs --a 'b c' my\\ f"), [["FOO=1", "node", "$D/x.mjs", "--a", "b c", "my f"]]);
    let s = Script::parse("cat a $X \"$Y\" '$Z' src/*.rs ~/n {a,b} { x\\\n  y");
    let exact: Vec<(&str, bool)> = s.parts[0].words.iter().map(|w| (w.text.as_str(), w.exact)).collect();
    assert_eq!(
        exact,
        [("cat", true), ("a", true), ("$X", false), ("$Y", false), ("$Z", true), ("src/*.rs", false), ("~/n", false), ("{a,b}", false), ("{", true), ("x", true), ("y", true)]
    );
    assert_eq!(parts("python3 x.py add \\\n  --at 1"), ["python3 x.py add    --at 1"]);
    assert_eq!(argv("a # b; c\nd"), [vec!["a"], vec!["d"]]);
    assert_eq!(argv("A=(x y) B+=1 cmd C=2"), [["A=(x y)", "B+=1", "cmd", "C=2"]]);
    let p = &Script::parse("A=(x y) B+=1 cmd C=2").parts[0];
    assert_eq!((p.assigns.len(), p.program()), (2, Some("cmd")));
}

#[test]
fn programs_comments_and_expansions() {
    let s = Script::parse("FOO=1 /bin/rm -f x");
    assert_eq!(s.parts[0].program(), Some("rm"));
    let s = Script::parse("python3 \"$D\"/x.py 'a b'");
    let raw: Vec<&str> = s.parts[0].words.iter().map(|w| s.text(&w.span)).collect();
    assert_eq!(raw, ["python3", "\"$D\"/x.py", "'a b'"]);
    assert_eq!(Script::parse("D=/x  # set 'it'").without_comment(), "D=/x");
    assert_eq!(Script::parse("echo '#x' a#b $#").without_comment(), "echo '#x' a#b $#");
    assert!(expands("cp a \"${D}/b\"", "D") && expands("x $D", "D"));
    assert!(!expands("echo '$D'", "D") && !expands("echo \\$D", "D") && !expands("$DD", "D"));
    assert!(expands("echo \"'$D'\"", "D"), "a single quote inside double quotes does not quote");
}

#[test]
fn redirects_are_recognised() {
    let s = Script::parse("ls > a.txt 2>&1 &>> b 3<in <> rw >| c >&2");
    let r: Vec<(Option<u32>, &str, &str)> = s.parts[0]
        .redirects
        .iter()
        .map(|r| (r.fd, r.op, r.target.as_ref().map_or("", |t| t.text.as_str())))
        .collect();
    assert_eq!(
        r,
        [(None, ">", "a.txt"), (Some(2), ">&", "1"), (None, "&>>", "b"), (Some(3), "<", "in"), (None, "<>", "rw"), (None, ">|", "c"), (None, ">&", "2")]
    );
    assert_eq!(s.parts[0].argv(), ["ls"]);
    let outs: Vec<&str> = s.parts[0].redirects.iter().filter(|r| r.is_output()).map(|r| r.target.as_ref().unwrap().text.as_str()).collect();
    assert_eq!(outs, ["a.txt", "b", "c"]);
    // A process substitution is a word, not a redirect.
    assert_eq!(argv("diff <(sort a) >(tee b)"), [vec!["diff", "<(sort a)", ">(tee b)"], vec!["sort", "a"], vec!["tee", "b"]]);
}

#[test]
fn command_shapes_never_keep_arguments() {
    let shape = |c: &str| Script::parse(c).shape();
    assert_eq!(shape("python3 /tmp/w/.claude/skills/x/scripts/local_routine.py add --at \"2027-03-01 09:00\" 'Renegotiate'"), "local_routine.py add");
    assert_eq!(
        shape("SKILL_DIR=/a/b/local-routine; python3 \"$SKILL_DIR\"/scripts/local_routine.py status"),
        "local_routine.py status, variable set"
    );
    assert_eq!(shape("grep -A5 '\"SessionStart\"' ~/.claude/settings.json"), "grep");
    assert_eq!(shape("claude plugin details local-routine 2>&1 | head -20"), "claude");
    assert_eq!(shape("bash scripts/run.sh --flag"), "run.sh");
    assert_eq!(shape("export X=1 && ls -la"), "ls, variable set");
    assert_eq!(shape(""), "");
}

/// Shell-ish text: words, quotes, operators, substitutions, heredocs, continuations, UTF-8.
fn shellish() -> impl Strategy<Value = String> {
    let atom = prop_oneof![
        "[a-z./=_-]{1,6}",
        Just(" ".to_string()),
        Just("\n".to_string()),
        Just("'".to_string()),
        Just("\"".to_string()),
        Just("\\".to_string()),
        Just("\\\n".to_string()),
        Just("$(".to_string()),
        Just("${".to_string()),
        Just("`".to_string()),
        Just("(".to_string()),
        Just(")".to_string()),
        Just("{ ".to_string()),
        Just(" }".to_string()),
        Just("<<EOF\n".to_string()),
        Just("<<-'X'".to_string()),
        Just("EOF".to_string()),
        Just("2>&1".to_string()),
        Just("&>".to_string()),
        Just("<(".to_string()),
        Just(">".to_string()),
        Just("<".to_string()),
        Just("|".to_string()),
        Just("&&".to_string()),
        Just(";".to_string()),
        Just("&".to_string()),
        Just("#".to_string()),
        Just("é—".to_string()),
        Just("\r\n".to_string()),
    ];
    prop::collection::vec(atom, 0..40).prop_map(|v| v.concat())
}

// Default config: 256 cases, or PROPTEST_CASES when set (e.g. 2000 for a deeper run).
proptest! {
    /// Parsing never panics, and every span is a substring of the input on char boundaries.
    #[test]
    fn spans_round_trip(src in shellish()) {
        let s = Script::parse(&src);
        let ok = |sp: &Span| sp.start <= sp.end && sp.end <= src.len() && src.is_char_boundary(sp.start) && src.is_char_boundary(sp.end);
        for p in &s.parts {
            prop_assert!(ok(&p.span));
            prop_assert_eq!(&p.text, &src[p.span.clone()].replace("\\\r\n", " ").replace("\\\n", " "));
            for w in p.all_words().chain(p.redirects.iter().filter_map(|r| r.target.as_ref())) {
                prop_assert!(ok(&w.span));
                prop_assert!(p.span.start <= w.span.start && w.span.end <= p.span.end);
                for sub in &w.subs {
                    prop_assert!(ok(sub));
                }
            }
            for r in &p.redirects {
                prop_assert!(ok(&r.span));
            }
        }
        for i in &s.items {
            prop_assert!(ok(i));
        }
        for h in &s.heredocs {
            prop_assert!(ok(&h.body));
        }
        let _ = s.shape();
    }

    /// Arbitrary input never panics.
    #[test]
    fn parse_never_panics(src in "\\PC{0,80}") {
        let s = Script::parse(&src);
        for p in &s.parts {
            prop_assert!(src.get(p.span.clone()).is_some());
        }
    }
}
