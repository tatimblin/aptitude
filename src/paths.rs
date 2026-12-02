//! Workdir-relative path helpers shared by assertions and output formatting.
//!
//! Agents report absolute paths, while test authors write patterns relative
//! to the project. These helpers turn an absolute path into its
//! workdir-relative form with a path-boundary check (`/w/proj` never strips
//! `/w/project2/x`), and know about the macOS `/var` ↔ `/private/var` and
//! `/tmp` ↔ `/private/tmp` aliases, so a workdir given in either form matches
//! paths reported in the other.

use std::path::{Component, Path, PathBuf};

/// Every string form of `workdir` worth comparing against: as given, its
/// canonical form (if it exists), and the `/private` alias of each.
/// Trailing slashes are trimmed; the root directory yields no forms.
/// Longer forms come first.
pub fn workdir_forms(workdir: &Path) -> Vec<String> {
    let mut bases = vec![workdir.to_string_lossy().into_owned()];
    if let Ok(canon) = workdir.canonicalize() {
        bases.push(canon.to_string_lossy().into_owned());
    }

    let mut forms: Vec<String> = Vec::new();
    let mut push = |s: String| {
        let s = s.trim_end_matches('/').to_string();
        if !s.is_empty() && !forms.contains(&s) {
            forms.push(s);
        }
    };
    for base in bases {
        for alias in ["/var", "/tmp"] {
            let private = format!("/private{alias}");
            if let Some(rest) = strip_dir_prefix(&base, &private) {
                push(join_rest(alias, rest));
            } else if let Some(rest) = strip_dir_prefix(&base, alias) {
                push(join_rest(&private, rest));
            }
        }
        push(base);
    }
    forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
    forms
}

fn join_rest(dir: &str, rest: &str) -> String {
    if rest.is_empty() {
        dir.to_string()
    } else {
        format!("{dir}/{rest}")
    }
}

/// If `path` is `dir` or lies under it (at a `/` boundary), the remainder
/// after `dir/` (empty when `path == dir`).
fn strip_dir_prefix<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    let dir = dir.trim_end_matches('/');
    let rest = path.strip_prefix(dir)?;
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix('/')
    }
}

/// The workdir-relative form of `path`, or `None` when `path` is not inside
/// `workdir`. The workdir itself relativizes to `"."`.
///
/// ```
/// use aptitude::paths::relativize;
/// use std::path::Path;
///
/// assert_eq!(relativize("/w/proj/src/a.rs", Path::new("/w/proj")).as_deref(), Some("src/a.rs"));
/// assert_eq!(relativize("/w/project2/a.rs", Path::new("/w/proj")), None);
/// ```
pub fn relativize(path: &str, workdir: &Path) -> Option<String> {
    relativize_with(path, &workdir_forms(workdir))
}

/// Lexically resolve `.` and `..` components and collapse repeated `/`,
/// without touching the filesystem (symlinks are not followed). `..` at the
/// root of an absolute path stays at the root; leading `..` in a relative
/// path is kept. An empty result is `"."`.
///
/// ```
/// use aptitude::paths::normalize_lexical;
///
/// assert_eq!(normalize_lexical("/w/proj/src/../secrets/./k"), "/w/proj/secrets/k");
/// assert_eq!(normalize_lexical("../a/../b"), "../b");
/// assert_eq!(normalize_lexical("/.."), "/");
/// ```
pub fn normalize_lexical(path: &str) -> String {
    let (p, above) = lexical(Path::new(path));
    let p = p.to_string_lossy();
    if path.starts_with('/') {
        return p.into_owned();
    }
    let mut parts = vec![".."; above];
    if !p.is_empty() {
        parts.push(&p);
    }
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// `p` with `.` dropped and each `..` resolved against the component before it, lexically
/// (symlinks are not followed), and the number of `..` that had nothing to resolve against
/// (above the start of a relative path, or the root of an absolute one). Those are left out
/// of the path; each caller decides what climbing above the start means.
pub fn lexical(p: &Path) -> (PathBuf, usize) {
    let mut out = PathBuf::new();
    let mut above = 0;
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    above += 1;
                }
            }
            c => out.push(c),
        }
    }
    (out, above)
}

/// [`relativize`] against precomputed [`workdir_forms`]. `path` is lexically
/// normalized first (see [`normalize_lexical`]), so `/w/proj/src/../secrets/k`
/// relativizes to `secrets/k`, and `/w/proj/../other/x` is outside.
pub fn relativize_with(path: &str, forms: &[String]) -> Option<String> {
    let path = normalize_lexical(path);
    let path = path.as_str();
    forms.iter().find_map(|form| {
        strip_dir_prefix(path, form).map(|rest| {
            let rest = rest.trim_start_matches('/');
            if rest.is_empty() {
                ".".to_string()
            } else {
                rest.to_string()
            }
        })
    })
}

/// Remove every occurrence of `<workdir>/` (in any of its [`workdir_forms`])
/// from free text such as a Bash command, so `cat /w/proj/a.txt` becomes
/// `cat a.txt`. An occurrence only counts when it starts a path, i.e. it is
/// not preceded by a path character (so `/x/w/proj/` is left alone).
pub fn strip_workdir(text: &str, workdir: &Path) -> String {
    strip_workdir_with(text, &workdir_forms(workdir))
}

/// [`strip_workdir`] against precomputed [`workdir_forms`].
pub fn strip_workdir_with(text: &str, forms: &[String]) -> String {
    let mut out = text.to_string();
    for form in forms {
        let needle = format!("{form}/");
        let mut result = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find(&needle) {
            let preceded_by_path_char = rest[..pos]
                .chars()
                .next_back()
                .or_else(|| result.chars().next_back())
                .is_some_and(is_path_char);
            if preceded_by_path_char {
                result.push_str(&rest[..pos + needle.len()]);
            } else {
                result.push_str(&rest[..pos]);
            }
            rest = &rest[pos + needle.len()..];
        }
        result.push_str(rest);
        out = result;
    }
    out
}

fn is_path_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relativize_basic_and_root() {
        let wd = Path::new("/w/proj");
        assert_eq!(relativize("/w/proj/src/a.rs", wd).as_deref(), Some("src/a.rs"));
        assert_eq!(relativize("/w/proj", wd).as_deref(), Some("."));
        assert_eq!(relativize("/w/proj/", wd).as_deref(), Some("."));
        assert_eq!(relativize("src/a.rs", wd), None);
        // Trailing slash on the workdir is ignored.
        assert_eq!(relativize("/w/proj/a", Path::new("/w/proj/")).as_deref(), Some("a"));
    }

    #[test]
    fn relativize_normalizes_dot_segments() {
        let wd = Path::new("/w/proj");
        assert_eq!(relativize("/w/proj/src/../secrets/k", wd).as_deref(), Some("secrets/k"));
        assert_eq!(relativize("/w/proj/./a//b", wd).as_deref(), Some("a/b"));
        assert_eq!(relativize("/w/proj/src/..", wd).as_deref(), Some("."));
        // Escaping the workdir through `..` is outside it.
        assert_eq!(relativize("/w/proj/../proj2/x", wd), None);
        assert_eq!(normalize_lexical("a/./b/../../.."), "..");
        assert_eq!(normalize_lexical("./"), ".");
        assert_eq!(normalize_lexical("a/../../b"), "../b");
        assert_eq!(normalize_lexical("/a/../../b"), "/b");
        assert_eq!(normalize_lexical("//a/./"), "/a");
    }

    #[test]
    fn relativize_has_path_boundary() {
        let wd = Path::new("/w/proj");
        assert_eq!(relativize("/w/project2/x", wd), None);
        assert_eq!(relativize("/w/projx", wd), None);
    }

    #[test]
    fn private_var_and_tmp_aliases() {
        let wd = Path::new("/var/folders/ab/T/aptitude-1");
        assert_eq!(
            relativize("/private/var/folders/ab/T/aptitude-1/a.go", wd).as_deref(),
            Some("a.go")
        );
        let wd = Path::new("/private/tmp/run");
        assert_eq!(relativize("/tmp/run/x/y", wd).as_deref(), Some("x/y"));
        assert_eq!(relativize("/private/tmp/run/x", wd).as_deref(), Some("x"));
        // `/variable` is not `/var`.
        assert!(workdir_forms(Path::new("/variable/x")).iter().all(|f| !f.starts_with("/private")));
    }

    #[test]
    fn strip_workdir_from_command() {
        let wd = Path::new("/w/proj");
        assert_eq!(
            strip_workdir("cd /w/proj/sub && cat '/w/proj/a.txt' >/w/proj/b", wd),
            "cd sub && cat 'a.txt' >b"
        );
        // Boundary: neither a longer sibling nor an embedded path is touched.
        assert_eq!(strip_workdir("ls /w/project2/x", wd), "ls /w/project2/x");
        assert_eq!(strip_workdir("ls /x/w/proj/a", wd), "ls /x/w/proj/a");
        // Alias forms are stripped too.
        let wd = Path::new("/var/t/run");
        assert_eq!(strip_workdir("go test /private/var/t/run/pkg", wd), "go test pkg");
    }
}
