//! `aptitude lint --install-hook` / `--uninstall-hook`: a Claude Code PostToolUse hook that
//! lints steering on write.
//!
//! Install adds, under `hooks.PostToolUse` of `.claude/settings.json` (repo root) or
//! `~/.claude/settings.json` (`--user`), the entry
//! `{"matcher": "Edit|Write|MultiEdit", "hooks": [{"type": "command", "command": "aptitude lint --hook"}]}`.
//! The command is the bare, portable `aptitude lint --hook` when an `aptitude` is on `$PATH`;
//! otherwise it is this binary's absolute path, which only works on this machine. Our entry
//! is recognized by a command whose executable is named `aptitude` (bare or a path) followed
//! by ` lint --hook` (another tool's `x lint --hook` is left alone); re-installing updates its command instead of adding another. Everything else in
//! the file is preserved, including key order. Uninstall (same `--user` choice of file)
//! removes only our hook, plus any containers it leaves empty. A file that isn't valid JSON
//! (or doesn't have the expected shape) is an error and is never written.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde_json::{json, Map, Value};

/// Arguments of the old `aptitude hook` command. A shim for `main.rs` until it drops the
/// `Hook` variant; use `aptitude lint --install-hook` / `--uninstall-hook`.
#[derive(clap::Args, Debug, Clone)]
pub struct HookArgs {
    /// Hook action
    #[command(subcommand)]
    pub cmd: HookCmd,
}

/// Subcommands of the old `aptitude hook` (shim).
#[derive(clap::Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum HookCmd {
    /// Same as `aptitude lint --install-hook [--user]`
    Install {
        /// Install into the user settings (~/.claude/settings.json) instead of the project's
        #[arg(long)]
        user: bool,
    },
    /// Same as `aptitude lint --uninstall-hook [--user]`
    Uninstall {
        /// Remove from the user settings (~/.claude/settings.json) instead of the project's
        #[arg(long)]
        user: bool,
    },
}

/// Run the old `aptitude hook` (shim); returns the exit code.
pub fn run(args: &HookArgs) -> anyhow::Result<i32> {
    match args.cmd {
        HookCmd::Install { user } => run_install(user),
        HookCmd::Uninstall { user } => run_uninstall(user),
    }
}

/// Tools whose writes trigger the hook.
pub const MATCHER: &str = "Edit|Write|MultiEdit";
/// Marker that identifies our hook command.
const MARKER: &str = " lint --hook";

/// What `install` / `uninstall` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A new entry was added.
    Added,
    /// An existing entry's command was changed from this one.
    Updated(String),
    /// The entry was already there with this command.
    Unchanged,
    /// This many hook commands were removed.
    Removed(usize),
    /// There was nothing to remove.
    NotFound,
}

/// `aptitude lint --install-hook [--user]`: add (or update) our hook in the project's
/// `.claude/settings.json`, or the user's with `user`. Returns the exit code.
pub fn run_install(user: bool) -> anyhow::Result<i32> {
    let path = settings_path(user)?;
    let shown = path.display();
    let exe = std::env::current_exe().context("Failed to locate the aptitude executable")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let on_path = find_on_path("aptitude", std::env::var_os("PATH").as_deref());
    let (command, note) = choose_command(&exe, on_path.as_deref());
    match install(&path, &command)? {
        Change::Added => println!("{shown}: added PostToolUse hook ({MATCHER}): {command}"),
        Change::Updated(old) => println!("{shown}: updated PostToolUse hook: {old} -> {command}"),
        _ => println!("{shown}: PostToolUse hook already installed: {command}"),
    }
    if let Some(note) = note {
        println!("note: {note}");
    }
    Ok(0)
}

/// `aptitude lint --uninstall-hook [--user]`: remove our hook from the same file
/// [`run_install`] writes. Returns the exit code.
pub fn run_uninstall(user: bool) -> anyhow::Result<i32> {
    let path = settings_path(user)?;
    let shown = path.display();
    match uninstall(&path)? {
        Change::Removed(n) => println!("{shown}: removed {n} aptitude PostToolUse hook(s)"),
        _ => println!("{shown}: no aptitude hook installed"),
    }
    Ok(0)
}

/// The portable hook command, resolved through `$PATH`.
pub const BARE_COMMAND: &str = "aptitude lint --hook";

/// Pick the hook command. With an `aptitude` on `$PATH` (`on_path`), the bare
/// [`BARE_COMMAND`], which works for everyone sharing the settings file. Otherwise the
/// absolute path of `exe` and a note that it is machine-specific.
pub fn choose_command(exe: &Path, on_path: Option<&Path>) -> (String, Option<String>) {
    if let Some(found) = on_path {
        let same = found.canonicalize().is_ok_and(|f| f == exe);
        let note = (!same).then(|| {
            format!(
                "`aptitude` on PATH is {}, not this binary ({}); the hook will run that one",
                found.display(),
                exe.display()
            )
        });
        return (BARE_COMMAND.to_string(), note);
    }
    (
        hook_command(exe),
        Some(
            "no `aptitude` on PATH: the hook uses this binary's absolute path, which is \
             machine-specific; others sharing this settings file need `aptitude` on their PATH \
             and to re-run `aptitude lint --install-hook`"
                .to_string(),
        ),
    )
}

/// The first executable file named `name` in the `PATH`-style list `path`.
pub fn find_on_path(name: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let names = if cfg!(windows) { vec![format!("{name}.exe")] } else { vec![name.to_string()] };
    std::env::split_paths(path?)
        .find_map(|dir| names.iter().map(|n| dir.join(n)).find(|p| is_executable(p)))
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

/// `.claude/settings.json` at the repo root (nearest `.git` ancestor of the cwd), or
/// `~/.claude/settings.json` when `user`.
pub fn settings_path(user: bool) -> anyhow::Result<PathBuf> {
    let base = if user {
        dirs::home_dir().context("Failed to determine the home directory")?
    } else {
        super::lint::repo_root(&std::env::current_dir()?)
    };
    Ok(base.join(".claude").join("settings.json"))
}

/// The hook command for executable `exe`: `<exe> lint --hook`, the path single-quoted when it
/// contains characters a shell would interpret.
pub fn hook_command(exe: &Path) -> String {
    let s = exe.to_string_lossy();
    let plain = s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+:@%".contains(c));
    let quoted = if plain && !s.is_empty() { s.into_owned() } else { format!("'{}'", s.replace('\'', r"'\''")) };
    format!("{quoted}{MARKER}")
}

/// Is `cmd` a hook command we installed: `<exe> lint --hook` where `<exe>` (possibly
/// single-quoted, as [`hook_command`] writes it) is a file named `aptitude`?
pub fn is_ours(cmd: &str) -> bool {
    let Some(pos) = cmd.find(MARKER) else { return false };
    let exe = cmd[..pos].trim();
    let exe = match exe.strip_prefix('\'').and_then(|e| e.strip_suffix('\'')) {
        Some(inner) => inner.replace(r"'\''", "'"),
        None => exe.to_string(),
    };
    Path::new(&exe).file_name().is_some_and(|n| n == "aptitude" || n == "aptitude.exe")
}

/// Add (or update) our PostToolUse entry in the settings file at `path` with `command`.
/// Creates the file if absent; writes nothing if the result is unchanged.
pub fn install(path: &Path, command: &str) -> anyhow::Result<Change> {
    let mut root = read_settings(path)?;
    let post = post_tool_use(&mut root, path, true)?.expect("created");

    let mut change = None;
    for entry in post.iter_mut() {
        for h in hooks_of(entry) {
            let Some(cmd) = h.get("command").and_then(Value::as_str) else { continue };
            if !is_ours(cmd) {
                continue;
            }
            if cmd != command {
                if !matches!(change, Some(Change::Updated(_))) {
                    change = Some(Change::Updated(cmd.to_string()));
                }
                h["command"] = Value::String(command.to_string());
            } else if change.is_none() {
                change = Some(Change::Unchanged);
            }
        }
    }
    let change = change.unwrap_or_else(|| {
        post.push(json!({
            "matcher": MATCHER,
            "hooks": [{ "type": "command", "command": command }],
        }));
        Change::Added
    });
    if change != Change::Unchanged {
        write_settings(path, &root)?;
    }
    Ok(change)
}

/// Remove our hook commands from the settings file at `path`, and any matcher entry,
/// `PostToolUse` list or `hooks` object left empty by that. Writes nothing if nothing changed.
pub fn uninstall(path: &Path) -> anyhow::Result<Change> {
    if !path.exists() {
        return Ok(Change::NotFound);
    }
    let mut root = read_settings(path)?;
    let Some(post) = post_tool_use(&mut root, path, false)? else {
        return Ok(Change::NotFound);
    };
    let mut removed = 0;
    post.retain_mut(|entry| {
        let Some(hooks) = entry.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|h| !h.get("command").and_then(Value::as_str).is_some_and(is_ours));
        let n = before - hooks.len();
        removed += n;
        !(n > 0 && hooks.is_empty())
    });
    if removed == 0 {
        return Ok(Change::NotFound);
    }
    let obj = root.as_object_mut().expect("checked");
    let hooks = obj["hooks"].as_object_mut().expect("checked");
    if hooks["PostToolUse"].as_array().is_some_and(Vec::is_empty) {
        hooks.shift_remove("PostToolUse");
    }
    if hooks.is_empty() {
        obj.shift_remove("hooks");
    }
    write_settings(path, &root)?;
    Ok(Change::Removed(removed))
}

/// Parse the settings file (absent or blank = `{}`). Must be a JSON object.
fn read_settings(path: &Path) -> anyhow::Result<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("Failed to read {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let v: Value = serde_json::from_str(&text)
        .with_context(|| format!("{} is not valid JSON; not changing it", path.display()))?;
    if !v.is_object() {
        bail!("{} is not a JSON object; not changing it", path.display());
    }
    Ok(v)
}

/// `root.hooks.PostToolUse` as a mutable array, creating the containers when `create`.
/// A present container of the wrong type is an error.
fn post_tool_use<'a>(root: &'a mut Value, path: &Path, create: bool) -> anyhow::Result<Option<&'a mut Vec<Value>>> {
    let obj = root.as_object_mut().expect("read_settings checks");
    if !obj.contains_key("hooks") {
        if !create {
            return Ok(None);
        }
        obj.insert("hooks".into(), Value::Object(Map::new()));
    }
    let Some(hooks) = obj.get_mut("hooks").and_then(Value::as_object_mut) else {
        bail!("{}: `hooks` is not an object; not changing it", path.display());
    };
    if !hooks.contains_key("PostToolUse") {
        if !create {
            return Ok(None);
        }
        hooks.insert("PostToolUse".into(), Value::Array(Vec::new()));
    }
    match hooks.get_mut("PostToolUse").and_then(Value::as_array_mut) {
        Some(a) => Ok(Some(a)),
        None => bail!("{}: `hooks.PostToolUse` is not an array; not changing it", path.display()),
    }
}

/// The inner hook objects of a matcher entry.
fn hooks_of(entry: &mut Value) -> impl Iterator<Item = &mut Value> {
    entry
        .get_mut("hooks")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flat_map(|a| a.iter_mut())
}

/// Pretty-print (2-space indent) with a trailing newline, creating parent directories.
fn write_settings(path: &Path, root: &Value) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(root)? + "\n";
    std::fs::write(path, text).with_context(|| format!("Failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/hook");
    const CMD: &str = "/opt/bin/aptitude lint --hook";

    fn read(p: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    #[test]
    fn command_quoting() {
        assert_eq!(hook_command(Path::new("/opt/bin/aptitude")), CMD);
        assert_eq!(hook_command(Path::new("/My Apps/aptitude")), "'/My Apps/aptitude' lint --hook");
        assert_eq!(hook_command(Path::new("/a'b/apt")), r"'/a'\''b/apt' lint --hook");
    }

    #[test]
    fn install_round_trips_key_order() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        std::fs::copy(format!("{FIXTURES}/settings-unsorted.json"), &p).unwrap();
        let original = std::fs::read_to_string(&p).unwrap();

        assert_eq!(install(&p, BARE_COMMAND).unwrap(), Change::Added);
        let text = std::fs::read_to_string(&p).unwrap();
        let keys: Vec<_> = read(&p).as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["model", "permissions", "hooks", "env"]);
        let pos = |s: &str| text.find(s).unwrap();
        assert!(pos("\"deny\"") < pos("\"allow\""), "{text}");
        assert!(pos("\"ZED\"") < pos("\"ALPHA\""), "{text}");
        assert!(pos("\"PreToolUse\"") < pos("\"PostToolUse\""), "{text}");
        assert!(pos("\"matcher\": \"Bash\"") < pos("\"hooks\": [\n          {\n            \"type\""));

        assert_eq!(uninstall(&p).unwrap(), Change::Removed(1));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);
    }

    #[test]
    fn portable_command_choice() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().canonicalize().unwrap().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let on_path = bin.join("aptitude");
        std::fs::write(&on_path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&on_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_var = std::env::join_paths([dir.path().join("empty"), bin.clone()]).unwrap();
        assert_eq!(find_on_path("aptitude", Some(&path_var)), Some(on_path.clone()));
        assert_eq!(find_on_path("aptitude", Some(std::ffi::OsStr::new(""))), None);
        assert_eq!(find_on_path("aptitude", None), None);

        // Same binary on PATH: bare command, no note.
        assert_eq!(choose_command(&on_path, Some(&on_path)), (BARE_COMMAND.into(), None));
        // A different aptitude on PATH: still bare, with a note naming it.
        let other = Path::new("/opt/bin/aptitude");
        let (cmd, note) = choose_command(other, Some(&on_path));
        assert_eq!(cmd, BARE_COMMAND);
        assert!(note.unwrap().contains(&on_path.display().to_string()));
        // None on PATH: the absolute path, flagged as machine-specific.
        let (cmd, note) = choose_command(other, None);
        assert_eq!(cmd, CMD);
        assert!(note.unwrap().contains("machine-specific"));

        // Both forms are ours: switching between them updates in place.
        assert!(is_ours(BARE_COMMAND) && is_ours(CMD));
        let p = dir.path().join("settings.json");
        assert_eq!(install(&p, CMD).unwrap(), Change::Added);
        assert_eq!(install(&p, BARE_COMMAND).unwrap(), Change::Updated(CMD.into()));
        assert_eq!(install(&p, CMD).unwrap(), Change::Updated(BARE_COMMAND.into()));
        assert_eq!(read(&p)["hooks"]["PostToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(uninstall(&p).unwrap(), Change::Removed(1));
    }

    #[test]
    fn install_into_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".claude/settings.json");
        assert_eq!(install(&p, CMD).unwrap(), Change::Added);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.ends_with("}\n") && text.contains("\n  \"hooks\": {"), "{text}");
        assert_eq!(
            read(&p),
            json!({"hooks": {"PostToolUse": [
                {"matcher": MATCHER, "hooks": [{"type": "command", "command": CMD}]}
            ]}})
        );
        assert_eq!(uninstall(&p).unwrap(), Change::Removed(1));
        assert_eq!(read(&p), json!({}));
        assert_eq!(uninstall(&p).unwrap(), Change::NotFound);
        assert_eq!(uninstall(&dir.path().join("none.json")).unwrap(), Change::NotFound);
    }

    #[test]
    fn install_preserves_existing_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        std::fs::copy(format!("{FIXTURES}/settings-existing.json"), &p).unwrap();
        let original = read(&p);

        assert_eq!(install(&p, CMD).unwrap(), Change::Added);
        let v = read(&p);
        assert_eq!(v["permissions"], original["permissions"]);
        assert_eq!(v["hooks"]["PreToolUse"], original["hooks"]["PreToolUse"]);
        let post = v["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(post.len(), 2);
        assert_eq!(post[0], original["hooks"]["PostToolUse"][0]);
        assert_eq!(post[1]["hooks"][0]["command"], CMD);

        // Same command: nothing written.
        let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
        assert_eq!(install(&p, CMD).unwrap(), Change::Unchanged);
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), mtime);

        // New binary path: updated in place, not duplicated.
        let new = "/usr/local/bin/aptitude lint --hook";
        assert_eq!(install(&p, new).unwrap(), Change::Updated(CMD.into()));
        let v = read(&p);
        assert_eq!(v["hooks"]["PostToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(v["hooks"]["PostToolUse"][1]["hooks"][0]["command"], new);

        // Uninstall restores the original.
        assert_eq!(uninstall(&p).unwrap(), Change::Removed(1));
        assert_eq!(read(&p), original);
    }

    #[test]
    fn uninstall_keeps_sibling_hooks_in_shared_entry() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        let v = json!({"hooks": {"PostToolUse": [{"matcher": "Write", "hooks": [
            {"type": "command", "command": "fmt.sh"},
            {"type": "command", "command": "/x/aptitude lint --hook"}
        ]}]}});
        std::fs::write(&p, v.to_string()).unwrap();
        assert_eq!(uninstall(&p).unwrap(), Change::Removed(1));
        assert_eq!(
            read(&p),
            json!({"hooks": {"PostToolUse": [{"matcher": "Write", "hooks": [{"type": "command", "command": "fmt.sh"}]}]}})
        );
    }

    #[test]
    fn recognizes_only_aptitude_commands() {
        assert!(is_ours(CMD));
        assert!(is_ours("aptitude lint --hook"));
        assert!(is_ours("'/My Apps/aptitude' lint --hook"));
        assert!(is_ours(&hook_command(Path::new("/a'b/aptitude"))));
        assert!(!is_ours("x lint --hook"));
        assert!(!is_ours("/opt/bin/eslint-wrapper lint --hook"));
        assert!(!is_ours("/opt/aptitude/bin/other lint --hook"));
        assert!(!is_ours("/opt/bin/aptitude lint"));

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        let other = json!({"hooks": {"PostToolUse": [{"matcher": "Write", "hooks": [
            {"type": "command", "command": "x lint --hook"}
        ]}]}});
        std::fs::write(&p, other.to_string()).unwrap();
        assert_eq!(uninstall(&p).unwrap(), Change::NotFound);
        assert_eq!(install(&p, CMD).unwrap(), Change::Added);
        let v = read(&p);
        assert_eq!(v["hooks"]["PostToolUse"][0], other["hooks"]["PostToolUse"][0]);
        assert_eq!(v["hooks"]["PostToolUse"][1]["hooks"][0]["command"], CMD);
        assert_eq!(uninstall(&p).unwrap(), Change::Removed(1));
        assert_eq!(read(&p), other);
    }

    #[test]
    fn refuses_invalid_settings() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        std::fs::copy(format!("{FIXTURES}/settings-invalid.json"), &p).unwrap();
        let before = std::fs::read_to_string(&p).unwrap();
        assert!(install(&p, CMD).unwrap_err().to_string().contains("not valid JSON"));
        assert!(uninstall(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before);

        for bad in [r#"[1]"#, r#"{"hooks": []}"#, r#"{"hooks": {"PostToolUse": {}}}"#] {
            std::fs::write(&p, bad).unwrap();
            assert!(install(&p, CMD).is_err(), "{bad}");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), bad);
        }

        std::fs::write(&p, "  \n").unwrap();
        assert_eq!(install(&p, CMD).unwrap(), Change::Added);
    }
}
