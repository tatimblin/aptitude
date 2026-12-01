//! Script rules: a YAML rule definition with `command:`. The command runs via `sh -c` in the
//! repo root, reads `{"model": <SteeringModel>, "config": {"params": ..., "severity": ...}}`
//! as JSON on stdin, and writes one diagnostic per line on stdout as JSON:
//! `{path, line, message, severity?, item_id?, evidence?, fixes?}`.
//!
//! Failures (spawn error, non-zero exit, timeout, malformed output line) never abort the
//! lint: each becomes one error diagnostic under the script rule's name.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::diagnostic::{Ctx, Diagnostic, Edit, Layer, Rule, Severity};

/// Default timeout when neither the definition nor params set `timeout_secs`.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// A rule implemented by an external command.
pub struct ScriptRule {
    name: &'static str,
    description: &'static str,
    layer: Layer,
    severity: Severity,
    command: String,
    timeout_secs: Option<u64>,
    def_path: PathBuf,
}

/// One line of script output.
#[derive(Debug, Deserialize)]
struct ScriptDiag {
    path: PathBuf,
    #[serde(default)]
    line: u32,
    message: String,
    severity: Option<Severity>,
    item_id: Option<String>,
    #[serde(default)]
    evidence: Vec<String>,
    #[serde(default)]
    fixes: Vec<Edit>,
}

impl ScriptRule {
    /// A script rule. `def_path` is the repo-relative file that defined it (the path of
    /// failure diagnostics).
    pub fn new(
        name: &'static str,
        description: &'static str,
        layer: Layer,
        severity: Severity,
        command: String,
        timeout_secs: Option<u64>,
        def_path: PathBuf,
    ) -> Self {
        Self { name, description, layer, severity, command, timeout_secs, def_path }
    }

    /// `script:<command>`, the origin of every diagnostic this rule produces.
    pub fn origin(&self) -> String {
        format!("script:{}", self.command)
    }

    fn failure(&self, message: String) -> Diagnostic {
        Diagnostic {
            rule: self.name.to_string(),
            severity: Severity::Error,
            layer: self.layer,
            origin: self.origin(),
            path: self.def_path.clone(),
            line: 0,
            item_id: None,
            message,
            evidence: Vec::new(),
            fixes: Vec::new(),
        }
    }

    fn timeout(&self, ctx: &Ctx) -> Duration {
        let from_params = ctx.rule.params.get("timeout_secs").and_then(serde_yaml::Value::as_u64);
        Duration::from_secs(from_params.or(self.timeout_secs).unwrap_or(DEFAULT_TIMEOUT_SECS))
    }

    fn run(&self, ctx: &Ctx) -> Result<String, String> {
        let input = serde_json::json!({
            "model": ctx.model,
            "config": {
                "params": serde_json::to_value(&ctx.rule.params).unwrap_or(serde_json::Value::Null),
                "severity": ctx.rule.severity,
            },
        });
        let input = serde_json::to_vec(&input).map_err(|e| format!("cannot encode input: {e}"))?;

        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&self.command)
            .current_dir(ctx.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| format!("failed to start `{}`: {e}", self.command))?;

        // Feed stdin and drain stdout/stderr on threads so a large model or chatty script
        // can't deadlock on a full pipe. Threads are detached: a grandchild that keeps a pipe
        // open must not hang the lint.
        if let Some(mut stdin) = child.stdin.take() {
            std::thread::spawn(move || {
                let _ = stdin.write_all(&input);
            });
        }
        let drain = |pipe: Option<Box<dyn Read + Send>>| {
            let (tx, rx) = mpsc::channel();
            if let Some(mut p) = pipe {
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let _ = p.read_to_end(&mut buf);
                    let _ = tx.send(buf);
                });
            }
            rx
        };
        let out_rx = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
        let err_rx = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));

        let timeout = self.timeout(ctx);
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    kill_group(&mut child);
                    let _ = child.wait();
                    return Err(format!(
                        "`{}` timed out after {}s and was killed",
                        self.command,
                        timeout.as_secs()
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(format!("failed waiting for `{}`: {e}", self.command)),
            }
        };
        let grace = Duration::from_secs(1);
        let stdout = out_rx.recv_timeout(grace).unwrap_or_default();
        if !status.success() {
            let stderr = err_rx.recv_timeout(grace).unwrap_or_default();
            let stderr = String::from_utf8_lossy(&stderr);
            let tail: String = stderr.trim().lines().last().unwrap_or("").to_string();
            let code = status.code().map_or("a signal".to_string(), |c| format!("code {c}"));
            let mut msg = format!("`{}` exited with {code}", self.command);
            if !tail.is_empty() {
                msg.push_str(&format!(": {tail}"));
            }
            return Err(msg);
        }
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }
}

fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-9", &format!("-{}", child.id())])
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

impl Rule for ScriptRule {
    fn name(&self) -> &'static str {
        self.name
    }
    fn layer(&self) -> Layer {
        self.layer
    }
    fn default_severity(&self) -> Severity {
        self.severity
    }
    fn presets(&self) -> &'static [&'static str] {
        &[]
    }
    fn description(&self) -> &'static str {
        self.description
    }
    fn check(&self, ctx: &Ctx) -> Vec<Diagnostic> {
        let stdout = match self.run(ctx) {
            Ok(s) => s,
            Err(msg) => return vec![self.failure(msg)],
        };
        let mut out = Vec::new();
        for (n, line) in stdout.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            match serde_json::from_str::<ScriptDiag>(line) {
                Ok(sd) => out.push(Diagnostic {
                    rule: self.name.to_string(),
                    severity: sd.severity.unwrap_or(ctx.rule.severity),
                    layer: self.layer,
                    origin: self.origin(),
                    path: sd.path,
                    line: sd.line,
                    item_id: sd.item_id,
                    message: sd.message,
                    evidence: sd.evidence,
                    fixes: sd.fixes,
                }),
                Err(e) => out.push(self.failure(format!(
                    "`{}` wrote a malformed line {}: {e}",
                    self.command,
                    n + 1
                ))),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint::RuleConfig;
    use crate::steering::SteeringModel;

    fn check(dir: &std::path::Path, script: &str, params: &str) -> Vec<Diagnostic> {
        std::fs::write(dir.join("rule.sh"), script).unwrap();
        let rule = ScriptRule::new("my-script", "d", Layer::Opinion, Severity::Warning, "sh ./rule.sh".into(), None, ".aptitude/rules/s.yaml".into());
        let model = SteeringModel { version: 1, root: dir.into(), sources: vec![], items: vec![] };
        let rc = RuleConfig {
            severity: Severity::Info,
            params: serde_yaml::from_str(params).unwrap(),
            origin: "x".into(),
        };
        rule.check(&Ctx { model: &model, rule: &rc, root: dir, coverage: None, base: None })
    }

    #[test]
    fn happy_path_reads_stdin_and_fills_defaults() {
        let dir = tempfile::tempdir().unwrap();
        // Echo back what we got on stdin to prove the input shape.
        let script = r#"input=$(cat)
ok=yes
for p in '"model":{' '"params":{"limit":3}' '"severity":"info"'; do
  case "$input" in *"$p"*) ;; *) ok=no;; esac
done
echo "{\"path\":\"CLAUDE.md\",\"line\":3,\"message\":\"stdin $ok\"}"
echo ""
echo '{"path":"a.md","line":1,"message":"m","severity":"error","item_id":"i","evidence":["e"],"fixes":[{"op":"remove","item":"i"}]}'
"#;
        let ds = check(dir.path(), script, "limit: 3");
        assert_eq!(ds.len(), 2, "{ds:?}");
        assert_eq!(ds[0].message, "stdin yes");
        assert_eq!((ds[0].severity, ds[0].line), (Severity::Info, 3));
        assert_eq!(ds[0].origin, "script:sh ./rule.sh");
        assert_eq!(ds[0].rule, "my-script");
        assert_eq!(ds[1].severity, Severity::Error);
        assert_eq!(ds[1].fixes, vec![Edit::Remove { item: "i".into() }]);
        assert_eq!(ds[1].evidence, vec!["e"]);
    }

    #[test]
    fn timeout_kills() {
        let dir = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let ds = check(dir.path(), "sleep 20\n", "timeout_secs: 1");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].severity, Severity::Error);
        assert!(ds[0].message.contains("timed out"), "{}", ds[0].message);
        assert_eq!(ds[0].path, PathBuf::from(".aptitude/rules/s.yaml"));
    }

    #[test]
    fn bad_output_and_exit() {
        let dir = tempfile::tempdir().unwrap();
        let ds = check(dir.path(), "echo 'not json'\necho '{\"path\":\"a\",\"line\":1,\"message\":\"ok\"}'\n", "");
        assert_eq!(ds.len(), 2);
        assert!(ds[0].message.contains("malformed line 1"));
        assert_eq!(ds[1].message, "ok");

        let ds = check(dir.path(), "echo boom >&2\nexit 3\n", "");
        assert_eq!(ds.len(), 1);
        assert!(ds[0].message.contains("code 3") && ds[0].message.contains("boom"), "{}", ds[0].message);
    }
}
