//! `env-undocumented`: an environment variable a skill's scripts read that none of the
//! skill's markdown mentions.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;

use super::script_src::{self, blank, line_of, Lang};
use super::{params, read, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Layer, Rule, Severity};

const NAME: &str = "env-undocumented";

/// Shell builtins, launcher variables, and what the agent harness sets: never reported.
/// `X*` matches by prefix.
const DEFAULT_IGNORE: &[&str] = &[
    "BASH_SOURCE", "HOME", "PATH", "PWD", "USER", "SHELL", "TMPDIR", "TZ", "LANG", "LC_*",
    "TERM", "CI", "NO_COLOR", "LOCAL_RANK", "RANK", "WORLD_SIZE", "SKILL_DIR", "CLAUDE_*",
];

/// For each skill, the environment variables its non-test scripts read:
///
/// - Python: `os.environ["V"]` (required); `os.environ.get("V")`, `os.getenv("V")`,
///   `"V" in os.environ` (optional).
/// - JS/TS: `process.env.V`, `process.env["V"]`, `Deno.env.get("V")`, `Bun.env.V` (optional).
/// - Shell: `${V:?…}` (required); `$V` / `${V…}` of an upper-case name the script never
///   assigns (`V=`, `export V=`, `read V`, `for V in`, `local V`) (optional).
///
/// A variable none of the skill's `.md` files mention (as a word) is reported once per skill,
/// at its first read: at the rule's severity when some read requires it, at `info` when every
/// read has a fallback (both `info` by default). Comments and Python docstrings are not reads.
/// `ignore:` (names, or prefixes with a trailing `*`) replaces the default list: BASH_SOURCE,
/// HOME, PATH, PWD, USER, SHELL, TMPDIR, TZ, LANG, LC_*, TERM, CI, NO_COLOR, LOCAL_RANK, RANK,
/// WORLD_SIZE, SKILL_DIR, CLAUDE_*.
pub struct EnvUndocumented;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct EnvParams {
    /// Variable names (or `PREFIX*`) never reported. Replaces the default list.
    #[serde(alias = "allow")]
    ignore: Option<Vec<String>>,
}

impl Rule for EnvUndocumented {
    fn name(&self) -> &'static str {
        NAME
    }
    fn layer(&self) -> Layer {
        Layer::Fact
    }
    fn default_severity(&self) -> Severity {
        Severity::Info
    }
    fn presets(&self) -> &'static [&'static str] {
        FACTS
    }
    fn description(&self) -> &'static str {
        "An environment variable a skill's scripts read that no .md file of the skill mentions"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: EnvParams = match params(ctx, NAME, Layer::Fact) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let ignore: Vec<String> = p
            .ignore
            .unwrap_or_else(|| DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect());
        let ignored = |v: &str| {
            ignore.iter().any(|a| match a.strip_suffix('*') {
                Some(prefix) => v.starts_with(prefix),
                None => a == v,
            })
        };
        let model = ctx.model;
        let mut out = Vec::new();
        for (skill, dir) in script_src::skills(model) {
            let docs: String = script_src::md_files(model, &skill)
                .iter()
                .filter_map(|p| read(ctx, p))
                .collect::<Vec<_>>()
                .join("\n");
            // var -> reads (path, line, required), in file order.
            let mut vars: BTreeMap<String, Vec<(PathBuf, u32, bool)>> = BTreeMap::new();
            for file in script_src::code_files(model, &skill, &dir) {
                let Some(src) = read(ctx, &file) else { continue };
                for r in env_reads(&file, &src) {
                    vars.entry(r.var).or_default().push((file.clone(), r.line, r.required));
                }
            }
            for (var, reads) in vars {
                if ignored(&var) || mentions(&docs, &var) {
                    continue;
                }
                let required = reads.iter().any(|r| r.2);
                let (path, line, _) = reads.iter().find(|r| r.2 == required).unwrap_or(&reads[0]);
                let shown = path.strip_prefix(&dir).unwrap_or(path);
                let mut d = ctx.diag(
                    NAME,
                    Layer::Fact,
                    path,
                    *line,
                    format!(
                        "`{var}` is read by {} ({}) but no .md file of skill `{skill}` mentions it",
                        shown.display(),
                        if required { "required" } else { "optional" }
                    ),
                );
                if !required {
                    d.severity = Severity::Info;
                }
                for (p, l, _) in reads.iter().filter(|r| (&r.0, r.1) != (path, *line)).take(5) {
                    d.evidence.push(format!("also read at {}:{l}", p.display()));
                }
                out.push(d);
            }
        }
        out
    }
}

/// True if `name` appears in `docs` as a whole word.
fn mentions(docs: &str, name: &str) -> bool {
    docs.match_indices(name).any(|(at, _)| {
        let word = |c: char| c.is_alphanumeric() || c == '_';
        !docs[..at].chars().next_back().is_some_and(word)
            && !docs[at + name.len()..].chars().next().is_some_and(word)
    })
}

/// One read of an environment variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnvRead {
    pub var: String,
    pub line: u32,
    /// The script fails without it (no fallback).
    pub required: bool,
}

fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid regex")
}

/// Environment reads in one script, in source order.
pub(crate) fn env_reads(path: &std::path::Path, src: &str) -> Vec<EnvRead> {
    static PY_REQ: OnceLock<Regex> = OnceLock::new();
    static PY_OPT: OnceLock<Regex> = OnceLock::new();
    static JS: OnceLock<Regex> = OnceLock::new();
    static SH_USE: OnceLock<Regex> = OnceLock::new();
    static SH_SET: OnceLock<Regex> = OnceLock::new();
    let lang = script_src::lang_of(path, src);
    let code = blank(src, lang);
    let mut out = Vec::new();
    let mut push = |m: regex::Match, var: &str, required: bool| {
        out.push(EnvRead { var: var.to_string(), line: line_of(&code, m.start()), required });
    };
    match lang {
        Lang::Python => {
            let req = PY_REQ.get_or_init(|| re(r#"(?:os\.)?environ\[\s*["']([A-Za-z_]\w*)["']\s*\](\s*=[^=])?"#));
            for c in req.captures_iter(&code) {
                if c.get(2).is_none() {
                    push(c.get(0).unwrap(), &c[1], true);
                }
            }
            let opt = PY_OPT.get_or_init(|| {
                re(r#"(?:os\.)?environ\.get\(\s*["']([A-Za-z_]\w*)["']|os\.getenv\(\s*["']([A-Za-z_]\w*)["']|["']([A-Za-z_]\w*)["']\s+(?:not\s+)?in\s+(?:os\.)?environ\b"#)
            });
            for c in opt.captures_iter(&code) {
                let v = c.get(1).or(c.get(2)).or(c.get(3)).unwrap();
                push(c.get(0).unwrap(), v.as_str(), false);
            }
        }
        Lang::Js => {
            let js = JS.get_or_init(|| {
                re(r#"(?:process\.env|Bun\.env)(?:\.([A-Za-z_]\w*)|\[\s*["']([A-Za-z_]\w*)["']\s*\])(\s*=[^=])?|Deno\.env\.get\(\s*["']([A-Za-z_]\w*)["']"#)
            });
            for c in js.captures_iter(&code) {
                if c.get(3).is_some() {
                    continue; // an assignment, not a read
                }
                let v = c.get(1).or(c.get(2)).or(c.get(4)).unwrap();
                push(c.get(0).unwrap(), v.as_str(), false);
            }
        }
        Lang::Shell => {
            let set = SH_SET.get_or_init(|| {
                re(r"(?m)(?:^|[;&|(]|\bthen|\bdo|\belse)\s*(?:export\s+|local\s+|readonly\s+|declare\s+(?:-\w+\s+)*)?([A-Z_][A-Z0-9_]*)=|\bread\s+(?:-\w+\s+)*([A-Z_][A-Z0-9_]*)|\bfor\s+([A-Z_][A-Z0-9_]*)\s+in\b|\$\{([A-Z_][A-Z0-9_]*):?=")
            });
            let assigned: std::collections::HashSet<String> = set
                .captures_iter(&code)
                .filter_map(|c| c.get(1).or(c.get(2)).or(c.get(3)).or(c.get(4)).map(|m| m.as_str().to_string()))
                .collect();
            let uses = SH_USE.get_or_init(|| re(r"\$\{([A-Z_][A-Z0-9_]*)(:?\?)?|\$([A-Z_][A-Z0-9_]*)"));
            for c in uses.captures_iter(&code) {
                let start = c.get(0).unwrap().start();
                // `\$VAR` is literal text; inside single quotes too, but quotes are rare enough
                // around env reads that we accept the miss.
                if start > 0 && code.as_bytes()[start - 1] == b'\\' {
                    continue;
                }
                let v = c.get(1).or(c.get(3)).unwrap().as_str();
                let required = c.get(2).is_some();
                if !required && assigned.contains(v) {
                    continue;
                }
                push(c.get(0).unwrap(), v, required);
            }
        }
        Lang::Other => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use std::path::Path;

    #[test]
    fn python_reads() {
        let py = "\"\"\"Set FROM_DOC.\"\"\"\nimport os\nA = os.environ['REQ']\nB = os.environ.get(\"OPT\", 'x')\nC = os.getenv('OPT2')\nos.environ['SET'] = '1'\nif 'HAS' in os.environ: pass\n# os.environ['COMMENT']\n";
        let r = env_reads(Path::new("x.py"), py);
        let got: Vec<(&str, u32, bool)> = r.iter().map(|r| (r.var.as_str(), r.line, r.required)).collect();
        assert_eq!(got, vec![("REQ", 3, true), ("OPT", 4, false), ("OPT2", 5, false), ("HAS", 7, false)]);
    }

    #[test]
    fn js_and_shell_reads() {
        let js = "const a = process.env.API_KEY ?? '';\nprocess.env.SET = '1';\nconst b = process.env['B_X'];\n// process.env.COMMENTED\n";
        let r: Vec<String> = env_reads(Path::new("x.mjs"), js).into_iter().map(|r| r.var).collect();
        assert_eq!(r, vec!["API_KEY", "B_X"]);
        let sh = "#!/bin/sh\n: \"${TOKEN:?set TOKEN}\"\nOUT=/tmp/x\necho \"$OUT $HOME_DIR ${LEVEL:-1}\"\nfor F in a b; do echo $F; done\necho \\$NOT # $NOR\n";
        let r = env_reads(Path::new("x.sh"), sh);
        let got: Vec<(&str, bool)> = r.iter().map(|r| (r.var.as_str(), r.required)).collect();
        assert_eq!(got, vec![("TOKEN", true), ("HOME_DIR", false), ("LEVEL", false)]);
    }

    fn model(md_extra: &str) -> (tempfile::TempDir, crate::steering::SteeringModel) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "skills/s/SKILL.md", &format!("---\nname: s\ndescription: d\n---\nRun `scripts/x.py`.\n{md_extra}"));
        write(root, "skills/s/scripts/x.py", "import os\nh = os.environ.get('EERO_SONOS_HOME')\nk = os.environ['API_TOKEN']\np = os.environ['PATH']\nc = os.getenv('CLAUDE_PROJECT_DIR')\n");
        write(root, "skills/s/scripts/test/t.py", "import os\nos.environ['TEST_ONLY']\n");
        write(root, "skills/s/CHANGELOG.md", "API_TOKEN EERO_SONOS_HOME\n");
        let m = crate::steering::build(root, &Default::default()).unwrap();
        (dir, m)
    }

    #[test]
    fn reports_undocumented_with_severity_by_requiredness() {
        let (_d, m) = model("");
        let d = run_sev(&EnvUndocumented, &m, "", Severity::Warning);
        let got: Vec<(&str, u32, Severity)> =
            d.iter().map(|d| (d.message.split('`').nth(1).unwrap(), d.line, d.severity)).collect();
        assert_eq!(got, vec![("API_TOKEN", 3, Severity::Warning), ("EERO_SONOS_HOME", 2, Severity::Info)]);
        assert_eq!(EnvUndocumented.default_severity(), Severity::Info);
        assert_eq!(d[0].path, Path::new("skills/s/scripts/x.py"));
        assert_eq!(
            d[1].message,
            "`EERO_SONOS_HOME` is read by scripts/x.py (optional) but no .md file of skill `s` mentions it"
        );
    }

    #[test]
    fn documented_and_allowlisted_are_skipped() {
        let (_d, m) = model("Set `API_TOKEN` first; EERO_SONOS_HOME overrides the state dir.\n");
        assert!(run(&EnvUndocumented, &m, "").is_empty());
        let (_d, m) = model("");
        assert!(run(&EnvUndocumented, &m, "").iter().all(|d| !d.message.contains("`PATH`")), "PATH ignored by default");
        let d = run(&EnvUndocumented, &m, "ignore: [API_*, EERO_SONOS_HOME]");
        let vars: Vec<&str> = d.iter().map(|d| d.message.split('`').nth(1).unwrap()).collect();
        assert_eq!(vars, vec!["CLAUDE_PROJECT_DIR", "PATH"], "ignore replaces the default list");
    }

    #[test]
    fn mention_is_whole_word() {
        assert!(mentions("set `API_TOKEN`.", "API_TOKEN"));
        assert!(!mentions("set MY_API_TOKEN_X", "API_TOKEN"));
    }
}
