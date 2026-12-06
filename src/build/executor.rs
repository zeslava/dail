use crate::build::cache::{BuildCache, Metadata};
use crate::build::dailfile::{Dailfile, Instruction};
use crate::build::service::{self, Accounts, ManagedService};
use crate::error::DailError;
use crate::freebsd::mount::NullfsMount;
use crate::jail::config::{GlobalConfig, JailConfig, MountSpec, PortMapping, StorageKind};
use crate::jail::lifecycle::{JailLifecycle, validate_jail_name};
use crate::storage::zfs_backend::ZfsBackend;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMode {
    Full,
    Fast,
}

pub struct PreparedBuild {
    pub config: JailConfig,
    pub services: Vec<ManagedService>,
    copies: Vec<Vec<PathBuf>>,
    cli_workdir: Option<String>,
    cli_env: std::collections::HashMap<String, String>,
}

pub struct BuildExecutor;
impl BuildExecutor {
    /// All input checks happen before the caller removes an existing jail.
    pub fn prepare(
        dailfile: &Dailfile,
        name: &str,
        cli_config: Option<&JailConfig>,
        context_dir: &Path,
        global: &GlobalConfig,
    ) -> Result<PreparedBuild, DailError> {
        validate_jail_name(name)?;
        let services = service::services(dailfile)?;
        let mut copies = Vec::new();
        for instruction in &dailfile.instructions {
            copies.push(if let Instruction::Copy { source, .. } = instruction {
                resolve_copy(source, context_dir)?
            } else {
                Vec::new()
            });
        }
        let mut jail_config = JailConfig::new(name.to_string());
        jail_config.jail_type = cli_config.map(|c| c.jail_type).unwrap_or_default();

        let has_cli_ports = cli_config.is_some_and(|c| !c.ports.is_empty());

        tracing::debug!("Processing instructions...");
        for instruction in &dailfile.instructions {
            match instruction {
                Instruction::From { release } => {
                    jail_config.base = Some(release.clone());
                }
                Instruction::Param { key, value } => {
                    if key == "persist" {
                        jail_config.persist = value == "true";
                    } else {
                        jail_config.params.insert(key.clone(), value.clone());
                    }
                }
                Instruction::Mount {
                    source,
                    destination,
                    readonly,
                } => {
                    jail_config.mounts.push(MountSpec {
                        source: source.into(),
                        destination: destination.into(),
                        readonly: *readonly,
                        fs_type: "nullfs".to_string(),
                    });
                }
                Instruction::Env { key, value } => {
                    tracing::info!("ENV {}={}", key, value);
                    jail_config.env.insert(key.clone(), value.clone());
                }
                Instruction::Cmd { command } => {
                    jail_config.cmd = Some(command.clone());
                }
                Instruction::Workdir { path } => {
                    jail_config.workdir = Some(path.clone());
                }
                Instruction::Log { path } => {
                    jail_config.log_file = Some(path.clone());
                }
                Instruction::Expose {
                    host_port,
                    jail_port,
                    proto,
                } if !has_cli_ports => {
                    jail_config.ports.push(PortMapping {
                        host_ip: None,
                        host_port: *host_port,
                        jail_port: *jail_port,
                        proto: proto.clone(),
                    });
                }
                _ => {}
            }
        }

        // SERVICE provides the default command.
        let service_name = services.first().map(|s| s.name.clone());

        // SERVICE sets default CMD and persist if no explicit CMD was given
        if let Some(ref svc) = service_name {
            let has_explicit_cmd = dailfile
                .instructions
                .iter()
                .any(|i| matches!(i, Instruction::Cmd { .. }));
            if !has_explicit_cmd {
                jail_config.cmd = Some(format!("service {svc} start"));
            }
            jail_config.persist = true;
        }

        if jail_config.base.is_none() {
            jail_config.base = cli_config
                .and_then(|c| c.base.clone())
                .or_else(|| Some(global.default_base.clone()));
        }

        // CLI args override .dail file (network, hostname, mounts from CLI take precedence)
        if let Some(cli) = cli_config {
            jail_config.network = cli.network.clone();
            jail_config.params.extend(cli.params.clone());
            jail_config.limits = cli.limits.clone();
            if cli.hostname.is_some() {
                jail_config.hostname = cli.hostname.clone();
            }
            jail_config.mounts.extend(cli.mounts.iter().cloned());
            // auto_remove is applied after build completes, not during build phase
            jail_config.ports.extend(cli.ports.iter().cloned());
            jail_config
                .env
                .extend(cli.env.iter().map(|(k, v)| (k.clone(), v.clone())));
            if cli.service_uid.is_some() {
                jail_config.service_uid = cli.service_uid;
            }
            if cli.workdir.is_some() {
                jail_config.workdir = cli.workdir.clone();
            }
        }

        for key in jail_config.env.keys() {
            if !service::identifier(key) {
                return Err(DailError::Build(format!("invalid ENV key {key}")));
            }
        }
        Ok(PreparedBuild {
            config: jail_config,
            services,
            copies,
            cli_workdir: cli_config.and_then(|c| c.workdir.clone()),
            cli_env: cli_config.map(|c| c.env.clone()).unwrap_or_default(),
        })
    }

    pub fn build(
        lifecycle: &mut JailLifecycle,
        dailfile: &Dailfile,
        name: &str,
        cli_config: Option<&JailConfig>,
        context_dir: &Path,
    ) -> Result<(), DailError> {
        let prepared = Self::prepare(
            dailfile,
            name,
            cli_config,
            context_dir,
            lifecycle.global_config(),
        )?;
        Self::execute(lifecycle, dailfile, prepared, None)
    }

    pub fn execute(
        lifecycle: &mut JailLifecycle,
        dailfile: &Dailfile,
        prepared: PreparedBuild,
        cached: Option<&Metadata>,
    ) -> Result<(), DailError> {
        let name = prepared.config.name.clone();
        let mode = if cached.is_some() {
            BuildMode::Fast
        } else {
            BuildMode::Full
        };
        let global = lifecycle.global_config().clone();
        let cache = BuildCache::new(&global, &name)?;
        if global.storage_backend == StorageKind::Zfs
            && let Err(e) = cache.recover()
        {
            tracing::warn!("Cache recovery: {e}");
        }
        let state = match cached {
            Some(metadata) => lifecycle.create_cached(prepared.config.clone(), metadata)?,
            None => lifecycle.create(prepared.config.clone())?,
        };
        let root = state.root_path;
        // Always start the build jail: SERVICE-only recipes also need user setup.
        lifecycle.start_for_build(&name)?;
        let mut mounts = BuildMounts::default();
        let result = (|| {
            if mode == BuildMode::Full {
                let host_pkg = Path::new("/usr/local/sbin/pkg-static");
                if host_pkg.exists() {
                    let dir = root.join("usr/local/sbin");
                    std::fs::create_dir_all(&dir)?;
                    std::fs::copy(host_pkg, dir.join("pkg-static"))?;
                    if !dir.join("pkg").exists() {
                        std::fs::hard_link(dir.join("pkg-static"), dir.join("pkg"))?;
                    }
                }
                mounts.mount(&global.pkg_cache_dir(), &root.join("var/cache/pkg"))?;
                mounts.mount(&global.pkg_repos_dir(), &root.join("var/db/pkg/repos"))?;
            }
            if let Some(metadata) = cached {
                service::clear_managed(&root, &metadata.services)?;
            }
            for svc in &prepared.services {
                if let Some(script) = service::setup_script(svc, prepared.config.service_uid) {
                    exec_checked(lifecycle, &name, &script)?;
                }
            }
            let mut runner = JailRunner {
                lifecycle,
                name: &name,
                root: &root,
                prepared: &prepared,
                env: prepared.cli_env.clone(),
            };
            apply_instructions(dailfile, mode, prepared.cli_workdir.clone(), &mut runner)
        })();
        // Every path, including partial setup errors, tears down mounts and stops the jail.
        let unmount_result = mounts.finish();
        let stop_result = lifecycle.stop(&name);
        result?;
        unmount_result?;
        stop_result?;
        if mode == BuildMode::Full && global.storage_backend == StorageKind::Zfs {
            if crate::freebsd::jail_sys::JailSys::list()?
                .iter()
                .any(|j| j.name == name)
            {
                return Err(DailError::Build(format!(
                    "build jail '{name}' remains in the kernel; refusing to publish cache"
                )));
            }
            ensure_unmounted(&root)?;
            let state = lifecycle
                .get(&name)
                .ok_or_else(|| DailError::JailNotFound(name.clone()))?;
            let dataset = ZfsBackend::root_dataset(&global, state)?;
            cache.publish(
                &prepared.config,
                &dataset,
                &root,
                prepared.services,
                Accounts::read(&root)?,
            )?;
        }
        Ok(())
    }
}

fn resolve_copy(source: &str, context: &Path) -> Result<Vec<PathBuf>, DailError> {
    let path = if Path::new(source).is_absolute() {
        PathBuf::from(source)
    } else {
        context.join(source)
    };
    let sources = if source.contains(['*', '?', '[']) {
        glob::glob(&path.to_string_lossy())
            .map_err(|e| DailError::Build(format!("COPY invalid glob: {e}")))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| DailError::Build(format!("COPY glob: {e}")))?
    } else {
        vec![path]
    };
    if sources.is_empty() {
        return Err(DailError::Build(format!("COPY: no files match {source}")));
    }
    for path in &sources {
        check_readable(path)?;
    }
    Ok(sources)
}
fn check_readable(path: &Path) -> Result<(), DailError> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|e| DailError::Build(format!("COPY {}: {e}", path.display())))?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            check_readable(&entry?.path())?;
        }
    } else {
        std::fs::File::open(path)
            .map_err(|e| DailError::Build(format!("COPY {}: {e}", path.display())))?;
    }
    Ok(())
}

trait InstructionRunner {
    fn env(&mut self, key: &str, value: &str);
    fn run(&mut self, command: &str, workdir: Option<&str>) -> Result<(), DailError>;
    fn copy(
        &mut self,
        index: usize,
        source: &str,
        destination: &str,
        chown: Option<&str>,
    ) -> Result<(), DailError>;
    fn service(&mut self, instruction: &Instruction) -> Result<(), DailError>;
}
fn apply_instructions(
    dailfile: &Dailfile,
    mode: BuildMode,
    mut workdir: Option<String>,
    runner: &mut impl InstructionRunner,
) -> Result<(), DailError> {
    let cli_workdir = workdir.is_some();
    for (index, instruction) in dailfile.instructions.iter().enumerate() {
        match instruction {
            Instruction::Env { key, value } => runner.env(key, value),
            Instruction::Workdir { path } if !cli_workdir => workdir = Some(path.clone()),
            Instruction::Run { command } if mode == BuildMode::Full => {
                runner.run(command, workdir.as_deref())?
            }
            Instruction::Copy {
                source,
                destination,
                chown,
            } => runner.copy(index, source, destination, chown.as_deref())?,
            Instruction::Service { .. } => runner.service(instruction)?,
            _ => {}
        }
    }
    Ok(())
}
struct JailRunner<'a> {
    lifecycle: &'a JailLifecycle,
    name: &'a str,
    root: &'a Path,
    prepared: &'a PreparedBuild,
    env: std::collections::HashMap<String, String>,
}
impl InstructionRunner for JailRunner<'_> {
    fn env(&mut self, key: &str, value: &str) {
        if !self.prepared.cli_env.contains_key(key) {
            self.env.insert(key.into(), value.into());
        }
    }
    fn run(&mut self, command: &str, workdir: Option<&str>) -> Result<(), DailError> {
        let command = match workdir {
            Some(wd) => format!("cd {} && {{ {command}; }}", service::shell_quote(wd)),
            None => command.to_string(),
        };
        let mut vars: Vec<_> = self.env.iter().collect();
        vars.sort_by_key(|(k, _)| *k);
        let env: String = vars
            .iter()
            .map(|(k, v)| format!("{} ", service::shell_quote(&format!("{k}={v}"))))
            .collect();
        exec_checked(
            self.lifecycle,
            self.name,
            &format!("env {env}/bin/sh -c {}", service::shell_quote(&command)),
        )
    }
    fn copy(
        &mut self,
        index: usize,
        source: &str,
        destination: &str,
        chown: Option<&str>,
    ) -> Result<(), DailError> {
        let base = self.root.join(destination.trim_start_matches('/'));
        let glob = source.contains(['*', '?', '[']);
        for src in &self.prepared.copies[index] {
            let dst = if glob || destination.ends_with('/') || base.is_dir() && src.is_file() {
                std::fs::create_dir_all(&base)?;
                base.join(
                    src.file_name()
                        .ok_or_else(|| DailError::Build("COPY invalid filename".into()))?,
                )
            } else {
                base.clone()
            };
            copy_path(src, &dst)?;
        }
        let owner = chown.map(str::to_string).or_else(|| {
            self.prepared.services.first().map(|s| {
                let user = s.user.as_deref().unwrap_or(&s.name);
                format!("{user}:{user}")
            })
        });
        if let Some(owner) = owner {
            exec_checked(
                self.lifecycle,
                self.name,
                &format!(
                    "chown -R {} {}",
                    service::shell_quote(&owner),
                    service::shell_quote(destination)
                ),
            )?;
        }
        Ok(())
    }
    fn service(&mut self, instruction: &Instruction) -> Result<(), DailError> {
        service::generate(self.root, instruction, &self.prepared.config)
    }
}
fn copy_path(src: &Path, dst: &Path) -> Result<(), DailError> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        // Copy directory contents into the same destination on every rebuild.
        let status = std::process::Command::new("cp")
            .arg("-a")
            .arg(src.join("."))
            .arg(dst)
            .status()?;
        if !status.success() {
            return Err(DailError::Build("COPY directory failed".into()));
        }
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
    }
    Ok(())
}
fn exec_checked(lifecycle: &JailLifecycle, name: &str, command: &str) -> Result<(), DailError> {
    let status = lifecycle.exec(name, &["/bin/sh", "-c", command])?;
    if !status.success() {
        return Err(DailError::Build(format!(
            "build command failed ({:?}): {command}",
            status.code()
        )));
    }
    Ok(())
}
#[derive(Default)]
struct BuildMounts(Vec<PathBuf>);
impl BuildMounts {
    fn mount(&mut self, host: &Path, target: &Path) -> Result<(), DailError> {
        std::fs::create_dir_all(host)?;
        std::fs::create_dir_all(target)?;
        NullfsMount::mount(host, target, false)?;
        self.0.push(target.to_path_buf());
        Ok(())
    }
    fn finish(&mut self) -> Result<(), DailError> {
        while let Some(path) = self.0.last() {
            NullfsMount::unmount(path)?;
            self.0.pop();
        }
        Ok(())
    }
}
impl Drop for BuildMounts {
    fn drop(&mut self) {
        for path in self.0.iter().rev() {
            let _ = NullfsMount::force_unmount(path);
        }
    }
}
/// Never move/snapshot a root while temporary or user mounts remain attached.
fn ensure_unmounted(root: &Path) -> Result<(), DailError> {
    for target in NullfsMount::mounted_under(root)? {
        if target != root {
            return Err(DailError::Build(format!(
                "mount remains under build root: {}",
                target.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingRunner(Vec<String>);
    impl InstructionRunner for RecordingRunner {
        fn env(&mut self, key: &str, value: &str) {
            self.0.push(format!("ENV {key}={value}"));
        }
        fn run(&mut self, command: &str, wd: Option<&str>) -> Result<(), DailError> {
            self.0.push(format!("RUN {command} {wd:?}"));
            Ok(())
        }
        fn copy(
            &mut self,
            _: usize,
            source: &str,
            destination: &str,
            _: Option<&str>,
        ) -> Result<(), DailError> {
            self.0.push(format!("COPY {source} {destination}"));
            Ok(())
        }
        fn service(&mut self, instruction: &Instruction) -> Result<(), DailError> {
            if let Instruction::Service { name, .. } = instruction {
                self.0.push(format!("SERVICE {name}"));
            }
            Ok(())
        }
    }
    #[test]
    fn full_preserves_order_fast_skips_all_run_and_replays_copy_and_service() {
        let dailfile = Dailfile::parse(
            "RUN first\nCOPY a /a\nWORKDIR /work\nRUN second\nSERVICE app\nCOPY b /b\nRUN third",
        )
        .expect("recipe");
        let mut full = RecordingRunner::default();
        apply_instructions(&dailfile, BuildMode::Full, None, &mut full).expect("full");
        assert_eq!(
            full.0,
            [
                "RUN first None",
                "COPY a /a",
                "RUN second Some(\"/work\")",
                "SERVICE app",
                "COPY b /b",
                "RUN third Some(\"/work\")"
            ]
        );
        let mut fast = RecordingRunner::default();
        apply_instructions(&dailfile, BuildMode::Fast, None, &mut fast).expect("fast");
        assert_eq!(fast.0, ["COPY a /a", "SERVICE app", "COPY b /b"]);
    }
    #[test]
    fn full_keeps_env_order_and_cli_workdir_overrides_recipe_workdir() {
        let recipe = Dailfile::parse(
            "RUN first\nENV VALUE=one\nWORKDIR /recipe\nRUN second\nENV VALUE=two\nRUN third",
        )
        .expect("recipe");
        let mut runner = RecordingRunner::default();
        apply_instructions(&recipe, BuildMode::Full, Some("/cli".into()), &mut runner)
            .expect("instructions");
        assert_eq!(
            runner.0,
            [
                "RUN first Some(\"/cli\")",
                "ENV VALUE=one",
                "RUN second Some(\"/cli\")",
                "ENV VALUE=two",
                "RUN third Some(\"/cli\")"
            ]
        );
    }
    #[test]
    fn copy_preflight_rejects_missing_sources_and_empty_or_invalid_globs() {
        let temp = tempfile::tempdir().expect("tempdir");
        for source in ["missing", "*.missing", "[invalid"] {
            assert!(resolve_copy(source, temp.path()).is_err());
        }
        std::fs::write(temp.path().join("app.bin"), "v1").expect("source");
        assert_eq!(resolve_copy("*.bin", temp.path()).expect("glob").len(), 1);
    }
    #[test]
    fn repeated_directory_copy_updates_contents_without_nesting_or_removing_old_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("src");
        let dst = temp.path().join("dst");
        std::fs::create_dir(&src).expect("source dir");
        std::fs::write(src.join("binary"), "v1").expect("v1");
        std::fs::write(src.join("old"), "old").expect("old file");
        copy_path(&src, &dst).expect("first copy");
        std::fs::write(src.join("binary"), "v2").expect("v2");
        std::fs::remove_file(src.join("old")).expect("removed source");
        copy_path(&src, &dst).expect("second copy");
        assert_eq!(
            std::fs::read_to_string(dst.join("binary")).expect("binary"),
            "v2"
        );
        assert!(dst.join("old").exists(), "removing files requires recreate");
        assert!(!dst.join("src").exists());
    }
    #[test]
    fn prepare_applies_current_runtime_configuration_and_cli_overrides() {
        let recipe = Dailfile::parse("FROM 15.0-RELEASE\nENV APP=old\nWORKDIR /recipe\nLOG /var/log/app.log\nSERVICE app\nEXPOSE 80\nPARAM allow.raw_sockets=true\nMOUNT /host:/data").expect("recipe");
        let mut cli = JailConfig::new("app".into());
        cli.jail_type = crate::jail::config::JailType::Thick;
        cli.env.insert("APP".into(), "new".into());
        cli.limits.insert("maxproc".into(), "100".into());
        cli.params.insert("allow.sysvipc".into(), "true".into());
        cli.ports.push(PortMapping::parse("8080:80").expect("port"));
        cli.workdir = Some("/cli".into());
        let plan = BuildExecutor::prepare(
            &recipe,
            "app",
            Some(&cli),
            Path::new("."),
            &GlobalConfig::default(),
        )
        .expect("prepare");
        assert_eq!(plan.config.env["APP"], "new");
        assert_eq!(plan.config.workdir.as_deref(), Some("/cli"));
        assert_eq!(plan.config.limits["maxproc"], "100");
        assert_eq!(plan.config.params.len(), 2);
        assert_eq!(plan.config.ports.len(), 1);
        assert_eq!(plan.config.ports[0].host_port, 8080);
        assert_eq!(plan.config.cmd.as_deref(), Some("service app start"));
        assert_eq!(plan.config.mounts.len(), 1);
        assert_eq!(plan.config.log_file.as_deref(), Some("/var/log/app.log"));
        assert!(!plan.config.auto_remove);
    }
}
