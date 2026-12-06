use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum JailError {
    #[error("jail command failed: {0}")]
    CommandFailed(String),
    #[error("jail not found: {0}")]
    NotFound(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("parse error: {0}")]
    Parse(String),
}

/// Parameters passed to `jail -c` or `jail_set(2)`.
#[derive(Debug, Clone)]
pub struct JailParams {
    pub name: String,
    pub path: PathBuf,
    pub hostname: Option<String>,
    pub ip4_addr: Option<String>,
    pub vnet: bool,
    pub persist: bool,
    pub extra: HashMap<String, String>,
}

/// A running jail as reported by `jls`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JailInfo {
    #[serde(deserialize_with = "deserialize_jid")]
    pub jid: i32,
    pub name: String,
    pub path: String,
    #[serde(default, rename = "host.hostname")]
    pub hostname: String,
    #[serde(default)]
    pub ip4: String,
    #[serde(default)]
    pub meta: String,
}

fn deserialize_jid<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Jid {
        Number(i32),
        Text(String),
    }
    match Jid::deserialize(deserializer)? {
        Jid::Number(jid) => Ok(jid),
        Jid::Text(s) => s.parse().map_err(serde::de::Error::custom),
    }
}

/// Low-level jail operations. Shells out to `jail(8)` / `jls(8)` / `jexec(8)`.
pub struct JailSys;

impl JailSys {
    /// Create and start a jail.
    pub fn create(params: &JailParams) -> Result<i32, JailError> {
        let mut args = vec![
            "-i".to_string(),
            "-c".to_string(),
            format!("name={}", params.name),
            format!("path={}", params.path.display()),
            format!(
                "host.hostname={}",
                params.hostname.as_deref().unwrap_or(&params.name)
            ),
        ];

        if let Some(ref ip) = params.ip4_addr {
            args.push(format!("ip4.addr={ip}"));
        }
        if params.vnet {
            args.push("vnet=new".to_string());
        }
        if params.persist {
            args.push("persist".to_string());
        }
        args.push("exec.stop=".to_string());
        args.push("meta=dail".to_string());
        for (k, v) in &params.extra {
            args.push(format!("{k}={v}"));
        }

        let output = std::process::Command::new("jail").args(&args).output()?;

        if !output.status.success() {
            return Err(JailError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        // Parse JID from output
        let stdout = String::from_utf8_lossy(&output.stdout);
        let jid = stdout
            .trim()
            .parse::<i32>()
            .map_err(|e| JailError::Parse(format!("failed to parse JID: {e}, output: {stdout}")))?;

        Ok(jid)
    }

    /// Stop and remove a jail.
    pub fn remove(name: &str) -> Result<(), JailError> {
        let output = std::process::Command::new("jail")
            .args(["-r", name])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("not found") {
                return Err(JailError::NotFound(name.to_string()));
            }
            return Err(JailError::CommandFailed(stderr.to_string()));
        }
        Ok(())
    }

    /// List running jails via `jls --libxo json`.
    pub fn list() -> Result<Vec<JailInfo>, JailError> {
        Self::list_inner(false)
    }

    fn list_inner(include_dying: bool) -> Result<Vec<JailInfo>, JailError> {
        let mut command = std::process::Command::new("jls");
        command.args(["--libxo", "json", "-n", "-q"]);
        if include_dying {
            command.arg("-d");
        }
        let output = command.output()?;

        if !output.status.success() {
            return Err(JailError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        parse_jail_list(&String::from_utf8_lossy(&output.stdout))
    }

    /// jls normally hides dying prisons, which can still hold the root vnode.
    pub fn wait_removed(name: &str, root: &std::path::Path) -> Result<(), JailError> {
        let absent = wait_until_absent(
            51,
            || {
                Ok(Self::list_inner(true)?
                    .iter()
                    .any(|j| j.name == name || std::path::Path::new(&j.path) == root))
            },
            || std::thread::sleep(std::time::Duration::from_millis(200)),
        )?;
        if !absent {
            return Err(JailError::CommandFailed(format!(
                "jail '{name}' is still present or dying after shutdown; root {} cannot be reused yet (inspect jls -d)",
                root.display()
            )));
        }
        Ok(())
    }

    /// Execute a command inside a jail.
    pub fn exec(name: &str, command: &[&str]) -> Result<std::process::ExitStatus, JailError> {
        let status = std::process::Command::new("jexec")
            .arg(name)
            .args(command)
            .status()?;
        Ok(status)
    }

    /// Execute a command inside a jail with stdout/stderr redirected to a log file.
    /// The process is spawned detached (does not block).
    pub fn exec_logged(
        name: &str,
        cmd: &str,
        log_path: &std::path::Path,
        env: &std::collections::HashMap<String, String>,
        workdir: Option<&str>,
    ) -> Result<(), JailError> {
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)?;
        let stderr_file = log_file.try_clone()?;

        let args = build_exec_args(cmd, env, workdir);

        std::process::Command::new("jexec")
            .arg(name)
            .args(&args)
            .stdout(log_file)
            .stderr(stderr_file)
            .stdin(std::process::Stdio::null())
            .spawn()?;

        Ok(())
    }

    /// Execute a command inside a jail with stdout/stderr inherited from the caller.
    /// Blocks until the command exits and returns its ExitStatus.
    pub fn exec_foreground(
        name: &str,
        cmd: &str,
        env: &std::collections::HashMap<String, String>,
        workdir: Option<&str>,
    ) -> Result<std::process::ExitStatus, JailError> {
        let args = build_exec_args(cmd, env, workdir);

        let status = std::process::Command::new("jexec")
            .arg(name)
            .args(&args)
            .status()?;
        Ok(status)
    }

    /// Attach an interactive console to a jail.
    pub fn console(name: &str, shell: &str) -> Result<std::process::ExitStatus, JailError> {
        let status = std::process::Command::new("jexec")
            .arg(name)
            .arg(shell)
            .status()?;
        Ok(status)
    }
}

/// Build `jexec` arguments: `env [PATH=..] [HOME=..] KEY=VALUE.. /bin/sh -c <cmd>`.
/// Injects default PATH/HOME unless the caller set them so toolchains in
/// /usr/local/bin and ~/.cargo/bin resolve. Wraps cmd in `cd <workdir>` if set.
fn build_exec_args(
    cmd: &str,
    env: &std::collections::HashMap<String, String>,
    workdir: Option<&str>,
) -> Vec<String> {
    let mut args = vec!["env".to_string()];
    if !env.contains_key("PATH") {
        args.push("PATH=/sbin:/bin:/usr/sbin:/usr/bin:/usr/local/sbin:/usr/local/bin".to_string());
    }
    if !env.contains_key("HOME") {
        args.push("HOME=/root".to_string());
    }
    for (k, v) in env {
        args.push(format!("{k}={v}"));
    }
    let script = match workdir {
        Some(wd) => format!("cd '{}' && {{ {cmd}; }}", wd.replace('\'', "'\\''")),
        None => cmd.to_string(),
    };
    args.extend(["/bin/sh".to_string(), "-c".to_string(), script]);
    args
}

fn parse_jail_list(stdout: &str) -> Result<Vec<JailInfo>, JailError> {
    if stdout.trim().is_empty() {
        return Ok(Vec::new());
    }
    #[derive(Deserialize)]
    struct JlsOutput {
        #[serde(rename = "jail-information")]
        jail_information: JlsJailInfo,
    }
    #[derive(Deserialize)]
    struct JlsJailInfo {
        #[serde(default)]
        jail: Vec<JailInfo>,
    }
    let parsed: JlsOutput =
        serde_json::from_str(stdout).map_err(|e| JailError::Parse(e.to_string()))?;
    Ok(parsed.jail_information.jail)
}

fn wait_until_absent(
    attempts: usize,
    mut present: impl FnMut() -> Result<bool, JailError>,
    mut wait: impl FnMut(),
) -> Result<bool, JailError> {
    for attempt in 0..attempts.max(1) {
        if !present()? {
            return Ok(true);
        }
        if attempt + 1 < attempts {
            wait();
        }
    }
    Ok(false)
}

#[cfg(test)]
mod jail_list_tests {
    use super::*;
    #[test]
    fn stopped_jail_confirmation_accepts_empty_libxo_containers_and_rejects_bad_output() {
        for stdout in [
            "",
            r#"{"jail-information": {}}"#,
            r#"{"jail-information": {"jail": []}}"#,
        ] {
            assert!(parse_jail_list(stdout).expect("empty jail list").is_empty());
        }
        assert!(parse_jail_list("invalid").is_err());
        assert!(parse_jail_list("{}").is_err());
    }

    #[test]
    fn jid_accepts_both_numeric_and_text_libxo_output() {
        for jid in ["1", "\"1\""] {
            let json = format!(
                r#"{{"jail-information":{{"jail":[{{"jid":{jid},"name":"app","path":"/jails/app/root"}}]}}}}"#
            );
            assert_eq!(parse_jail_list(&json).expect("libxo jid")[0].jid, 1);
        }
    }

    #[test]
    fn shutdown_wait_includes_dying_period_and_has_a_limit() {
        let mut probes = 0;
        let mut waits = 0;
        assert!(
            wait_until_absent(
                4,
                || {
                    probes += 1;
                    Ok(probes < 3)
                },
                || waits += 1
            )
            .expect("shutdown")
        );
        assert_eq!((probes, waits), (3, 2));
        let mut waits = 0;
        assert!(!wait_until_absent(3, || Ok(true), || waits += 1).expect("stuck jail"));
        assert_eq!(waits, 2);
        assert!(
            wait_until_absent(
                3,
                || Err(JailError::Parse("bad jls output".into())),
                || panic!("must not retry failed queries")
            )
            .is_err()
        );
    }
}
