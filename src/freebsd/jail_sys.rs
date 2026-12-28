use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

// TCP credentials can keep a removed prison alive through TIME_WAIT (often
// 2 * net.inet.tcp.msl). A short process-exit timeout does not cover that phase.
const JAIL_RELEASE_TIMEOUT: Duration = Duration::from_secs(120);
const JAIL_RELEASE_POLL: Duration = Duration::from_millis(200);
// Grace for services to shut down on SIGTERM before SIGKILL is sent.
const JAIL_TERM_GRACE: Duration = Duration::from_secs(10);
const JAIL_TERM_POLL: Duration = Duration::from_millis(200);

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

    /// PIDs of all processes inside a jail via `ps -o pid= -J <jid>`.
    pub fn jail_pids(jid: i32) -> Vec<i32> {
        std::process::Command::new("ps")
            .args(["-o", "pid=", "-J", &jid.to_string()])
            .output()
            .map(|o| parse_pid_list(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    }

    /// Stop all processes of a jail by name: SIGTERM, then SIGKILL for survivors.
    ///
    /// `jail -r` cannot remove a prison with live processes, so without this
    /// step stop would only wait for the jail to disappear on its own.
    /// Dying jails are included: their processes can still hold the root vnode.
    /// Returns the number of processes signalled.
    pub fn terminate_jail(name: &str) -> Result<usize, JailError> {
        let jid = Self::list_inner(true)?
            .iter()
            .find(|j| j.name == name)
            .map(|j| j.jid);
        Ok(match jid {
            Some(jid) => Self::terminate_processes(jid),
            None => 0,
        })
    }

    /// SIGTERM all processes of a jail, wait the grace period, then SIGKILL
    /// whatever ignored SIGTERM. Returns the number of processes signalled.
    pub fn terminate_processes(jid: i32) -> usize {
        let pids = Self::jail_pids(jid);
        if pids.is_empty() {
            return 0;
        }

        // SAFETY: kill(2) by PID on the host; dail runs as root and jail
        // processes belong to this host. ESRCH for exited processes is fine.
        for pid in &pids {
            unsafe { libc::kill(*pid, libc::SIGTERM) };
        }

        let started = Instant::now();
        while !Self::jail_pids(jid).is_empty() && started.elapsed() < JAIL_TERM_GRACE {
            std::thread::sleep(JAIL_TERM_POLL);
        }

        let survivors = Self::jail_pids(jid);
        if !survivors.is_empty() {
            tracing::warn!(
                "jail {jid}: {} process(es) ignored SIGTERM, sending SIGKILL",
                survivors.len()
            );
            // SAFETY: same as above — kill(2) by PID as host root.
            for pid in &survivors {
                unsafe { libc::kill(*pid, libc::SIGKILL) };
            }
        }
        pids.len()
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

    pub fn wait_removed(
        name: &str,
        root: &std::path::Path,
        storage: &crate::jail::config::StorageKind,
    ) -> Result<(), JailError> {
        let started = Instant::now();
        let mut next_notice = Duration::ZERO;
        let absent = wait_until_absent(
            JAIL_RELEASE_TIMEOUT,
            || {
                let elapsed = started.elapsed();
                let present =
                    shutdown_pending(name, root, storage, Self::list_inner, host_processes)?;
                if present && elapsed >= next_notice {
                    tracing::info!(
                        "Waiting for jail '{}' to shut down ({}s / {}s)",
                        name,
                        elapsed.as_secs(),
                        JAIL_RELEASE_TIMEOUT.as_secs()
                    );
                    next_notice = elapsed + Duration::from_secs(10);
                }
                Ok(present)
            },
            std::thread::sleep,
            || started.elapsed(),
        )?;
        if !absent {
            let mut message = format!(
                "jail '{name}' is still present or dying after {} seconds; root {} cannot be reused yet",
                JAIL_RELEASE_TIMEOUT.as_secs(),
                root.display()
            );
            let diagnostics = Self::release_diagnostics(name, root);
            if !diagnostics.is_empty() {
                message.push_str("\nshutdown diagnostics:");
                for line in diagnostics {
                    message.push('\n');
                    message.push_str(&line);
                }
            }
            return Err(JailError::CommandFailed(message));
        }
        Ok(())
    }

    /// Best-effort view of what keeps a removed prison alive, collected on
    /// release timeout: live processes in the dying jid and TCP sockets that
    /// still reference the jail address.
    fn release_diagnostics(name: &str, root: &std::path::Path) -> Vec<String> {
        let mut out = Vec::new();
        let matching = match Self::list_inner(true) {
            Ok(jails) => jails
                .into_iter()
                .filter(|j| j.name == name || std::path::Path::new(&j.path) == root)
                .collect::<Vec<_>>(),
            Err(e) => {
                out.push(format!("jls -d failed: {e}"));
                return out;
            }
        };
        if matching.is_empty() {
            out.push(
                "jls -d shows no matching prison (it was released right after the timeout)"
                    .to_string(),
            );
            return out;
        }
        for jail in &matching {
            out.push(format!(
                "jls -d: jid {} name '{}' path {}",
                jail.jid, jail.name, jail.path
            ));
            match host_processes() {
                Ok(rows) => {
                    let pids: Vec<_> = rows
                        .iter()
                        .filter(|(jid, _)| *jid == jail.jid)
                        .map(|(_, pid)| *pid)
                        .collect();
                    out.push(format!("  process IDs from host ps: {pids:?}"));
                }
                Err(e) => out.push(format!("  host ps failed: {e}")),
            }
        }
        // TCP sockets referencing the jail address; for alias networks that is
        // the shared host address, so treat the count as an upper bound.
        // Non-address values (e.g. "inherit" for inherit networks) carry no
        // sockets to look up and are skipped.
        let ips: Vec<&str> = matching
            .iter()
            .map(|j| j.ip4.as_str())
            .filter(|ip| !ip.is_empty() && ip.starts_with(|c: char| c.is_ascii_digit()))
            .collect();
        if ips.is_empty() {
            out.push(
                "  no jail IPv4 address to check (inherit network?); socket check skipped"
                    .to_string(),
            );
            return out;
        }
        match std::process::Command::new("netstat")
            .args(["-an", "-f", "inet"])
            .output()
        {
            Ok(output) if output.status.success() => {
                let text = String::from_utf8_lossy(&output.stdout);
                for ip in ips {
                    let total = text.lines().filter(|l| l.contains(ip)).count();
                    let time_wait = text
                        .lines()
                        .filter(|l| l.contains(ip) && l.contains("TIME_WAIT"))
                        .count();
                    out.push(format!(
                        "  TCP sockets involving {ip}: {total} total, {time_wait} TIME_WAIT (alias networks share the host address)"
                    ));
                }
            }
            Ok(output) => out.push(format!(
                "  netstat failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(e) => out.push(format!("  netstat failed: {e}")),
        }
        out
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

// A dying prison can outlive its processes and the dataset mounted at
// its recorded path. ZFS handles the actual unmount at destroy/publication.
fn shutdown_pending(
    name: &str,
    root: &std::path::Path,
    storage: &crate::jail::config::StorageKind,
    list: impl Fn(bool) -> Result<Vec<JailInfo>, JailError>,
    processes: impl FnOnce() -> Result<Vec<(i32, i32)>, JailError>,
) -> Result<bool, JailError> {
    let matches = |j: &JailInfo| j.name == name || std::path::Path::new(&j.path) == root;
    let all = list(true)?;
    let mut matching = all.iter().filter(|j| matches(j)).peekable();
    if matching.peek().is_none() {
        return Ok(false);
    }
    if *storage != crate::jail::config::StorageKind::Zfs || list(false)?.iter().any(matches) {
        return Ok(true);
    }
    let rows = processes()?;
    Ok(matching.any(|j| rows.iter().any(|(jid, _)| *jid == j.jid)))
}

// ps -J resolves only live jails. Read numeric JIDs directly on the host.
fn host_processes() -> Result<Vec<(i32, i32)>, JailError> {
    let output = std::process::Command::new("ps")
        .args(["-ax", "-o", "jid=", "-o", "pid="])
        .output()?;
    if !output.status.success() {
        return Err(JailError::CommandFailed(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    parse_host_processes(&String::from_utf8_lossy(&output.stdout))
}

fn parse_host_processes(stdout: &str) -> Result<Vec<(i32, i32)>, JailError> {
    if stdout.trim().is_empty() {
        return Err(JailError::Parse("empty host process list".into()));
    }
    stdout
        .lines()
        .map(|line| {
            let mut fields = line.split_whitespace();
            let mut number = || {
                fields
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| JailError::Parse(format!("invalid host ps row: {line}")))
            };
            Ok((number()?, number()?))
        })
        .collect()
}

fn parse_pid_list(stdout: &str) -> Vec<i32> {
    stdout
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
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
    timeout: Duration,
    mut present: impl FnMut() -> Result<bool, JailError>,
    mut wait: impl FnMut(Duration),
    mut elapsed: impl FnMut() -> Duration,
) -> Result<bool, JailError> {
    loop {
        if !present()? {
            return Ok(true);
        }
        let remaining = timeout.saturating_sub(elapsed());
        if remaining.is_zero() {
            return Ok(false);
        }
        wait(JAIL_RELEASE_POLL.min(remaining));
    }
}

#[cfg(test)]
mod jail_list_tests {
    use super::*;
    #[cfg(target_os = "freebsd")]
    #[test]
    fn host_ps_reports_current_process_with_numeric_jid() {
        let rows = host_processes().expect("FreeBSD ps output");
        assert!(
            rows.iter()
                .any(|&(_, pid)| pid == std::process::id() as i32)
        );
    }

    #[test]
    fn zfs_waits_for_live_jails_and_processes_but_allows_empty_dying_prisons() {
        use crate::jail::config::StorageKind;
        let check = |storage, live, ps: &str| {
            shutdown_pending(
                "app",
                std::path::Path::new("/root"),
                &storage,
                |include_dying| {
                    if include_dying || live {
                        parse_jail_list(
                            r#"{"jail-information":{"jail":[{"jid":160,"name":"old","path":"/root"},{"jid":161,"name":"app","path":"/other"}]}}"#,
                        )
                    } else {
                        Ok(vec![])
                    }
                },
                || parse_host_processes(ps),
            )
        };
        assert!(!check(StorageKind::Zfs, false, " 0 1\n 162 44").expect("dying"));
        assert!(check(StorageKind::Zfs, true, "").expect("live"));
        assert!(check(StorageKind::Zfs, false, "160 22").expect("root"));
        assert!(check(StorageKind::Zfs, false, "161 23").expect("name"));
        assert!(check(StorageKind::Zfs, false, "bad").is_err());
        assert!(check(StorageKind::Zfs, false, "").is_err());
        assert!(check(StorageKind::Directory, false, "").expect("directory"));
    }

    #[test]
    fn pid_list_ignores_headers_and_blank_lines() {
        assert_eq!(parse_pid_list("  123\n\n456\n"), vec![123, 456]);
        assert!(parse_pid_list("").is_empty());
        assert!(parse_pid_list("no numbers here").is_empty());
    }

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
        use std::cell::Cell;
        let clock = Cell::new(Duration::ZERO);
        let mut probes = 0;
        let mut waits = 0;
        assert!(
            wait_until_absent(
                JAIL_RELEASE_TIMEOUT,
                || {
                    probes += 1;
                    Ok(probes < 3)
                },
                |delay| {
                    waits += 1;
                    clock.set(clock.get() + delay);
                },
                || clock.get(),
            )
            .expect("shutdown")
        );
        assert_eq!((probes, waits), (3, 2));
        clock.set(Duration::ZERO);
        assert!(
            !wait_until_absent(
                JAIL_RELEASE_TIMEOUT,
                || Ok(true),
                |delay| clock.set(clock.get() + delay),
                || clock.get()
            )
            .expect("stuck jail")
        );
        assert_eq!(clock.get(), JAIL_RELEASE_TIMEOUT);
        assert!(
            wait_until_absent(
                JAIL_RELEASE_TIMEOUT,
                || Err(JailError::Parse("bad jls output".into())),
                |_| panic!("must not retry failed queries"),
                || Duration::ZERO,
            )
            .is_err()
        );
    }

    #[test]
    fn shutdown_wait_allows_network_references_to_outlive_the_old_ten_second_limit() {
        use std::cell::Cell;
        for seconds in [20, 65] {
            let clock = Cell::new(Duration::ZERO);
            let network_release = Duration::from_secs(seconds);
            assert!(
                wait_until_absent(
                    JAIL_RELEASE_TIMEOUT,
                    || Ok(clock.get() < network_release),
                    |delay| clock.set(clock.get() + delay),
                    || clock.get()
                )
                .expect("network references released")
            );
            assert_eq!(clock.get(), network_release);
        }
    }
}
