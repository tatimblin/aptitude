//! `flag-drift`: a skill's markdown runs one of its scripts with a `--flag` the script does
//! not declare.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

use super::script_src::{self, blank, Lang};
use super::{read, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};
use crate::steering::markdown::{self, Fence};
use crate::steering::refs::{inline_spans, is_env_assignment, shell_segments, INTERPRETERS, SHELL_LANGS};

const NAME: &str = "flag-drift";

/// For each line of a skill's `.md` files (references included, changelogs not) that runs
/// `scripts/X` (in a shell fence, with `\` continuations, or in an inline code span), every
/// `--flag` after the script must be one X declares:
///
/// - Python: a `"--flag"` string literal outside comments and docstrings (`add_argument`,
///   click options, `"--flag" in sys.argv`); argparse also accepts `--help` and unambiguous
///   prefixes (unless `allow_abbrev=False`), and `--no-x` with `BooleanOptionalAction`.
/// - JS/TS: a `"--flag"` string literal outside comments, or a `parseArgs` option key; a
///   generic `--key value` loop (`a.startsWith('--')` + `slice(2)`) accepts `--key` when the
///   code reads `key` (`o.key`, `o['key']`).
/// - Shell: a `--flag)` case arm or a `"--flag"` literal.
/// - Otherwise: the literal `--flag` anywhere in X's source.
///
/// Locally imported modules (`from x import`, `import './x.mjs'`) count as part of X. A
/// script that builds flag names at runtime, or that declares nothing and could forward its
/// arguments, is skipped. The script may be the skill's own or another skill's
/// (`"$OTHER_DIR"/scripts/x.py`, `../other/scripts/x.py`).
pub struct FlagDrift;

impl Rule for FlagDrift {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Fact
    }
    fn default_severity(&self) -> Severity {
        Severity::Warning
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "A skill runs one of its scripts with a --flag the script does not declare"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let model = ctx.model;
        let skills = script_src::skills(model);
        let mut cache: HashMap<PathBuf, Option<Declared>> = HashMap::new();
        let mut out = Vec::new();
        for (skill, dir) in &skills {
            for md in script_src::md_files(model, skill) {
                let Some(text) = read(ctx, &md) else { continue };
                let mut seen = BTreeSet::new();
                for inv in invocations(&text) {
                    let Some(script) = resolve_script(ctx.root, &inv.script, dir, &skills) else {
                        continue;
                    };
                    let decl = cache
                        .entry(script.clone())
                        .or_insert_with(|| declared(ctx.root, &script))
                        .clone();
                    let Some(decl) = decl else { continue };
                    if decl.accepts(&inv.flag) || !seen.insert((inv.line, inv.flag.clone())) {
                        continue;
                    }
                    let shown = script
                        .strip_prefix(dir)
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|_| script.clone());
                    let mut d = ctx.diag(
                        NAME,
                        Layer::Fact,
                        &md,
                        inv.line,
                        format!(
                            "`{}` isn't accepted by {} ({})",
                            inv.flag,
                            shown.display(),
                            decl.summary()
                        ),
                    );
                    d.item_id = model.item_at(&md, inv.line).map(|i| i.id.clone());
                    if let Some(near) = decl.nearest(&inv.flag) {
                        d.evidence.push(format!("did you mean `{near}`?"));
                    }
                    out.push(d);
                }
            }
        }
        out
    }
}

/// One `--flag` passed to a script in markdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Invocation {
    /// The script token as written (quotes removed), e.g. `$SKILL_DIR/scripts/x.py`.
    pub script: String,
    /// The flag without any `=value`.
    pub flag: String,
    /// 1-based line of the flag.
    pub line: u32,
}

/// Words that may precede a script on a command line without making it an argument of some
/// other command (`python3 x.py`, `uv run x.py`, `FOO=1 node x.mjs`).
const LAUNCHERS: &[&str] = &[
    "uv", "uvx", "run", "npx", "pnpm", "exec", "env", "sudo", "time", "nohup", "command", "tsx",
    "ts-node", "deno", "bun", "node", "python", "python3",
];

fn is_flag(tok: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^(--[A-Za-z0-9][A-Za-z0-9_-]*)(?:=.*)?$").unwrap());
    re.captures(tok).map(|c| c[1].to_string())
}

fn script_index(toks: &[String]) -> Option<usize> {
    let i = toks.iter().position(|t| scripts_rest(t).is_some())?;
    let launch_ok = toks[..i].iter().all(|t| {
        is_env_assignment(t)
            || t.starts_with('-')
            || LAUNCHERS.contains(&t.as_str())
            || INTERPRETERS.contains(&t.as_str())
    });
    launch_ok.then_some(i)
}

/// `(prefix, rest)` of a token naming `scripts/<rest>`: `$SKILL_DIR/scripts/x.py` gives
/// `("$SKILL_DIR", "x.py")`.
fn scripts_rest(tok: &str) -> Option<(&str, &str)> {
    if let Some(rest) = tok.strip_prefix("scripts/") {
        return (!rest.is_empty()).then_some(("", rest));
    }
    let at = tok.find("/scripts/")?;
    let rest = &tok[at + "/scripts/".len()..];
    (!rest.is_empty()).then_some((&tok[..at], rest))
}

/// Flags passed to `scripts/...` in one logical command line made of `lines`.
fn command_flags(lines: &[(u32, String)], out: &mut Vec<Invocation>) {
    let joined = lines.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join(" ");
    for toks in shell_segments(&joined) {
        let Some(i) = script_index(&toks) else { continue };
        for t in &toks[i + 1..] {
            if t == "--" {
                break;
            }
            let Some(flag) = is_flag(t) else { continue };
            let line = lines
                .iter()
                .find(|(_, text)| contains_flag(text, &flag))
                .map_or(lines[0].0, |(n, _)| *n);
            out.push(Invocation { script: toks[i].clone(), flag, line });
        }
    }
}

fn contains_flag(text: &str, flag: &str) -> bool {
    text.match_indices(flag).any(|(at, _)| {
        let next = text[at + flag.len()..].chars().next();
        !next.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
    })
}

/// Every `--flag` passed to a `scripts/...` path in markdown `text`: shell-ish fences (with
/// `\` continuations) and inline code spans.
pub(crate) fn invocations(text: &str) -> Vec<Invocation> {
    let doc = markdown::parse(text);
    let mut out = Vec::new();
    let mut pending: Vec<(u32, String)> = Vec::new();
    let flush = |pending: &mut Vec<(u32, String)>, out: &mut Vec<Invocation>| {
        if !pending.is_empty() {
            command_flags(pending, out);
            pending.clear();
        }
    };
    for block in &doc.blocks {
        for line in &block.lines {
            match &line.fence {
                Fence::Inside(lang) => {
                    let shellish = lang.is_empty()
                        || SHELL_LANGS.contains(&lang.as_str())
                        || matches!(lang.as_str(), "text" | "txt" | "sh-session");
                    if !shellish {
                        continue;
                    }
                    let mut t = line.text.trim();
                    if pending.is_empty() {
                        t = t.strip_prefix("$ ").unwrap_or(t);
                    }
                    match t.strip_suffix('\\') {
                        Some(head) => pending.push((line.no, head.to_string())),
                        None => {
                            pending.push((line.no, t.to_string()));
                            flush(&mut pending, &mut out);
                        }
                    }
                }
                Fence::Delim => flush(&mut pending, &mut out),
                Fence::None => {
                    flush(&mut pending, &mut out);
                    for span in inline_spans(&line.text) {
                        command_flags(&[(line.no, span)], &mut out);
                    }
                }
            }
        }
        flush(&mut pending, &mut out);
    }
    out
}

/// The repo-relative script file a token names: the skill's own `scripts/<rest>`, or another
/// skill's when the token's prefix names that skill (`../other`, `skills/other`) or is a
/// variable and exactly one skill has the file.
fn resolve_script(root: &Path, tok: &str, own_dir: &Path, skills: &[(String, PathBuf)]) -> Option<PathBuf> {
    let (prefix, rest) = scripts_rest(tok)?;
    if rest.contains(['*', '<', '{', '$']) {
        return None;
    }
    let file = |dir: &Path| {
        let p = dir.join("scripts").join(rest);
        root.join(&p).is_file().then_some(p)
    };
    let own_prefix = matches!(
        prefix,
        "" | "." | "$SKILL_DIR" | "${SKILL_DIR}" | "$CLAUDE_SKILL_DIR" | "${CLAUDE_SKILL_DIR}" | "$CLAUDE_PLUGIN_ROOT" | "${CLAUDE_PLUGIN_ROOT}"
    ) || Path::new(prefix).ends_with(own_dir);
    if own_prefix {
        return file(own_dir);
    }
    let last = Path::new(prefix).file_name().map(|n| n.to_string_lossy().to_string());
    if let Some(dir) = skills
        .iter()
        .find(|(name, dir)| last.as_deref() == Some(name.as_str()) || last.as_deref() == dir.file_name().and_then(|n| n.to_str()))
        .map(|(_, d)| d)
    {
        return file(dir);
    }
    if prefix.starts_with('$') {
        let hits: Vec<PathBuf> = skills.iter().filter_map(|(_, d)| file(d)).collect();
        if hits.len() == 1 {
            return hits.into_iter().next();
        }
    }
    None
}

/// What a script accepts.
#[derive(Debug, Clone, Default)]
pub(crate) struct Declared {
    /// Declared flags, in source order.
    flags: Vec<String>,
    /// argparse: unambiguous prefixes of a declared flag are accepted.
    abbrev: bool,
    /// Accepted without being declared (`--help` for argparse; `--no-x` negations).
    implicit: BTreeSet<String>,
    /// Comment-free source of a generic `--key value` parser: `--key` is accepted when the
    /// code reads `key`.
    generic: Option<String>,
    /// Comment-free source for the literal-anywhere fallback (no parser recognized).
    fallback: Option<String>,
}

impl Declared {
    fn accepts(&self, flag: &str) -> bool {
        if self.flags.iter().any(|f| f == flag) || self.implicit.contains(flag) {
            return true;
        }
        if self.abbrev && flag.len() > 3 && self.flags.iter().any(|f| f.starts_with(flag)) {
            return true;
        }
        if let Some(src) = &self.generic {
            let key = &flag[2..];
            if reads_key(src, key) || reads_key(src, &camel(key)) {
                return true;
            }
        }
        if let Some(src) = &self.fallback {
            return contains_flag(src, flag);
        }
        false
    }

    fn summary(&self) -> String {
        if self.flags.is_empty() {
            return "it declares no such option".into();
        }
        let shown: Vec<&str> = self.flags.iter().take(6).map(String::as_str).collect();
        let more = if self.flags.len() > shown.len() { ", …" } else { "" };
        format!("it declares {}{more}", shown.join(", "))
    }

    /// The declared flag closest to `flag` (edit distance ≤ 2), if exactly one is.
    fn nearest(&self, flag: &str) -> Option<&str> {
        let close: Vec<&str> = self
            .flags
            .iter()
            .filter(|f| edit_distance(f, flag) <= 2)
            .map(String::as_str)
            .collect();
        (close.len() == 1).then(|| close[0])
    }
}

fn camel(key: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for c in key.chars() {
        if c == '-' || c == '_' {
            up = true;
        } else if up {
            out.extend(c.to_uppercase());
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn reads_key(src: &str, key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    let ident = key.chars().all(|c| c.is_alphanumeric() || c == '_');
    let dotted = ident
        && src.match_indices(&format!(".{key}")).any(|(at, m)| {
            !src[at + m.len()..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_')
        });
    dotted || src.contains(&format!("'{key}'")) || src.contains(&format!("\"{key}\""))
}

fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let sub = prev[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            cur[j] = sub.min(prev[j] + 1).min(cur[j - 1] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid regex")
}

/// What one source file declares; `None` when it builds flags at runtime.
fn declared_in(path: &Path, src: &str) -> Option<(Declared, Lang)> {
    static LIT: OnceLock<Regex> = OnceLock::new();
    static PARSE_ARGS_KEY: OnceLock<Regex> = OnceLock::new();
    static CASE_ARM: OnceLock<Regex> = OnceLock::new();
    let lang = script_src::lang_of(path, src);
    let code = blank(src, lang);
    let lit = LIT.get_or_init(|| re(r#"["'`](--[A-Za-z0-9][\w-]*(?:/--[A-Za-z0-9][\w-]*)?)=?["'`]"#));
    let mut d = Declared::default();
    let push = |d: &mut Declared, f: &str| {
        if !d.flags.iter().any(|x| x == f) {
            d.flags.push(f.to_string());
        }
    };
    for c in lit.captures_iter(&code) {
        for f in c[1].split('/') {
            push(&mut d, f);
        }
    }
    match lang {
        Lang::Python => {
            if re(r#"f["']--\{|["']--["']\s*\+|startswith\(\s*["']--["']"#).is_match(&code) {
                return None;
            }
            if code.contains("ArgumentParser(") {
                d.abbrev = !code.contains("allow_abbrev=False");
                if !code.contains("add_help=False") {
                    d.implicit.insert("--help".into());
                }
            }
            if code.contains("BooleanOptionalAction") {
                let neg: Vec<String> = d.flags.iter().map(|f| format!("--no-{}", &f[2..])).collect();
                d.implicit.extend(neg);
            }
        }
        Lang::Js => {
            if re(r#"`--\$\{|["'`]--["'`]\s*\+"#).is_match(&code) {
                return None;
            }
            if code.contains("parseArgs") {
                let key = PARSE_ARGS_KEY
                    .get_or_init(|| re(r#"(?:^|[\s,{])["']?([A-Za-z][\w-]*)["']?\s*:\s*\{\s*type\s*:"#));
                for c in key.captures_iter(&code) {
                    push(&mut d, &format!("--{}", &c[1]));
                }
            }
            if re(r#"startsWith\(\s*["'`]--["'`]\s*\)|/\^--"#).is_match(&code) {
                d.generic = Some(code.clone());
            }
        }
        Lang::Shell => {
            if code.contains("--*)") || code.contains("${1#--}") {
                return None;
            }
            let arm = CASE_ARM.get_or_init(|| re(r"(?m)(?:^|[\s(|])(--[A-Za-z0-9][\w-]*)(?:=\*)?\s*[|)]"));
            for c in arm.captures_iter(&code) {
                push(&mut d, &c[1]);
            }
        }
        Lang::Other => {}
    }
    Some((d, lang))
}

/// What `script` (repo-relative) and the sibling modules it imports declare. `None` when the
/// script cannot be judged (unreadable, flags built at runtime, or nothing declared by a
/// script that could forward its arguments).
pub(crate) fn declared(root: &Path, script: &Path) -> Option<Declared> {
    let src = std::fs::read_to_string(root.join(script)).ok()?;
    let (mut d, lang) = declared_in(script, &src)?;
    let dir = script.parent().unwrap_or(Path::new(""));
    for dep in local_imports(&src, lang) {
        let p = dir.join(&dep);
        let Ok(dep_src) = std::fs::read_to_string(root.join(&p)) else { continue };
        let Some((dd, _)) = declared_in(&p, &dep_src) else { continue };
        for f in dd.flags {
            if !d.flags.contains(&f) {
                d.flags.push(f);
            }
        }
        d.abbrev |= dd.abbrev;
        d.implicit.extend(dd.implicit);
        if let Some(g) = dd.generic {
            d.generic = Some(d.generic.take().unwrap_or_default() + "\n" + &g);
        }
    }
    let nothing = d.flags.is_empty() && d.generic.is_none();
    if nothing {
        let code = blank(&src, lang);
        let forwards = match lang {
            Lang::Python => code.contains("sys.argv"),
            Lang::Js => code.contains("process.argv") || code.contains("Deno.args"),
            Lang::Shell => code.contains("$@") || code.contains("$*"),
            Lang::Other => false,
        };
        if forwards || lang != Lang::Other && lang != Lang::Shell {
            return None;
        }
        d.fallback = Some(code);
    }
    Some(d)
}

/// Sibling modules a script imports, relative to its directory.
fn local_imports(src: &str, lang: Lang) -> Vec<PathBuf> {
    static PY: OnceLock<Regex> = OnceLock::new();
    static JS: OnceLock<Regex> = OnceLock::new();
    let code = blank(src, lang);
    match lang {
        Lang::Python => PY
            .get_or_init(|| re(r"(?m)^\s*(?:from\s+\.?([A-Za-z_]\w*)\s+import|import\s+([A-Za-z_]\w*))"))
            .captures_iter(&code)
            .filter_map(|c| c.get(1).or(c.get(2)))
            .map(|m| PathBuf::from(format!("{}.py", m.as_str())))
            .collect(),
        Lang::Js => JS
            .get_or_init(|| re(r#"(?:from\s+|import\s*\(\s*|require\(\s*)["'](\.\.?/[^"']+)["']"#))
            .captures_iter(&code)
            .map(|c| PathBuf::from(&c[1]))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;

    const SKILL_MD: &str = "---\nname: r\ndescription: d\n---\n# R\n\n```bash\npython3 \"$SKILL_DIR\"/scripts/local_routine.py add --cron '0 9 * * *' \\\n  --prompt \"hi\" --name x\n```\n\nList with `python3 \"$SKILL_DIR\"/scripts/local_routine.py list --limit 5`.\n";

    const PY: &str = "\"\"\"Usage: local_routine.py add --prompt TEXT\"\"\"\nimport argparse\n\ndef main():\n    p = argparse.ArgumentParser()\n    s = p.add_subparsers()\n    a = s.add_parser('add')\n    a.add_argument('--cron')\n    a.add_argument(\"--text\", required=True)  # was --prompt\n    a.add_argument('--name')\n    l = s.add_parser('list')\n    l.add_argument('--limit', type=int)\n";

    fn repo(py: &str) -> (tempfile::TempDir, crate::steering::SteeringModel) {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "skills/r/SKILL.md", SKILL_MD);
        write(dir.path(), "skills/r/scripts/local_routine.py", py);
        let m = crate::steering::build(dir.path(), &Default::default()).unwrap();
        (dir, m)
    }

    #[test]
    fn reports_undeclared_flag_across_continuation() {
        let (_d, m) = repo(PY);
        let d = run(&FlagDrift, &m, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].line, 9);
        assert_eq!(d[0].severity, Severity::Warning);
        assert_eq!(
            d[0].message,
            "`--prompt` isn't accepted by scripts/local_routine.py (it declares --cron, --text, --name, --limit)"
        );
        assert!(d[0].item_id.is_some());
    }

    #[test]
    fn docstring_and_comment_mentions_do_not_declare() {
        let (_d, m) = repo(&PY.replace("--text", "--prompt"));
        assert!(run(&FlagDrift, &m, "").is_empty());
    }

    #[test]
    fn invocation_parsing() {
        let md = "Run `node scripts/x.mjs --a` or `cat scripts/x.mjs --b`.\n\n```console\n$ FOO=1 bash scripts/y.sh --c | jq --raw\n```\n\n```python\nrun('scripts/x.mjs --d')\n```\n";
        let inv = invocations(md);
        let got: Vec<(&str, &str, u32)> = inv.iter().map(|i| (i.script.as_str(), i.flag.as_str(), i.line)).collect();
        assert_eq!(got, vec![("scripts/x.mjs", "--a", 1), ("scripts/y.sh", "--c", 4)]);
    }

    #[test]
    fn js_and_shell_declarations() {
        let js = "const args = process.argv.slice(2);\nconst take = (f) => args.indexOf(f);\nconst out = take('--out');\nif (args.includes('--list')) {}\n";
        let (d, _) = declared_in(Path::new("x.mjs"), js).unwrap();
        assert!(d.accepts("--out") && d.accepts("--list") && !d.accepts("--dir"));
        let generic = "for (const a of argv) { if (a.startsWith('--')) o[a.slice(2)] = argv[++i]; }\nconst dir = o.dir; const k = o.dryRun;\n";
        let (d, _) = declared_in(Path::new("x.mjs"), generic).unwrap();
        assert!(d.accepts("--dir") && d.accepts("--dry-run") && !d.accepts("--keep"));
        let pa = "import { parseArgs } from 'node:util';\nconst { values } = parseArgs({ options: { 'dry-run': { type: 'boolean' }, out: { type: 'string' } } });\n";
        let (d, _) = declared_in(Path::new("x.mjs"), pa).unwrap();
        assert!(d.accepts("--dry-run") && d.accepts("--out") && !d.accepts("--x"));
        let sh = "while [ $# -gt 0 ]; do\n  case $1 in\n    --out|-o) out=$2; shift ;;\n    --force) f=1 ;;\n  esac\ndone\n";
        let (d, _) = declared_in(Path::new("x.sh"), sh).unwrap();
        assert!(d.accepts("--out") && d.accepts("--force") && !d.accepts("--x"));
        assert!(declared_in(Path::new("x.mjs"), "const f = `--${name}`;").is_none());
    }

    #[test]
    fn argparse_extras() {
        let py = "import argparse\np = argparse.ArgumentParser()\np.add_argument('--replace')\np.add_argument('--color', action=argparse.BooleanOptionalAction)\n";
        let (d, _) = declared_in(Path::new("x.py"), py).unwrap();
        assert!(d.accepts("--help") && d.accepts("--repl") && d.accepts("--no-color"));
        assert!(!d.accepts("--x"));
        let (d, _) = declared_in(Path::new("x.py"), &py.replace("ArgumentParser()", "ArgumentParser(allow_abbrev=False)")).unwrap();
        assert!(!d.accepts("--repl"));
        assert_eq!(d.nearest("--replce"), Some("--replace"));
    }

    #[test]
    fn other_skills_script_and_forwarding() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "skills/a/SKILL.md", "---\nname: a\ndescription: d\n---\n```bash\npython3 \"$B_DIR\"/scripts/b.py --nope\npython3 ../b/scripts/b.py --ok\nbash scripts/wrap.sh --anything\n```\n");
        write(root, "skills/a/scripts/wrap.sh", "exec node x.mjs \"$@\"\n");
        write(root, "skills/b/SKILL.md", "---\nname: b\ndescription: d\n---\nb\n");
        write(root, "skills/b/scripts/b.py", "import argparse\nargparse.ArgumentParser().add_argument('--ok')\n");
        let m = crate::steering::build(root, &Default::default()).unwrap();
        let d = run(&FlagDrift, &m, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.starts_with("`--nope` isn't accepted by skills/b/scripts/b.py"), "{}", d[0].message);
    }
}
