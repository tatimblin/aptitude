//! Reading a skill's scripts as source code: which files are code, which are tests, and a
//! comment-free view of a file (comments and Python docstrings blanked out) for the rules that
//! check what a script declares or reads (`flag-drift`, `env-undocumented`,
//! `skill-dependency`).

use std::path::{Path, PathBuf};

use crate::steering::{SourceKind, SteeringModel};

/// Source language of a script, from its extension (or shebang).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lang {
    Python,
    /// JavaScript and TypeScript.
    Js,
    Shell,
    Other,
}

const PY_EXTS: &[&str] = &["py"];
const JS_EXTS: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts", "tsx", "jsx"];
const SH_EXTS: &[&str] = &["sh", "bash", "zsh"];

/// The language of `path` with contents `src`.
pub(crate) fn lang_of(path: &Path, src: &str) -> Lang {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if PY_EXTS.contains(&ext.as_str()) {
        return Lang::Python;
    }
    if JS_EXTS.contains(&ext.as_str()) {
        return Lang::Js;
    }
    if SH_EXTS.contains(&ext.as_str()) {
        return Lang::Shell;
    }
    let first = src.lines().next().unwrap_or("");
    if first.starts_with("#!") {
        if first.contains("python") {
            return Lang::Python;
        }
        if first.contains("node") || first.contains("deno") || first.contains("bun") {
            return Lang::Js;
        }
        if first.contains("sh") {
            return Lang::Shell;
        }
    }
    Lang::Other
}

/// True if `path` has a code extension aptitude reads (Python, JS/TS, shell).
pub(crate) fn is_code_file(path: &Path) -> bool {
    path.extension().is_some_and(|e| {
        let e = e.to_string_lossy().to_ascii_lowercase();
        PY_EXTS.contains(&e.as_str()) || JS_EXTS.contains(&e.as_str()) || SH_EXTS.contains(&e.as_str())
    })
}

/// True if the skill-relative `rel` is a test file or lives in a test directory, or under
/// `node_modules`.
pub(crate) fn is_test_path(rel: &Path) -> bool {
    let in_test_dir = rel.components().any(|c| {
        matches!(
            c.as_os_str().to_string_lossy().as_ref(),
            "test" | "tests" | "__tests__" | "node_modules" | "fixtures"
        )
    });
    let name = rel
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    in_test_dir
        || name.contains(".test.")
        || name.contains(".spec.")
        || name.starts_with("test_")
        || name.ends_with("_test.py")
        || name == "conftest.py"
}

/// True for changelog files: a record of the past, not instructions.
pub(crate) fn is_changelog(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().to_ascii_uppercase().starts_with("CHANGELOG"))
}

/// Repo-relative directory of every skill, by name, in model order.
pub(crate) fn skills(model: &SteeringModel) -> Vec<(String, PathBuf)> {
    model
        .sources
        .iter()
        .filter(|s| s.kind == SourceKind::Skill)
        .filter_map(|s| {
            let name = s.skill.clone()?;
            Some((name, s.path.parent().unwrap_or(Path::new("")).to_path_buf()))
        })
        .collect()
}

/// The skill's non-test code files (repo-relative), in model order.
pub(crate) fn code_files(model: &SteeringModel, skill: &str, dir: &Path) -> Vec<PathBuf> {
    model
        .sources
        .iter()
        .filter(|s| s.kind == SourceKind::SkillFile && s.skill.as_deref() == Some(skill))
        .filter(|s| is_code_file(&s.path))
        .filter(|s| !is_test_path(s.path.strip_prefix(dir).unwrap_or(&s.path)))
        .map(|s| s.path.clone())
        .collect()
}

/// The skill's markdown files (SKILL.md first), without changelogs.
pub(crate) fn md_files(model: &SteeringModel, skill: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = model
        .sources
        .iter()
        .filter(|s| s.skill.as_deref() == Some(skill))
        .filter(|s| matches!(s.kind, SourceKind::Skill | SourceKind::SkillFile))
        .filter(|s| super::is_md(s) && !is_changelog(&s.path))
        .map(|s| s.path.clone())
        .collect();
    out.sort_by_key(|p| (!p.file_name().is_some_and(|n| n == "SKILL.md"), p.clone()));
    out
}

/// `src` with comments (and, for Python, triple-quoted strings: docstrings and help
/// epilogs) replaced by spaces. Newlines are kept, so byte offsets map to the same lines.
/// String literals are kept.
pub(crate) fn blank(src: &str, lang: Lang) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let blank_char = |c: char| if c == '\n' { '\n' } else if c.is_ascii() { ' ' } else { c };
    let mut i = 0;
    let n = chars.len();
    // Copy a quoted string starting at i (the quote char), stopping at the closing quote or
    // (for single-line quotes) the newline.
    let copy_quoted = |i: &mut usize, out: &mut String, q: char, multiline: bool| {
        out.push(chars[*i]);
        *i += 1;
        while *i < n {
            let c = chars[*i];
            out.push(c);
            *i += 1;
            if c == '\\' && *i < n {
                out.push(chars[*i]);
                *i += 1;
                continue;
            }
            if c == q || (c == '\n' && !multiline) {
                break;
            }
        }
    };
    while i < n {
        let c = chars[i];
        match lang {
            Lang::Python => {
                if c == '#' {
                    while i < n && chars[i] != '\n' {
                        out.push(blank_char(chars[i]));
                        i += 1;
                    }
                } else if (c == '"' || c == '\'') && i + 2 < n && chars[i + 1] == c && chars[i + 2] == c {
                    for _ in 0..3 {
                        out.push(' ');
                    }
                    i += 3;
                    while i < n {
                        if chars[i] == '\\' && i + 1 < n {
                            out.push(' ');
                            out.push(blank_char(chars[i + 1]));
                            i += 2;
                            continue;
                        }
                        if chars[i] == c && i + 2 < n && chars[i + 1] == c && chars[i + 2] == c {
                            out.push_str("   ");
                            i += 3;
                            break;
                        }
                        out.push(blank_char(chars[i]));
                        i += 1;
                    }
                } else if c == '"' || c == '\'' {
                    copy_quoted(&mut i, &mut out, c, false);
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            Lang::Js => {
                if c == '/' && i + 1 < n && chars[i + 1] == '/' {
                    while i < n && chars[i] != '\n' {
                        out.push(blank_char(chars[i]));
                        i += 1;
                    }
                } else if c == '/' && i + 1 < n && chars[i + 1] == '*' {
                    out.push_str("  ");
                    i += 2;
                    while i < n && !(chars[i] == '*' && i + 1 < n && chars[i + 1] == '/') {
                        out.push(blank_char(chars[i]));
                        i += 1;
                    }
                    if i < n {
                        out.push_str("  ");
                        i += 2;
                    }
                } else if c == '"' || c == '\'' {
                    copy_quoted(&mut i, &mut out, c, false);
                } else if c == '`' {
                    copy_quoted(&mut i, &mut out, c, true);
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            Lang::Shell => {
                let word_start = i == 0 || chars[i - 1].is_whitespace() || chars[i - 1] == ';';
                if c == '#' && word_start {
                    while i < n && chars[i] != '\n' {
                        out.push(blank_char(chars[i]));
                        i += 1;
                    }
                } else if c == '\'' || c == '"' {
                    copy_quoted(&mut i, &mut out, c, true);
                } else if c == '\\' && i + 1 < n {
                    out.push(c);
                    out.push(chars[i + 1]);
                    i += 2;
                } else {
                    out.push(c);
                    i += 1;
                }
            }
            Lang::Other => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// 1-based line of byte offset `at` in `s`.
pub(crate) fn line_of(s: &str, at: usize) -> u32 {
    s[..at.min(s.len())].matches('\n').count() as u32 + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blanks_python_comments_and_docstrings() {
        let src = "\"\"\"Usage: x --old\n\"\"\"\nimport os  # --gone\np.add_argument('--new')\n";
        let b = blank(src, Lang::Python);
        assert!(!b.contains("--old") && !b.contains("--gone"), "{b}");
        assert!(b.contains("'--new'"));
        assert_eq!(b.lines().count(), src.lines().count());
        assert_eq!(line_of(&b, b.find("--new").unwrap()), 4);
    }

    #[test]
    fn blanks_js_and_shell_comments() {
        let js = "/** --doc */\nconst a = '--keep'; // --line\nconst u = 'http://x';\n";
        let b = blank(js, Lang::Js);
        assert!(!b.contains("--doc") && !b.contains("--line") && b.contains("'--keep'"));
        assert!(b.contains("http://x"));
        let sh = "# --c\necho \"a # b\" $# # --d\n  --flag) x ;;\n";
        let b = blank(sh, Lang::Shell);
        assert!(!b.contains("--c") && !b.contains("--d") && b.contains("a # b") && b.contains("--flag)"));
    }

    #[test]
    fn test_paths() {
        for p in ["scripts/test/a.mjs", "tests/x.py", "scripts/a.test.mjs", "test_a.py", "node_modules/x/y.js"] {
            assert!(is_test_path(Path::new(p)), "{p}");
        }
        assert!(!is_test_path(Path::new("scripts/latest.py")));
        assert_eq!(lang_of(Path::new("x"), "#!/usr/bin/env python3\n"), Lang::Python);
        assert!(is_changelog(Path::new("a/CHANGELOG.md")));
    }
}
