use crate::build::dailfile::{Dailfile, Instruction};
use crate::error::DailError;
use crate::jail::config::JailConfig;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagedService {
    pub name: String,
    pub user: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Accounts {
    pub users: BTreeMap<String, (u32, u32)>,
    pub groups: BTreeMap<String, u32>,
}
impl Accounts {
    pub fn read(root: &Path) -> Result<Self, DailError> {
        let mut accounts = Self::default();
        for line in std::fs::read_to_string(root.join("etc/passwd"))?.lines() {
            let fields: Vec<_> = line.split(':').collect();
            if fields.len() >= 4
                && let (Ok(uid), Ok(gid)) = (fields[2].parse(), fields[3].parse())
            {
                accounts.users.insert(fields[0].to_string(), (uid, gid));
            }
        }
        for line in std::fs::read_to_string(root.join("etc/group"))?.lines() {
            let fields: Vec<_> = line.split(':').collect();
            if fields.len() >= 3
                && let Ok(gid) = fields[2].parse()
            {
                accounts.groups.insert(fields[0].to_string(), gid);
            }
        }
        Ok(accounts)
    }
}

pub(crate) fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !value.starts_with(|c: char| c.is_ascii_digit())
}

pub fn services(dailfile: &Dailfile) -> Result<Vec<ManagedService>, DailError> {
    let mut result = Vec::new();
    for i in &dailfile.instructions {
        if let Instruction::Service {
            name,
            create_user,
            run_user,
            ..
        } = i
        {
            let user = run_user.as_deref().unwrap_or(name);
            if !identifier(name) || !identifier(user) {
                return Err(DailError::Build(
                    "SERVICE names/users must be shell identifiers".into(),
                ));
            }
            if result.iter().any(|s: &ManagedService| s.name == *name) {
                return Err(DailError::Build(format!("duplicate SERVICE {name}")));
            }
            result.push(ManagedService {
                name: name.clone(),
                user: create_user.then(|| user.to_string()),
            });
        }
    }
    Ok(result)
}

pub fn validate_managed(services: &[ManagedService]) -> Result<(), DailError> {
    for service in services {
        if !identifier(&service.name) || service.user.as_deref().is_some_and(|u| !identifier(u)) {
            return Err(DailError::Build("invalid managed SERVICE metadata".into()));
        }
    }
    Ok(())
}

pub fn validate_rebuild(
    old: &[ManagedService],
    accounts: &Accounts,
    new: &[ManagedService],
    uid: Option<u32>,
) -> Result<(), DailError> {
    for svc in new {
        let Some(user) = &svc.user else {
            continue;
        };
        let replaced_user = old
            .iter()
            .any(|s| s.user.is_some() && !new.iter().any(|n| n.user == s.user));
        let renamed = replaced_user && !old.iter().any(|s| s.user.as_ref() == Some(user));
        let changed_id = uid.is_some_and(|id| {
            accounts
                .users
                .get(user)
                .is_some_and(|&(u, g)| (u, g) != (id, id))
                || accounts.groups.get(user).is_some_and(|&g| g != id)
                || accounts
                    .users
                    .iter()
                    .any(|(name, &(u, _))| name != user && u == id)
                || accounts
                    .groups
                    .iter()
                    .any(|(name, &g)| name != user && g == id)
        });
        if renamed || changed_id {
            return Err(DailError::Build(format!(
                "SERVICE {} changes an existing account name or UID/GID; use --recreate",
                svc.name
            )));
        }
    }
    Ok(())
}

pub fn setup_script(svc: &ManagedService, uid: Option<u32>) -> Option<String> {
    let usr = svc.user.as_ref()?;
    let gid_flag = uid.map(|id| format!(" -g {id}")).unwrap_or_default();
    let uid_flag = uid.map(|id| format!(" -u {id}")).unwrap_or_default();
    let validate = uid.map(|id| format!(
        "[ \"$(id -u {usr})\" = {id} ] && [ \"$(id -g {usr})\" = {id} ] && [ \"$(pw groupshow {usr} | cut -d: -f3)\" = {id} ] && "
    )).unwrap_or_default();
    Some(format!(
        "set -e; if ! pw groupshow {usr} >/dev/null 2>&1; then pw groupadd -n {usr}{gid_flag}; fi; \
         if ! pw usershow {usr} >/dev/null 2>&1; then pw useradd {usr} -d /nonexistent{uid_flag} -g {usr} -s /usr/sbin/nologin; fi; \
         {validate}mkdir -p /var/log/{name} && chown {usr}:{usr} /var/log/{name} && chmod 755 /var/log/{name}",
        name = svc.name
    ))
}

pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn write_env(root: &Path, name: &str, env: &HashMap<String, String>) -> Result<(), DailError> {
    let path = root.join(format!("usr/local/etc/dail/{name}.env"));
    if env.is_empty() {
        remove_if_exists(&path)?;
    } else {
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| DailError::Build("invalid environment path".into()))?,
        )?;
        let mut vars: Vec<_> = env.iter().collect();
        vars.sort_by_key(|(k, _)| *k);
        let mut content = String::new();
        for (k, v) in vars {
            if !identifier(k) {
                return Err(DailError::Build(format!("invalid ENV key {k}")));
            }
            content.push_str(&format!("export {k}={}\n", shell_quote(v)));
        }
        std::fs::write(path, content)?;
    }
    Ok(())
}

pub fn remove_if_exists(path: &Path) -> Result<(), DailError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

// Only names recorded by Dail may be removed; other rc.conf lines are preserved.
pub fn clear_managed(root: &Path, old: &[ManagedService]) -> Result<(), DailError> {
    validate_managed(old)?;
    let rc_conf = root.join("etc/rc.conf");
    let content = match std::fs::read_to_string(&rc_conf) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let lines: Vec<_> = content
        .lines()
        .filter(|line| {
            !old.iter().any(|s| {
                line.trim_start()
                    .starts_with(&format!("{}_enable=", s.name))
            })
        })
        .collect();
    std::fs::create_dir_all(root.join("etc"))?;
    std::fs::write(
        rc_conf,
        if lines.is_empty() {
            String::new()
        } else {
            lines.join("\n") + "\n"
        },
    )?;
    for svc in old {
        if !identifier(&svc.name) {
            return Err(DailError::Build("invalid managed SERVICE name".into()));
        }
        remove_if_exists(&root.join("usr/local/etc/rc.d").join(&svc.name))?;
        remove_if_exists(&root.join(format!("usr/local/etc/dail/{}.env", svc.name)))?;
    }
    Ok(())
}

pub fn generate(
    root_path: &Path,
    instruction: &Instruction,
    config: &JailConfig,
) -> Result<(), DailError> {
    if let Instruction::Service {
        name: svc,
        command: svc_command,
        command_args: svc_command_args,
        run_user: svc_user,
        ..
    } = instruction
    {
        let default_user = svc_user.as_deref().unwrap_or(svc.as_str());
        let args_str = svc_command_args.join(" ");
        let default_log = format!("/var/log/{svc}/{svc}.log");
        let svc_log = config.log_file.as_deref().unwrap_or(&default_log);
        let rc_script = format!(
            r#"#!/bin/sh

. /etc/rc.subr

name="{svc}"
rcvar="{svc}_enable"

load_rc_config $name

: ${{{svc}_enable:="NO"}}
: ${{{svc}_user:="{default_user}"}}

pidfile="/var/run/{svc}/{svc}.pid"
command="{svc_command}"
command_args="{args_str}"

start_cmd="${{name}}_start"
stop_cmd="${{name}}_stop"

{svc}_start()
{{
    mkdir -p /var/run/{svc} && chown ${{{svc}_user}} /var/run/{svc}
    if [ -f "/usr/local/etc/dail/{svc}.env" ]; then
        . "/usr/local/etc/dail/{svc}.env"
    fi
    mkdir -p "$(dirname "{svc_log}")" && touch "{svc_log}" && chown "${{{svc}_user}}" "{svc_log}" && chmod 644 "{svc_log}"
    /usr/sbin/daemon -f -p "${{pidfile}}" -u "${{{svc}_user}}" -o "{svc_log}" "${{command}}" ${{command_args}}
}}

{svc}_stop()
{{
    if [ -f "${{pidfile}}" ]; then
        kill `cat "${{pidfile}}"`
    fi
}}

run_rc_command "$1"
"#
        );

        let rc_dir = root_path.join("usr/local/etc/rc.d");
        std::fs::create_dir_all(&rc_dir)?;
        let rc_path = rc_dir.join(svc);
        std::fs::write(&rc_path, rc_script).map_err(|e| {
            DailError::Build(format!("SERVICE {svc}: failed to write rc script: {e}"))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&rc_path, std::fs::Permissions::from_mode(0o755))?;
        }

        let managed = ManagedService {
            name: svc.clone(),
            user: None,
        };
        // Replace rather than append, including legacy duplicate enable lines.
        let rc_conf = root_path.join("etc/rc.conf");
        let previous = match std::fs::read_to_string(&rc_conf) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        let prefix = format!("{svc}_enable=");
        let mut content: String = previous
            .lines()
            .filter(|l| !l.trim_start().starts_with(&prefix))
            .map(|l| format!("{l}\n"))
            .collect();
        content.push_str(&format!("{svc}_enable=\"YES\"\n"));
        std::fs::create_dir_all(root_path.join("etc"))?;
        std::fs::write(rc_conf, content)?;
        write_env(root_path, &managed.name, &config.env)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn svc(name: &str, user: Option<&str>) -> ManagedService {
        ManagedService {
            name: name.into(),
            user: user.map(str::to_string),
        }
    }
    #[test]
    fn regeneration_is_idempotent_updates_env_and_removes_stale_managed_settings() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        std::fs::create_dir_all(root.join("etc")).expect("etc");
        std::fs::write(
            root.join("etc/rc.conf"),
            "sshd_enable=\"YES\"\napp_enable=\"YES\"\napp_enable=\"YES\"\n",
        )
        .expect("rc.conf");
        let recipe = Dailfile::parse("SERVICE app").expect("recipe");
        let mut config = JailConfig::new("different_jail_name".into());
        config.env.insert("VALUE".into(), "old".into());
        generate(root, &recipe.instructions[0], &config).expect("generate");
        config.env.insert("VALUE".into(), "new'$literal".into());
        generate(root, &recipe.instructions[0], &config).expect("regenerate");
        let rc = std::fs::read_to_string(root.join("etc/rc.conf")).expect("rc.conf");
        assert_eq!(rc, "sshd_enable=\"YES\"\napp_enable=\"YES\"\n");
        let env = root.join("usr/local/etc/dail/app.env");
        let env_content = std::fs::read_to_string(&env).expect("env");
        assert!(env_content.contains("new"));
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                ". {}; printf '%s' \"$VALUE\"",
                shell_quote(env.to_str().expect("path"))
            ))
            .output()
            .expect("source env");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "new'$literal");
        config.env.clear();
        generate(root, &recipe.instructions[0], &config).expect("remove env");
        assert!(!env.exists());
        clear_managed(root, &[svc("app", Some("app"))]).expect("clear old service");
        assert!(!root.join("usr/local/etc/rc.d/app").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("etc/rc.conf")).expect("rc.conf"),
            "sshd_enable=\"YES\"\n"
        );
    }
    #[test]
    fn account_changes_require_recreate_before_replacement() {
        let old = vec![svc("app", Some("app"))];
        let mut accounts = Accounts::default();
        accounts.users.insert("app".into(), (2000, 2000));
        accounts.groups.insert("app".into(), 2000);
        assert!(validate_rebuild(&old, &accounts, &old, Some(2000)).is_ok());
        assert!(validate_rebuild(&old, &accounts, &old, None).is_ok());
        assert!(
            validate_rebuild(&old, &accounts, &old, Some(2001))
                .expect_err("uid changed")
                .to_string()
                .contains("--recreate")
        );
        assert!(
            validate_rebuild(&old, &accounts, &[svc("renamed", Some("renamed"))], None).is_err()
        );
        assert!(
            validate_rebuild(&old, &accounts, &[svc("renamed", Some("app"))], Some(2000)).is_ok()
        );
        assert!(
            validate_rebuild(&old, &accounts, &[], None).is_ok(),
            "removing a managed service is supported"
        );
        accounts.groups.insert("app".into(), 2001);
        assert!(validate_rebuild(&old, &accounts, &old, Some(2000)).is_err());
    }
    #[test]
    fn user_setup_is_idempotent_even_when_user_and_group_already_exist() {
        let temp = tempfile::tempdir().expect("tempdir");
        let log = temp.path().join("commands");
        let setup = setup_script(&svc("app", Some("app")), Some(2000)).expect("script");
        // Existing account/group must not short-circuit directory setup (the old
        // mixed &&/|| expression skipped useradd AND log-directory creation).
        let mock = format!(
            "pw() {{ case \"$1\" in groupshow) echo 'app:*:2000:';; usershow) return 0;; *) echo bad >> {}; return 1;; esac; }}; \
             id() {{ echo 2000; }}; mkdir() {{ echo mkdir >> {}; }}; chown() {{ echo chown >> {}; }}; chmod() {{ echo chmod >> {}; }}; ",
            shell_quote(log.to_str().expect("path")),
            shell_quote(log.to_str().expect("path")),
            shell_quote(log.to_str().expect("path")),
            shell_quote(log.to_str().expect("path"))
        );
        for _ in 0..2 {
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{mock}{setup}"))
                .status()
                .expect("script");
            assert!(status.success());
        }
        assert_eq!(
            std::fs::read_to_string(log).expect("commands"),
            "mkdir\nchown\nchmod\nmkdir\nchown\nchmod\n"
        );
    }
}
