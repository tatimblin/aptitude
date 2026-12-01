//! `stale-ref`: a path, script, make target or npm script that steering mentions but that
//! does not exist.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{params, ref_candidates, FACTS};
use crate::lint::diagnostic::{Ctx, Diagnostic, Edit, Layer, Rule, Severity};
use crate::steering::{Qualifier, RefKind, Resolved};

const NAME: &str = "stale-ref";

/// Reports unfenced refs the parser marked [`Resolved::Missing`].
///
/// - A path or script that git history has seen (`git log --all -- <path>`) is reported at the
///   rule's severity: "`X` no longer exists (last seen in <sha>)".
/// - A path git has never seen is not reported by default: on real repos these were mostly
///   placeholders, runtime paths or files in sibling repos. Set `unresolved: true` to report
///   them at `info`.
/// - A missing make target or npm script is reported at the rule's severity.
/// - Refs inside fenced code blocks are skipped (they are usually examples).
pub struct StaleRef;

/// Parameters of [`StaleRef`].
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct StaleRefParams {
    /// Also report missing paths that never existed in git history (at `info`).
    unresolved: bool,
}

impl Rule for StaleRef {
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
        "A path, script, make target or npm script that steering mentions no longer exists"
    }

    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let p: StaleRefParams = match params(ctx, NAME, Layer::Fact) {
            Ok(p) => p,
            Err(d) => return d,
        };
        let model = ctx.model;
        let mut seen_cache: HashMap<Vec<PathBuf>, Option<(String, bool)>> = HashMap::new();
        let mut out = Vec::new();
        for item in &model.items {
            let Some(source) = model.source(&item.source) else {
                continue;
            };
            let mut reported = HashSet::new();
            for r in &item.refs {
                // Fenced refs are usually examples, but a fenced command that runs a script
                // out of the skill's own folder (`"$SKILL_DIR"/scripts/x.py`) is the real thing.
                let skill_local = matches!(r.qualifier, Some(Qualifier::SkillDir | Qualifier::PluginRoot));
                // A drawn layout tree (`├── store/`) in a fence is a claim about the repo.
                let tree = r.in_fence && crate::steering::is_layout_tree(&item.text);
                if r.resolved != Resolved::Missing || (r.in_fence && !skill_local && !tree) {
                    continue;
                }
                if !reported.insert((r.kind, r.value.as_str())) {
                    continue;
                }
                let mut d = match r.kind {
                    RefKind::Path | RefKind::Script => {
                        let cands = ref_candidates(model, source, r);
                        let last = seen_cache
                            .entry(cands.clone())
                            .or_insert_with(|| last_seen(ctx.root, &cands))
                            .clone();
                        match last {
                            Some((sha, true)) => match renamed_to(ctx.root, &sha, &cands) {
                                Some((cand, new)) => {
                                    let mut d = ctx.diag(
                                        NAME,
                                        Layer::Fact,
                                        &item.source,
                                        r.line,
                                        format!("`{}` no longer exists (renamed to `{new}` in {sha})", r.value),
                                    );
                                    d.evidence.push(format!("renamed to {new}"));
                                    if let Some(text) = replace_written(&item.text, &r.value, &cand, &new) {
                                        d.fixes.push(Edit::Replace { item: item.id.clone(), text });
                                    }
                                    d
                                }
                                None => ctx.diag(
                                    NAME,
                                    Layer::Fact,
                                    &item.source,
                                    r.line,
                                    format!("`{}` no longer exists (deleted in {sha})", r.value),
                                ),
                            },
                            Some((sha, false)) => ctx.diag(
                                NAME,
                                Layer::Fact,
                                &item.source,
                                r.line,
                                format!("`{}` no longer exists (last seen in {sha})", r.value),
                            ),
                            None if !p.unresolved => continue,
                            None => {
                                let mut d = ctx.diag(
                                    NAME,
                                    Layer::Fact,
                                    &item.source,
                                    r.line,
                                    format!("`{}` doesn't exist", r.value),
                                );
                                d.severity = Severity::Info;
                                d.evidence.push(
                                    "never existed in git history; may be a placeholder or runtime path"
                                        .into(),
                                );
                                d
                            }
                        }
                    }
                    RefKind::MakeTarget => ctx.diag(
                        NAME,
                        Layer::Fact,
                        &item.source,
                        r.line,
                        format!("`make {}`: no such target", r.value),
                    ),
                    RefKind::NpmScript => ctx.diag(
                        NAME,
                        Layer::Fact,
                        &item.source,
                        r.line,
                        format!("`{}`: no such package.json script", r.value),
                    ),
                    _ => continue,
                };
                d.item_id = Some(item.id.clone());
                out.push(d);
            }
        }
        out
    }
}

/// Short SHA of the last commit (any branch) that touched any of `paths`, run in `root`.
/// `None` if no commit did, there are no paths, or `root` is not in a git repo.
/// The last commit that touched any of `paths`, and whether that commit deleted it.
fn last_seen(root: &Path, paths: &[PathBuf]) -> Option<(String, bool)> {
    let sha = git_log(root, paths, &[])?;
    let deleted = git_log(root, paths, &["--diff-filter=D"]).is_some_and(|d| d == sha);
    Some((sha, deleted))
}

/// If commit `sha` renamed one of `paths` (a file, or every file of a directory to one new
/// directory), the matching path and its new name, provided the new name still exists.
fn renamed_to(root: &Path, sha: &str, paths: &[PathBuf]) -> Option<(PathBuf, String)> {
    let out = Command::new("git")
        .args(["show", "-M", "--diff-filter=R", "--name-status", "--format=", sha])
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let pairs: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let status = f.next()?;
            status.starts_with('R').then_some(())?;
            Some((f.next()?, f.next()?))
        })
        .collect();
    for p in paths {
        let ps = crate::steering::rel_path_str(p);
        let ps = ps.trim_end_matches('/');
        if let Some((_, new)) = pairs.iter().find(|(old, _)| *old == ps) {
            if root.join(new).exists() {
                return Some((p.clone(), (*new).to_string()));
            }
        }
        // A directory: every renamed file under it moved to the same new directory.
        let prefix = format!("{ps}/");
        let dirs: std::collections::BTreeSet<&str> = pairs
            .iter()
            .filter_map(|(old, new)| new.strip_suffix(old.strip_prefix(&prefix)?)?.strip_suffix('/'))
            .collect();
        if dirs.len() == 1 {
            let new = dirs.into_iter().next().unwrap_or_default();
            if !new.is_empty() && root.join(new).is_dir() {
                return Some((p.clone(), format!("{new}/")));
            }
        }
    }
    None
}

/// The item text with the written form of `value` (which named the repo path `cand`)
/// replaced by the matching form of `new`. The written form is the longest `/`-suffix of
/// `value` that appears in a code span or link in the text; the replacement keeps the same
/// base when `new` lives under it, else it is the full repo-relative `new`.
fn replace_written(text: &str, value: &str, cand: &Path, new: &str) -> Option<String> {
    let segs: Vec<&str> = value.trim_end_matches('/').split('/').collect();
    let dir = value.ends_with('/');
    let cand = crate::steering::rel_path_str(cand);
    let cand = cand.trim_end_matches('/');
    for i in 0..segs.len() {
        let written = segs[i..].join("/");
        let written = if dir { format!("{written}/") } else { written };
        let bare = written.trim_end_matches('/');
        let Some(base) = cand.strip_suffix(bare) else { continue };
        let new_written = new.strip_prefix(base).filter(|_| !base.is_empty()).unwrap_or(new);
        for (open, close) in [("`", "`"), ("(", ")")] {
            let needle = format!("{open}{written}{close}");
            if text.contains(&needle) {
                return Some(text.replacen(&needle, &format!("{open}{new_written}{close}"), 1));
            }
        }
    }
    None
}

fn git_log(root: &Path, paths: &[PathBuf], extra: &[&str]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let out = Command::new("git")
        .arg("--literal-pathspecs")
        .args(["log", "--all", "--format=%h", "-1"])
        .args(extra)
        .arg("--")
        .args(paths)
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

#[cfg(test)]
mod tests {
    use super::super::testutil::*;
    use super::*;
    use crate::steering::{ItemKind, Qualifier, SourceKind};

    fn git(root: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(root)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn deleted_file_is_stale_with_sha() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        write(root, "scripts/deploy.sh", "echo hi");
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "add"]);
        git(root, &["rm", "-q", "scripts/deploy.sh"]);
        git(root, &["commit", "-qm", "rm"]);

        let m = ModelBuilder::new(root)
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                3,
                "- Deploy with `scripts/deploy.sh`",
                vec![rf(
                    RefKind::Script,
                    "scripts/deploy.sh",
                    3,
                    Resolved::Missing,
                )],
            )
            .build();
        let d = run(&StaleRef, &m, "");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].severity, Severity::Warning);
        assert!(
            d[0].message.contains("no longer exists (deleted in "),
            "{}",
            d[0].message
        );
        assert_eq!(
            (d[0].line, d[0].path.as_path()),
            (3, Path::new("CLAUDE.md"))
        );
        assert!(d[0].item_id.is_some());
    }

    #[test]
    fn renamed_file_has_new_name_and_fix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        write(root, "app/store/memory-store.ts", "export const memory = 1;\n// enough content to detect a rename\n");
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "add"]);
        std::fs::create_dir_all(root.join("app/test/support")).unwrap();
        git(root, &["mv", "app/store/memory-store.ts", "app/test/support/memory-store.ts"]);
        git(root, &["commit", "-qm", "move"]);

        let text = "  - `store/` the seam: `memory-store.ts` (tests)";
        let m = ModelBuilder::new(root)
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                4,
                text,
                vec![rf(RefKind::Path, "app/store/memory-store.ts", 4, Resolved::Missing)],
            )
            .build();
        let d = run(&StaleRef, &m, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(
            d[0].message.contains("renamed to `app/test/support/memory-store.ts` in "),
            "{}",
            d[0].message
        );
        assert_eq!(d[0].evidence, ["renamed to app/test/support/memory-store.ts"]);
        assert_eq!(
            d[0].fixes,
            [Edit::Replace {
                item: m.items[0].id.clone(),
                text: "  - `store/` the seam: `app/test/support/memory-store.ts` (tests)".into()
            }]
        );
    }

    #[test]
    fn replace_keeps_base() {
        assert_eq!(
            replace_written("see [a](docs/a.md)", "docs/a.md", Path::new("pkg/docs/a.md"), "pkg/docs/b.md").as_deref(),
            Some("see [a](docs/b.md)")
        );
        assert_eq!(replace_written("no span here", "x.md", Path::new("x.md"), "y.md"), None);
    }

    #[test]
    fn never_existed_is_info_and_non_git_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                1,
                "- Output goes to `out/report.json`",
                vec![rf(RefKind::Path, "out/report.json", 1, Resolved::Missing)],
            )
            .build();
        assert!(run(&StaleRef, &m, "").is_empty(), "hidden by default");
        let d = run(&StaleRef, &m, "unresolved: true");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].severity, Severity::Info);
        assert_eq!(d[0].message, "`out/report.json` doesn't exist");
        assert!(d[0].evidence[0].contains("placeholder"));
    }

    #[test]
    fn fenced_existing_unknown_and_other_kinds_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut fenced = rf(RefKind::Path, "path/to/your/file.ts", 2, Resolved::Missing);
        fenced.in_fence = true;
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Code,
                1,
                "```\ncat path/to/your/file.ts\n```",
                vec![
                    fenced,
                    rf(RefKind::Path, "src/", 2, Resolved::Exists),
                    rf(RefKind::Path, "~/x", 2, Resolved::Unknown),
                    rf(RefKind::Command, "frobnicate", 2, Resolved::Missing),
                    rf(RefKind::Url, "https://x.invalid", 2, Resolved::Missing),
                ],
            )
            .build();
        assert!(run(&StaleRef, &m, "").is_empty());
    }

    #[test]
    fn skill_dir_script_checked_relative_to_skill() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        write(root, "skills/s/scripts/run.sh", "x");
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "add"]);
        git(root, &["rm", "-q", "skills/s/scripts/run.sh"]);
        git(root, &["commit", "-qm", "rm"]);
        let mut r = rf(RefKind::Script, "scripts/run.sh", 4, Resolved::Missing);
        r.qualifier = Some(Qualifier::SkillDir);
        let m = ModelBuilder::new(root)
            .skill("skills/s")
            .item_refs(
                ItemKind::Bullet,
                4,
                "- Run `$SKILL_DIR/scripts/run.sh`",
                vec![r],
            )
            .build();
        let d = run(&StaleRef, &m, "");
        assert_eq!(d[0].severity, Severity::Warning, "{:?}", d[0]);
    }

    #[test]
    fn make_target_missing() {
        let dir = tempfile::tempdir().unwrap();
        let m = ModelBuilder::new(dir.path())
            .source("CLAUDE.md", SourceKind::ClaudeMd)
            .item_refs(
                ItemKind::Bullet,
                2,
                "- Run `make lint` first",
                vec![
                    rf(RefKind::MakeTarget, "lint", 2, Resolved::Missing),
                    rf(RefKind::MakeTarget, "lint", 2, Resolved::Missing),
                ],
            )
            .build();
        let d = run(&StaleRef, &m, "");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].severity, Severity::Warning);
    }

    #[test]
    fn fenced_skill_dir_script_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q"]);
        write(root, "skills/s/scripts/run.py", "x");
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "add"]);
        git(root, &["rm", "-q", "skills/s/scripts/run.py"]);
        git(root, &["commit", "-qm", "rm"]);
        let mut r = rf(RefKind::Script, "scripts/run.py", 5, Resolved::Missing);
        r.qualifier = Some(Qualifier::SkillDir);
        r.in_fence = true;
        let m = ModelBuilder::new(root)
            .skill("skills/s")
            .item_refs(
                ItemKind::Code,
                4,
                "```bash\npython3 \"$SKILL_DIR\"/scripts/run.py go\n```",
                vec![r],
            )
            .build();
        let d = run(&StaleRef, &m, "");
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(d[0].message.contains("deleted in "), "{}", d[0].message);
    }
}
