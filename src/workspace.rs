//! Isolated per-test working directories.
//!
//! [`prepare`] copies a fixture into a fresh, uniquely named directory under
//! the system temp dir, applies [`Transform`]s (e.g. removing the steering
//! under test), and optionally runs `git init` plus one commit. The directory
//! is deleted when the [`Workspace`] is dropped unless it is kept.
//!
//! [`snapshot`] and [`diff`] record which files the agent added, modified, or
//! deleted.
//!
//! # Symlinks
//!
//! - Relative symlinks whose target resolves inside the fixture are kept as
//!   symlinks (they point into the copy, not the source). The link text is
//!   rebuilt from the resolved target, so `../fx/real.md` inside `fx/`
//!   becomes `real.md`.
//! - Absolute symlinks, and relative ones that escape the fixture, are
//!   replaced by real copies of their target, so the agent can never edit the
//!   source fixture (or anything else) through them.
//! - Dangling symlinks are skipped.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::hash::Hasher;
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

use crate::report::ChangeSet;

/// A prepared, isolated working directory for one test run.
#[derive(Debug)]
pub struct Workspace {
    dir: Option<Holder>,
    path: PathBuf,
    keep: bool,
}

#[derive(Debug)]
enum Holder {
    Temp(tempfile::TempDir),
    Slot(SlotDir),
}

/// A deterministic directory `<base>/<name>` held by one run at a time.
///
/// Claude Code caches prompts per working directory (the cwd is part of the system
/// prompt), so repeat runs in the same path can read each other's cache; a fresh random
/// temp dir per run never can. Exclusivity comes from a `<dir>.lock` file created with
/// `create_new` and holding the owner's pid. When the path is held (by a live process, this
/// one included), the next candidate `<name>-2`, `<name>-3`, ... is tried, so concurrent
/// runs never share a directory. A lock whose pid is gone is stale and is taken over.
/// The directory is emptied on acquire and removed on drop (unless kept), with its lock.
#[derive(Debug)]
pub struct SlotDir {
    path: PathBuf,
    lock: PathBuf,
    keep: bool,
}

/// Most candidates [`SlotDir::acquire_in`] tries before giving up.
const SLOT_CANDIDATES: usize = 64;

impl SlotDir {
    /// Acquire `<temp dir>/<name>` (or the first free `<name>-N`).
    pub fn acquire(name: &str) -> Result<SlotDir> {
        Self::acquire_in(&std::env::temp_dir(), name)
    }

    /// Acquire `<base>/<name>` (or the first free `<name>-N`), empty.
    pub fn acquire_in(base: &Path, name: &str) -> Result<SlotDir> {
        fs::create_dir_all(base).with_context(|| format!("Failed to create {}", base.display()))?;
        let base = base.canonicalize().context("Failed to canonicalize temp dir")?;
        for i in 1..=SLOT_CANDIDATES {
            let dir_name = if i == 1 { name.to_string() } else { format!("{name}-{i}") };
            let path = base.join(&dir_name);
            let lock = base.join(format!("{dir_name}.lock"));
            if !take_lock(&lock)? {
                continue;
            }
            let slot = SlotDir { path, lock, keep: false };
            remove_any(&slot.path).with_context(|| format!("Failed to clear {}", slot.path.display()))?;
            fs::create_dir_all(&slot.path).with_context(|| format!("Failed to create {}", slot.path.display()))?;
            return Ok(slot);
        }
        bail!("no free workspace slot for {name} under {} ({SLOT_CANDIDATES} in use)", base.display())
    }

    /// The directory (canonical).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Leave the directory in place on drop (the lock is still released).
    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
    }
}

impl Drop for SlotDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = remove_any(&self.path);
        }
        let _ = fs::remove_file(&self.lock);
    }
}

/// Create `lock` holding our pid. False when a live process holds it; a stale lock (its
/// pid is gone, or unreadable and older than a day) is replaced.
fn take_lock(lock: &Path) -> Result<bool> {
    use std::io::Write as _;
    for _ in 0..2 {
        match fs::OpenOptions::new().write(true).create_new(true).open(lock) {
            Ok(mut f) => {
                write!(f, "{}", std::process::id())?;
                return Ok(true);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let pid = fs::read_to_string(lock).ok().and_then(|s| s.trim().parse::<u32>().ok());
                let stale = match pid {
                    Some(pid) => !pid_alive(pid),
                    None => fs::metadata(lock)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age.as_secs() > 86_400),
                };
                if !stale {
                    return Ok(false);
                }
                let _ = fs::remove_file(lock);
            }
            Err(e) => return Err(e).with_context(|| format!("Failed to create {}", lock.display())),
        }
    }
    Ok(false)
}

fn pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    if cfg!(unix) {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(true)
    } else {
        true
    }
}

impl Workspace {
    /// The workspace root (canonical, e.g. `/private/var/...` on macOS).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the directory will be kept on drop.
    pub fn is_kept(&self) -> bool {
        self.keep
    }

    /// Keep (or stop keeping) the directory after drop.
    pub fn set_keep(&mut self, keep: bool) {
        self.keep = keep;
    }

    /// Keep the directory permanently and return its path.
    pub fn keep(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        match self.dir.take() {
            Some(Holder::Temp(dir)) if self.keep => {
                let _ = dir.keep();
            }
            Some(Holder::Slot(mut slot)) => slot.set_keep(self.keep),
            // Otherwise the holder's own drop removes the directory.
            _ => {}
        }
    }
}

/// A change applied to a fixture copy before the agent runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transform {
    /// Remove the file or directory at this path (relative to the workspace root).
    Remove(PathBuf),
    /// Replace (or create) the file at this path with the given contents.
    Replace(PathBuf, String),
    /// Copy the file or directory tree at `from` (absolute, outside the
    /// workspace) to `to` (relative to the workspace root), replacing
    /// whatever is there. Uses the fixture copy rules: no `.git`, no test
    /// files, symlinks resolved as for the fixture (with `from` as the root).
    CopyIn {
        /// Absolute source path (file or directory).
        from: PathBuf,
        /// Workspace-relative destination.
        to: PathBuf,
    },
}

/// Which workspace files to render, and against what time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateRender {
    /// Globs relative to the workspace root; `None` = every text file.
    pub files: Option<Vec<String>>,
    /// The time placeholders render against (epoch seconds, UTC).
    pub now: i64,
}

/// Options for [`prepare`].
#[derive(Debug, Clone, Default)]
pub struct PrepareOptions {
    /// Test-file glob (`Config.test_pattern`, brace expansion supported).
    /// Files whose name matches are not copied, so the agent can't read the test.
    pub test_pattern: Option<String>,
    /// Files never copied, whatever `test_pattern` says (e.g. the test file
    /// itself and `context[].without` files). Compared after canonicalizing,
    /// so a symlink to an excluded file is skipped too. Paths that don't
    /// exist are ignored.
    pub exclude: Vec<PathBuf>,
    /// Run `git init` and commit the prepared tree.
    pub git_init: bool,
    /// Keep the directory when the [`Workspace`] is dropped.
    pub keep: bool,
    /// Render date placeholders (see [`crate::template`]) in the copied files, after the
    /// transforms and before `git init`.
    pub template: Option<TemplateRender>,
    /// Use the deterministic [`SlotDir`] `<temp dir>/<slot>` instead of a random temp dir,
    /// so repeat runs of one test share a cwd (and Claude Code's prompt cache). Ignored with
    /// `keep`.
    pub slot: Option<String>,
}

/// Copy `fixture` into a fresh temp directory (or the [`PrepareOptions::slot`] directory)
/// and apply `transforms`.
pub fn prepare(fixture: &Path, transforms: &[Transform], opts: &PrepareOptions) -> Result<Workspace> {
    let fixture = fixture
        .canonicalize()
        .with_context(|| format!("Fixture directory not found: {}", fixture.display()))?;
    if !fixture.is_dir() {
        bail!("Fixture is not a directory: {}", fixture.display());
    }

    let (dir, path) = match &opts.slot {
        // A kept workspace gets its own random dir: a later run would clear a slot.
        Some(name) if !opts.keep => {
            let slot = SlotDir::acquire(name)?;
            let path = slot.path().to_path_buf();
            (Holder::Slot(slot), path)
        }
        _ => {
            let dir = tempfile::Builder::new()
                .prefix("aptitude-")
                .tempdir()
                .context("Failed to create temp workspace")?;
            let path = dir
                .path()
                .canonicalize()
                .context("Failed to canonicalize temp workspace")?;
            (Holder::Temp(dir), path)
        }
    };
    let workspace = Workspace {
        dir: Some(dir),
        path,
        keep: opts.keep,
    };

    let filter = CopyFilter {
        test_pattern: opts.test_pattern.as_deref(),
        exclude: opts.exclude.iter().filter_map(|p| p.canonicalize().ok()).collect(),
    };
    copy_fixture(&fixture, workspace.path(), &filter)?;
    for t in transforms {
        apply_transform(workspace.path(), t, &filter)?;
    }
    if let Some(t) = &opts.template {
        crate::template::render_tree(workspace.path(), t.files.as_deref(), t.now)?;
    }
    if opts.git_init {
        git_init(workspace.path())?;
    }
    Ok(workspace)
}

fn is_git_dir(name: &std::ffi::OsStr) -> bool {
    name == ".git"
}

/// Which files [`copy_fixture`] leaves out.
struct CopyFilter<'a> {
    test_pattern: Option<&'a str>,
    /// Canonical paths.
    exclude: Vec<PathBuf>,
}

impl CopyFilter<'_> {
    fn skips(&self, path: &Path) -> bool {
        if self.test_pattern.is_some_and(|p| crate::discovery::matches_pattern(path, p)) {
            return true;
        }
        !self.exclude.is_empty()
            && path.canonicalize().is_ok_and(|c| self.exclude.contains(&c))
    }
}

fn copy_fixture(src: &Path, dst: &Path, filter: &CopyFilter) -> Result<()> {
    let walker = WalkDir::new(src)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| !is_git_dir(e.file_name()));

    for entry in walker {
        let entry = entry.context("Failed to walk fixture")?;
        let rel = entry.path().strip_prefix(src).expect("walk stays under root");
        let target = dst.join(rel);
        let ft = entry.file_type();

        if ft.is_dir() {
            fs::create_dir_all(&target)?;
        } else if ft.is_symlink() {
            copy_symlink(src, entry.path(), &target, filter)?;
        } else if ft.is_file() {
            if filter.skips(entry.path()) {
                continue;
            }
            fs::copy(entry.path(), &target)
                .with_context(|| format!("Failed to copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

fn copy_symlink(root: &Path, link: &Path, target: &Path, filter: &CopyFilter) -> Result<()> {
    let link_target = fs::read_link(link)?;
    let Ok(resolved) = link.canonicalize() else {
        return Ok(()); // dangling: skip
    };
    if !resolved.is_dir() && (filter.skips(link) || filter.skips(&resolved)) {
        return Ok(());
    }

    if link_target.is_relative() {
        if let Some(new_text) = in_tree_link_text(root, link, &resolved) {
            // In-tree relative link: keep it as a link into the copy. The
            // text is rebuilt from the resolved target rather than reused, so
            // a link like `../fx/real.md` (which leaves and re-enters the
            // fixture by name) still resolves inside the copy.
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&new_text, target)?;
                return Ok(());
            }
            #[cfg(not(unix))]
            let _ = new_text;
        }
    }

    // Absolute or out-of-tree: materialize a real copy of the target.
    if resolved.is_dir() {
        for entry in WalkDir::new(&resolved).follow_links(true) {
            let entry = entry.with_context(|| format!("Failed to copy symlinked dir {}", link.display()))?;
            if is_git_dir(entry.file_name()) {
                continue;
            }
            let rel = entry.path().strip_prefix(&resolved).expect("walk stays under root");
            if rel.components().any(|c| c.as_os_str() == ".git") {
                continue;
            }
            let out = target.join(rel);
            if entry.file_type().is_dir() {
                fs::create_dir_all(&out)?;
            } else if !filter.skips(entry.path()) {
                fs::copy(entry.path(), &out)?;
            }
        }
    } else {
        fs::copy(&resolved, target)?;
    }
    Ok(())
}

/// For a link at `link` (under `root`) resolving to `resolved`: when the
/// target is inside `root`, the relative link text that reaches the same
/// file from the link's position, i.e. `../` per directory level of the
/// link's parent followed by the target's root-relative path.
fn in_tree_link_text(root: &Path, link: &Path, resolved: &Path) -> Option<PathBuf> {
    let target_rel = resolved.strip_prefix(root).ok()?;
    let link_parent_rel = link.strip_prefix(root).ok()?.parent().unwrap_or(Path::new(""));
    let mut text = PathBuf::new();
    for _ in link_parent_rel.components() {
        text.push("..");
    }
    text.push(target_rel);
    if text.as_os_str().is_empty() {
        text.push(".");
    }
    Some(text)
}

/// Reject absolute paths and `..` so transforms stay inside the workspace, and empty or
/// `.`-only paths, which would name the workspace root itself.
fn checked_rel(rel: &Path) -> Result<&Path> {
    if !rel.components().any(|c| matches!(c, Component::Normal(_)))
        || rel
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        bail!("Transform path must be relative and inside the workspace: {}", rel.display());
    }
    Ok(rel)
}

/// Remove whatever is at `p` (file, symlink or directory); no-op if absent.
fn remove_any(p: &Path) -> Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p)?,
        Ok(_) => fs::remove_file(p)?,
        Err(_) => {}
    }
    Ok(())
}

fn apply_transform(root: &Path, transform: &Transform, filter: &CopyFilter) -> Result<()> {
    match transform {
        Transform::CopyIn { from, to } => {
            let src = from
                .canonicalize()
                .with_context(|| format!("Context source not found: {}", from.display()))?;
            let dst = root.join(checked_rel(to)?);
            remove_any(&dst)?;
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            if src.is_dir() {
                fs::create_dir_all(&dst)?;
                copy_fixture(&src, &dst, filter)?;
            } else {
                fs::copy(&src, &dst)
                    .with_context(|| format!("Failed to copy {}", src.display()))?;
            }
        }
        Transform::Remove(rel) => {
            let p = root.join(checked_rel(rel)?);
            let meta = fs::symlink_metadata(&p)
                .with_context(|| format!("Context path not found in fixture: {}", rel.display()))?;
            if meta.is_dir() {
                fs::remove_dir_all(&p)?;
            } else {
                fs::remove_file(&p)?;
            }
        }
        Transform::Replace(rel, contents) => {
            let p = root.join(checked_rel(rel)?);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent)?;
            }
            // Don't write through a symlink.
            if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                fs::remove_file(&p)?;
            }
            fs::write(&p, contents)
                .with_context(|| format!("Failed to replace {}", rel.display()))?;
        }
    }
    Ok(())
}

fn git_init(root: &Path) -> Result<()> {
    let run = |args: &[&str]| -> Result<()> {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=aptitude",
                "-c",
                "user.email=aptitude@localhost",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .context("Failed to run git (is it installed?)")?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    };
    run(&["init", "-q"])?;
    run(&["add", "-A"])?;
    run(&["commit", "-q", "--no-verify", "--allow-empty", "-m", "fixture"])
}

// =========================================================================
// Snapshots
// =========================================================================

/// Content hashes of every file under a root, keyed by relative path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    files: BTreeMap<PathBuf, u64>,
}

impl Snapshot {
    /// Number of files recorded.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// True when no files were recorded.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The recorded relative paths, sorted.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.files.keys().map(PathBuf::as_path)
    }
}

/// Hash every file under `root`, skipping `.git` and any path component equal
/// to an entry of `excludes`. Symlinks are not followed (their target path is
/// hashed instead).
pub fn snapshot(root: &Path, excludes: &[String]) -> Result<Snapshot> {
    let mut files = BTreeMap::new();
    let walker = WalkDir::new(root)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name();
            !is_git_dir(name) && !excludes.iter().any(|x| name == x.as_str())
        });
    for entry in walker {
        let entry = entry.context("Failed to walk workspace")?;
        let ft = entry.file_type();
        if ft.is_dir() {
            continue;
        }
        let rel = entry.path().strip_prefix(root).expect("walk stays under root").to_path_buf();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        if ft.is_symlink() {
            hasher.write_u8(1);
            hasher.write(fs::read_link(entry.path())?.as_os_str().as_encoded_bytes());
        } else {
            hasher.write_u8(0);
            let mut reader = BufReader::new(fs::File::open(entry.path())?);
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.write(&buf[..n]);
            }
        }
        files.insert(rel, hasher.finish());
    }
    Ok(Snapshot { files })
}

/// Compare two snapshots. Paths in each list are sorted.
pub fn diff(before: &Snapshot, after: &Snapshot) -> ChangeSet {
    let mut cs = ChangeSet::default();
    for (path, hash) in &after.files {
        match before.files.get(path) {
            None => cs.added.push(path.clone()),
            Some(h) if h != hash => cs.modified.push(path.clone()),
            _ => {}
        }
    }
    for path in before.files.keys() {
        if !after.files.contains_key(path) {
            cs.deleted.push(path.clone());
        }
    }
    cs
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATTERN: &str = "*.aptitude.{yaml,yml}";

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(p.join("CLAUDE.md"), "steer").unwrap();
        fs::create_dir_all(p.join(".claude/skills/x")).unwrap();
        fs::write(p.join(".claude/skills/x/SKILL.md"), "skill").unwrap();
        fs::write(p.join(".env"), "SECRET=1").unwrap();
        fs::create_dir_all(p.join(".git/objects")).unwrap();
        fs::write(p.join(".git/HEAD"), "ref").unwrap();
        fs::create_dir_all(p.join("src")).unwrap();
        fs::write(p.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(p.join("test.aptitude.yaml"), "name: t").unwrap();
        fs::write(p.join("src/other.aptitude.yml"), "name: t").unwrap();
        dir
    }

    fn opts() -> PrepareOptions {
        PrepareOptions {
            test_pattern: Some(PATTERN.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn copies_dotfiles_and_excludes_git_and_tests() {
        let fx = fixture();
        let ws = prepare(fx.path(), &[], &opts()).unwrap();
        let p = ws.path();
        assert_eq!(fs::read_to_string(p.join("CLAUDE.md")).unwrap(), "steer");
        assert!(p.join(".claude/skills/x/SKILL.md").is_file());
        assert!(p.join(".env").is_file());
        assert!(p.join("src/main.rs").is_file());
        assert!(!p.join(".git").exists());
        assert!(!p.join("test.aptitude.yaml").exists());
        assert!(!p.join("src/other.aptitude.yml").exists());
        assert!(p.file_name().unwrap().to_string_lossy().starts_with("aptitude-"));
        assert_eq!(p, p.canonicalize().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn absolute_and_escaping_symlinks_become_copies() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("shared.md"), "outside").unwrap();
        fs::create_dir_all(outside.path().join("dir")).unwrap();
        fs::write(outside.path().join("dir/f.txt"), "in dir").unwrap();

        let fx = fixture();
        let p = fx.path();
        std::os::unix::fs::symlink(outside.path().join("shared.md"), p.join("abs.md")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("dir"), p.join("absdir")).unwrap();
        std::os::unix::fs::symlink("src/main.rs", p.join("rel.rs")).unwrap();
        std::os::unix::fs::symlink("does-not-exist", p.join("dangling")).unwrap();

        let ws = prepare(p, &[], &opts()).unwrap();
        let w = ws.path();
        let abs = fs::symlink_metadata(w.join("abs.md")).unwrap();
        assert!(abs.is_file(), "absolute symlink should be a real file");
        assert_eq!(fs::read_to_string(w.join("abs.md")).unwrap(), "outside");
        assert!(fs::symlink_metadata(w.join("absdir")).unwrap().is_dir());
        assert_eq!(fs::read_to_string(w.join("absdir/f.txt")).unwrap(), "in dir");

        // Editing the copy must not touch the source.
        fs::write(w.join("abs.md"), "edited").unwrap();
        assert_eq!(fs::read_to_string(outside.path().join("shared.md")).unwrap(), "outside");

        // Relative in-tree links stay links, resolving inside the workspace.
        let rel = fs::symlink_metadata(w.join("rel.rs")).unwrap();
        assert!(rel.file_type().is_symlink());
        assert!(w.join("rel.rs").canonicalize().unwrap().starts_with(w));
        assert!(fs::symlink_metadata(w.join("dangling")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn relative_link_leaving_and_reentering_fixture_resolves_in_copy() {
        let outer = tempfile::tempdir().unwrap();
        let fx = outer.path().join("fx");
        fs::create_dir_all(fx.join("sub")).unwrap();
        fs::write(fx.join("real.md"), "real").unwrap();
        std::os::unix::fs::symlink("../fx/real.md", fx.join("link.md")).unwrap();
        std::os::unix::fs::symlink("../../fx/real.md", fx.join("sub/deep.md")).unwrap();

        let ws = prepare(&fx, &[], &opts()).unwrap();
        let w = ws.path();
        for link in ["link.md", "sub/deep.md"] {
            assert!(fs::symlink_metadata(w.join(link)).unwrap().file_type().is_symlink());
            let resolved = w.join(link).canonicalize().expect("link must not dangle");
            assert_eq!(resolved, w.join("real.md"), "{link}");
        }
        // Editing through the link changes the copy, never the source.
        fs::write(w.join("link.md"), "edited").unwrap();
        assert_eq!(fs::read_to_string(fx.join("real.md")).unwrap(), "real");
    }

    #[test]
    fn explicit_excludes_skip_files_regardless_of_pattern() {
        let fx = fixture();
        let p = fx.path();
        fs::write(p.join("my-test.yaml"), "name: t").unwrap();
        fs::write(p.join("STYLE.md"), "style").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("STYLE.md", p.join("style-link.md")).unwrap();
        let opts = PrepareOptions {
            test_pattern: None,
            exclude: vec![p.join("my-test.yaml"), p.join("STYLE.md"), p.join("missing")],
            ..Default::default()
        };
        let ws = prepare(p, &[], &opts).unwrap();
        let w = ws.path();
        assert!(!w.join("my-test.yaml").exists());
        assert!(!w.join("STYLE.md").exists());
        assert!(fs::symlink_metadata(w.join("style-link.md")).is_err());
        assert!(w.join("CLAUDE.md").is_file());
        // With no pattern, other test-looking files are copied.
        assert!(w.join("test.aptitude.yaml").is_file());
    }

    #[test]
    fn transforms_remove_and_replace() {
        let fx = fixture();
        let ws = prepare(
            fx.path(),
            &[
                Transform::Remove("CLAUDE.md".into()),
                Transform::Remove(".claude/skills/x".into()),
                Transform::Replace("src/main.rs".into(), "replaced".into()),
                Transform::Replace("new/dir/file.md".into(), "created".into()),
            ],
            &opts(),
        )
        .unwrap();
        let w = ws.path();
        assert!(!w.join("CLAUDE.md").exists());
        assert!(!w.join(".claude/skills/x").exists());
        assert!(w.join(".claude/skills").is_dir());
        assert_eq!(fs::read_to_string(w.join("src/main.rs")).unwrap(), "replaced");
        assert_eq!(fs::read_to_string(w.join("new/dir/file.md")).unwrap(), "created");
        // Source untouched.
        assert!(fx.path().join("CLAUDE.md").exists());
    }

    #[test]
    fn copy_in_file_and_dir_then_remove_acts_on_copy() {
        let fx = fixture();
        let repo = tempfile::tempdir().unwrap();
        let r = repo.path();
        fs::create_dir_all(r.join("skills/x/refs")).unwrap();
        fs::write(r.join("skills/x/SKILL.md"), "real skill").unwrap();
        fs::write(r.join("skills/x/refs/a.md"), "ref").unwrap();
        fs::create_dir_all(r.join("skills/x/.git")).unwrap();
        fs::write(r.join("skills/x/.git/HEAD"), "ref").unwrap();
        fs::write(r.join("skills/x/t.aptitude.yaml"), "name: t").unwrap();
        fs::write(r.join("ROOT.md"), "root steer").unwrap();

        let ws = prepare(
            fx.path(),
            &[
                Transform::CopyIn { from: r.join("skills/x"), to: ".claude/skills/x".into() },
                Transform::CopyIn { from: r.join("ROOT.md"), to: "CLAUDE.md".into() },
                Transform::CopyIn { from: r.join("ROOT.md"), to: "deep/new/X.md".into() },
            ],
            &opts(),
        )
        .unwrap();
        let p = ws.path();
        assert_eq!(fs::read_to_string(p.join(".claude/skills/x/SKILL.md")).unwrap(), "real skill");
        assert!(p.join(".claude/skills/x/refs/a.md").is_file());
        assert!(!p.join(".claude/skills/x/.git").exists());
        assert!(!p.join(".claude/skills/x/t.aptitude.yaml").exists());
        assert_eq!(fs::read_to_string(p.join("CLAUDE.md")).unwrap(), "root steer");
        assert!(p.join("deep/new/X.md").is_file());

        // Copy then remove/replace (the without-context order) acts on the copy.
        let ws = prepare(
            fx.path(),
            &[
                Transform::CopyIn { from: r.join("skills/x"), to: ".claude/skills/x".into() },
                Transform::Replace(".claude/skills/x/SKILL.md".into(), "edited".into()),
                Transform::Remove(".claude/skills/x/refs".into()),
            ],
            &opts(),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(ws.path().join(".claude/skills/x/SKILL.md")).unwrap(), "edited");
        assert!(!ws.path().join(".claude/skills/x/refs").exists());
        // The source is untouched.
        assert_eq!(fs::read_to_string(r.join("skills/x/SKILL.md")).unwrap(), "real skill");

        assert!(prepare(
            fx.path(),
            &[Transform::CopyIn { from: r.join("nope"), to: "x".into() }],
            &opts()
        )
        .is_err());
        assert!(prepare(
            fx.path(),
            &[Transform::CopyIn { from: r.join("ROOT.md"), to: "../x".into() }],
            &opts()
        )
        .is_err());
    }

    #[test]
    fn transform_errors() {
        let fx = fixture();
        assert!(prepare(fx.path(), &[Transform::Remove("missing.md".into())], &opts()).is_err());
        assert!(prepare(fx.path(), &[Transform::Remove("../x".into())], &opts()).is_err());
        assert!(prepare(fx.path(), &[Transform::Replace("/etc/x".into(), String::new())], &opts()).is_err());
        // `.` or empty names the workspace root: never a transform target.
        for root_like in [".", "", "./."] {
            let copy = Transform::CopyIn { from: fx.path().to_path_buf(), to: root_like.into() };
            assert!(prepare(fx.path(), &[copy], &opts()).is_err(), "{root_like:?}");
            assert!(prepare(fx.path(), &[Transform::Remove(root_like.into())], &opts()).is_err(), "{root_like:?}");
        }
    }

    #[test]
    fn unique_paths_and_drop_semantics() {
        let fx = fixture();
        let a = prepare(fx.path(), &[], &opts()).unwrap();
        let b = prepare(fx.path(), &[], &opts()).unwrap();
        assert_ne!(a.path(), b.path());

        let a_path = a.path().to_path_buf();
        drop(a);
        assert!(!a_path.exists(), "dropped workspace should be deleted");

        let kept = b.keep();
        assert!(kept.exists(), "kept workspace should remain");
        fs::remove_dir_all(&kept).unwrap();

        let mut c = prepare(fx.path(), &[], &PrepareOptions { keep: true, ..opts() }).unwrap();
        assert!(c.is_kept());
        let c_path = c.path().to_path_buf();
        c.set_keep(true);
        drop(c);
        assert!(c_path.exists());
        fs::remove_dir_all(&c_path).unwrap();
    }

    #[test]
    fn slot_dirs_are_deterministic_exclusive_and_cleared() {
        let base = tempfile::tempdir().unwrap();
        let b = base.path().canonicalize().unwrap();
        let a = SlotDir::acquire_in(&b, "s").unwrap();
        assert_eq!(a.path(), b.join("s"));
        fs::write(a.path().join("junk"), "x").unwrap();
        // Held: the next candidate, never the same dir.
        let second = SlotDir::acquire_in(&b, "s").unwrap();
        assert_eq!(second.path(), b.join("s-2"));
        drop(a);
        assert!(!b.join("s").exists() && !b.join("s.lock").exists());
        // Released: the same path again, empty.
        fs::create_dir_all(b.join("s")).unwrap();
        fs::write(b.join("s/stale"), "x").unwrap();
        let again = SlotDir::acquire_in(&b, "s").unwrap();
        assert_eq!(again.path(), b.join("s"));
        assert!(fs::read_dir(again.path()).unwrap().next().is_none(), "slot is emptied on acquire");
        drop(again);
        // A lock left by a dead process is taken over.
        fs::write(b.join("t.lock"), "999999999").unwrap();
        assert_eq!(SlotDir::acquire_in(&b, "t").unwrap().path(), b.join("t"));
    }

    #[test]
    fn slot_workspace_reuses_its_path() {
        let fx = fixture();
        let name = format!("aptitude-slot-test-{}", std::process::id());
        let o = PrepareOptions { slot: Some(name.clone()), ..opts() };
        let a = prepare(fx.path(), &[], &o).unwrap();
        let a_path = a.path().to_path_buf();
        assert!(a_path.ends_with(&name));
        let b = prepare(fx.path(), &[], &o).unwrap();
        assert_ne!(b.path(), a_path, "concurrent runs never share a dir");
        drop(a);
        drop(b);
        assert!(!a_path.exists());
        let c = prepare(fx.path(), &[], &o).unwrap();
        assert_eq!(c.path(), a_path, "a repeat run gets the same cwd");
        drop(c);
        // keep: a random dir, so a later run cannot clear it.
        let k = prepare(fx.path(), &[], &PrepareOptions { keep: true, ..o }).unwrap();
        assert!(!k.path().ends_with(&name));
        fs::remove_dir_all(k.keep()).unwrap();
    }

    #[test]
    fn template_renders_the_copy_not_the_fixture() {
        let fx = fixture();
        fs::write(fx.path().join("rules.log"), "seen {{today-3d|%Y}} {{other}}").unwrap();
        fs::write(fx.path().join("CLAUDE.md"), "as of {{today}}").unwrap();
        let t = TemplateRender { files: Some(vec!["*.log".into()]), now: 0 };
        let ws = prepare(fx.path(), &[], &PrepareOptions { template: Some(t), ..opts() }).unwrap();
        assert_eq!(fs::read_to_string(ws.path().join("rules.log")).unwrap(), "seen 1969 {{other}}");
        assert_eq!(fs::read_to_string(ws.path().join("CLAUDE.md")).unwrap(), "as of {{today}}");
        assert!(fs::read_to_string(fx.path().join("rules.log")).unwrap().contains("{{today-3d"));

        let t = TemplateRender { files: None, now: 0 };
        let ws = prepare(fx.path(), &[], &PrepareOptions { template: Some(t), ..opts() }).unwrap();
        assert_eq!(fs::read_to_string(ws.path().join("CLAUDE.md")).unwrap(), "as of 1970-01-01");
    }

    #[test]
    fn git_init_creates_a_commit() {
        if Command::new("git").arg("--version").output().is_err() {
            eprintln!("git not installed; skipping");
            return;
        }
        let fx = fixture();
        let ws = prepare(fx.path(), &[], &PrepareOptions { git_init: true, ..opts() }).unwrap();
        let out = Command::new("git")
            .arg("-C")
            .arg(ws.path())
            .args(["log", "--format=%s %an"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "fixture aptitude");
        let status = Command::new("git")
            .arg("-C")
            .arg(ws.path())
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(status.stdout.is_empty(), "tree should be clean after commit");
    }

    #[test]
    fn snapshot_diff_added_modified_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(p.join("keep.txt"), "same").unwrap();
        fs::write(p.join("mod.txt"), "before").unwrap();
        fs::write(p.join("gone.txt"), "x").unwrap();
        fs::create_dir_all(p.join("node_modules")).unwrap();
        fs::write(p.join("node_modules/ignored.js"), "1").unwrap();
        fs::create_dir_all(p.join(".git")).unwrap();
        fs::write(p.join(".git/HEAD"), "1").unwrap();
        let excludes = vec!["node_modules".to_string()];

        let before = snapshot(p, &excludes).unwrap();
        assert_eq!(before.len(), 3);

        fs::write(p.join("mod.txt"), "after").unwrap();
        fs::remove_file(p.join("gone.txt")).unwrap();
        fs::create_dir_all(p.join("sub")).unwrap();
        fs::write(p.join("sub/b.txt"), "new").unwrap();
        fs::write(p.join("a.txt"), "new").unwrap();
        fs::write(p.join("node_modules/ignored.js"), "2").unwrap();
        fs::write(p.join(".git/HEAD"), "2").unwrap();

        let after = snapshot(p, &excludes).unwrap();
        let cs = diff(&before, &after);
        assert_eq!(cs.added, vec![PathBuf::from("a.txt"), PathBuf::from("sub/b.txt")]);
        assert_eq!(cs.modified, vec![PathBuf::from("mod.txt")]);
        assert_eq!(cs.deleted, vec![PathBuf::from("gone.txt")]);
        assert_eq!(diff(&after, &after), ChangeSet::default());
    }
}
