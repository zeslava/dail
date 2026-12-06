use clap::Args;
use clap_complete::engine::ArgValueCompleter;
use uuid::Uuid;

use crate::build::cache::BuildCache;
use crate::build::dailfile::Dailfile;
use crate::build::executor::{BuildExecutor, BuildMode};
use crate::build::git;
use crate::build::service;
use crate::commands::shared::{self, CommonJailArgs, ConfigFlags};
use crate::completions;
use crate::jail::config::GlobalConfig;
use crate::jail::lifecycle::JailLifecycle;

#[derive(Args)]
#[command(after_long_help = "\
Examples:
  dail run pg                                               Create and start with defaults
  dail run pg --preset postgres                             Apply postgres preset
  dail run pg --rm                                          Auto-remove on stop
  dail run myservice.dail                                   Build .dail file, name from filename
  dail run myservice.dail --name pg                         Build with explicit name
  dail run myservice.dail --rebuild                         Replace jail from ZFS build cache
  dail run myservice.dail --recreate                        Replace jail with a full build
  dail run https://github.com/user/repo.git --name app      Build from git repo
  dail run https://github.com/user/repo//jails/web --name web  Build from subdirectory

Without replacement flags, existing stopped jails are started and running jails are unchanged.
Both --rebuild and --recreate stop and delete the working jail, including its local data.
Mounted host data is preserved; repeat runtime flags when replacing a jail.
Fast rebuild skips every RUN. RUN changes, removed copied files, dependency updates,
and cached account name or UID/GID changes require --recreate.
Replacement flags require a .dail file, git URL, or --build source.")]
pub struct RunArgs {
    /// Jail name, .dail file path, or git URL
    #[arg(add = ArgValueCompleter::new(completions::complete_run_first))]
    pub first: Option<String>,

    /// Jail name (overrides name derived from .dail filename)
    #[arg(long)]
    pub name: Option<String>,

    /// FreeBSD base release (e.g. 14.0-RELEASE)
    #[arg(long, add = ArgValueCompleter::new(completions::complete_base_releases))]
    pub base: Option<String>,

    /// Jail type: thick or thin
    #[arg(long, default_value = "thin", add = ArgValueCompleter::new(completions::complete_jail_type))]
    pub r#type: String,

    /// IP alias (e.g. 10.0.0.5 or 10.0.0.5/24 — mask is inherited from the pool if omitted)
    #[arg(long)]
    pub ip: Option<String>,

    /// Enable VNET
    #[arg(long)]
    pub vnet: bool,

    /// VNET bridge interface
    #[arg(long, default_value = "bridge0")]
    pub vnet_bridge: String,

    /// VNET IP address
    #[arg(long)]
    pub vnet_ip: Option<String>,

    /// VNET gateway
    #[arg(long)]
    pub vnet_gateway: Option<String>,

    /// nullfs mount (host:jail[:ro])
    #[arg(short = 'm', long = "mount")]
    pub mounts: Vec<String>,

    /// Environment variable (KEY=VALUE)
    #[arg(short = 'e', long = "env")]
    pub envs: Vec<String>,

    /// Read env vars from file (KEY=VALUE per line, # comments)
    #[arg(long = "env-file")]
    pub env_files: Vec<String>,

    /// Hostname
    #[arg(long)]
    pub hostname: Option<String>,

    /// Allow parameters (e.g. raw_sockets)
    #[arg(long = "allow")]
    pub allows: Vec<String>,

    /// Resource limits (e.g. maxproc=100)
    #[arg(long = "limit")]
    pub limits: Vec<String>,

    /// Destroy jail when no processes are running
    #[arg(long)]
    pub no_persist: bool,

    /// Apply a preset (e.g. postgres, nginx, dev)
    #[arg(long, add = ArgValueCompleter::new(completions::complete_preset_names))]
    pub preset: Option<String>,

    /// Network mode: 'inherit' (host network), 'none' (isolated), or omit for auto IP from pool
    #[arg(long = "network", add = ArgValueCompleter::new(completions::complete_network_mode))]
    pub network: Option<String>,

    /// Auto-remove jail when stopped
    #[arg(long)]
    pub rm: bool,

    /// Build from .dail file before starting
    #[arg(long)]
    pub build: Option<String>,

    /// Remove the working jail, clone build cache, replay COPY and service setup (skips RUN)
    #[arg(long, conflicts_with = "recreate")]
    pub rebuild: bool,

    /// Remove the working jail, run the full recipe from base, and replace build cache
    #[arg(long, conflicts_with = "rebuild")]
    pub recreate: bool,

    /// Publish port: [host_ip:]host_port:jail_port[/proto]
    #[arg(short = 'p', long = "publish")]
    pub publish: Vec<String>,

    /// UID for the service user created by SERVICE directive
    #[arg(long)]
    pub uid: Option<u32>,

    /// Run in foreground: stream CMD output, exit with CMD's exit code
    #[arg(long)]
    pub wait: bool,

    /// Working directory for RUN/CMD inside the jail
    #[arg(short = 'w', long)]
    pub workdir: Option<String>,
}

pub fn run(mut args: RunArgs) -> anyhow::Result<()> {
    validate_source(
        args.first.as_deref(),
        args.build.as_deref(),
        args.rebuild,
        args.recreate,
    )?;
    let global = GlobalConfig::load()?;
    let mut lifecycle = JailLifecycle::new(global.clone())?;

    let first = match args.first {
        Some(f) => f,
        None => {
            anyhow::bail!("Missing argument.\nUsage: dail run <name> or dail run <file.dail>");
        }
    };

    fn looks_like_dail_source(s: &str) -> bool {
        s.ends_with(".dail") || git::is_git_url(s)
    }

    // For remote sources, clone/fetch early so we can derive jail name
    let mut _early_git_source = None;
    let jail_name;
    if args.build.is_none() && looks_like_dail_source(&first) {
        jail_name = if let Some(name) = args.name {
            name
        } else if git::is_git_url(&first) {
            let src = git::clone_and_resolve(&first)?;
            let name = src
                .dailfile_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| src.repo_name.clone());
            _early_git_source = Some(src);
            name
        } else {
            // Local .dail file or HTTP .dail URL — derive from filename
            std::path::Path::new(&first)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("dail-build-{}", &Uuid::new_v4().to_string()[..8]))
        };
        args.build = Some(first);
    } else {
        jail_name = args.name.unwrap_or(first);
    }

    if let Some(action) = existing_action(
        lifecycle.get(&jail_name).map(|s| s.status),
        args.rebuild || args.recreate,
    ) {
        if action == ExistingAction::Running {
            println!("Jail '{}' is already running.", jail_name);
            return Ok(());
        }
        if action == ExistingAction::RestartIdle {
            lifecycle.stop(&jail_name)?;
        }
        return start_jail(&mut lifecycle, &jail_name, args.wait, args.rm);
    }

    let common = CommonJailArgs {
        base: args.base.as_deref(),
        r#type: &args.r#type,
        ip: args.ip.as_deref(),
        vnet: args.vnet,
        vnet_bridge: &args.vnet_bridge,
        vnet_ip: args.vnet_ip.as_deref(),
        vnet_gateway: args.vnet_gateway.as_deref(),
        mounts: &args.mounts,
        hostname: args.hostname.as_deref(),
        allows: &args.allows,
        limits: &args.limits,
        no_persist: args.no_persist,
        preset: args.preset.as_deref(),
        network: args.network.as_deref(),
        publish: &args.publish,
        envs: &args.envs,
        env_files: &args.env_files,
        uid: args.uid,
        workdir: args.workdir.as_deref(),
    };

    let flags = ConfigFlags {
        auto_remove: args.rm,
        ..Default::default()
    };

    let (config, info) = shared::build_jail_config(jail_name.clone(), &common, &global, flags)?;

    if let Some(ref dailfile_path) = args.build {
        // Resolve source: reuse early git clone, clone now, or read local
        let _git_source;
        let (content, context_dir) = if let Some(src) = _early_git_source.take() {
            let content = std::fs::read_to_string(&src.dailfile_path)
                .map_err(|e| anyhow::anyhow!("failed to read .dail file: {e}"))?;
            let ctx = src.context_dir.clone();
            _git_source = Some(src);
            (content, ctx)
        } else if git::is_git_url(dailfile_path) {
            tracing::info!("Cloning git repository: {}", dailfile_path);
            let src = git::clone_and_resolve(dailfile_path)?;
            let content = std::fs::read_to_string(&src.dailfile_path)
                .map_err(|e| anyhow::anyhow!("failed to read .dail file: {e}"))?;
            let ctx = src.context_dir.clone();
            _git_source = Some(src);
            (content, ctx)
        } else {
            tracing::info!("Reading {}", dailfile_path);
            let content = std::fs::read_to_string(dailfile_path)
                .map_err(|_| anyhow::anyhow!("file not found: {dailfile_path}"))?;
            let ctx = std::path::Path::new(dailfile_path.as_str())
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .canonicalize()
                .unwrap_or_else(|_| std::path::PathBuf::from("."));
            _git_source = None;
            (content, ctx)
        };

        tracing::info!("File read successfully ({} bytes)", content.len());
        let dailfile = Dailfile::parse(&content)?;
        tracing::info!("Parsed successfully");
        tracing::info!("Context directory: {}", context_dir.display());
        let prepared =
            BuildExecutor::prepare(&dailfile, &jail_name, Some(&config), &context_dir, &global)?;
        let cache = BuildCache::new(&global, &jail_name)?;
        if global.storage_backend == crate::jail::config::StorageKind::Zfs
            && let Err(e) = cache.recover()
        {
            tracing::warn!("Cache recovery: {e}");
        }
        let lookup =
            if args.rebuild && global.storage_backend == crate::jail::config::StorageKind::Zfs {
                cache.lookup(&prepared.config)
            } else {
                Ok(None)
            };
        let availability = match &lookup {
            Ok(Some(_)) => CacheAvailability::Compatible,
            Ok(None) => CacheAvailability::Missing,
            Err(_) => CacheAvailability::Incompatible,
        };
        let (mode, explanation) =
            select_build_mode(args.rebuild, &global.storage_backend, availability);
        if let Some(message) = explanation {
            println!("{message}");
        }
        if let Err(e) = &lookup {
            println!("Cache unavailable: {e}");
        }
        let cached = if mode == BuildMode::Fast {
            lookup?.take()
        } else {
            None
        };
        if let Some(ref metadata) = cached {
            service::validate_rebuild(
                &metadata.services,
                &metadata.accounts,
                &prepared.services,
                prepared.config.service_uid,
            )?;
        }
        // Preflight is complete. Both explicit flags replace the working jail.
        if lifecycle.get(&jail_name).is_some() {
            lifecycle.remove(&jail_name, true)?;
            println!(
                "Jail '{}' removed for {}.",
                jail_name,
                if args.recreate { "recreate" } else { "rebuild" }
            );
        }
        BuildExecutor::execute(&mut lifecycle, &dailfile, prepared, cached.as_ref())?;
        println!("Jail '{}' built.", jail_name);
        lifecycle.set_auto_remove(&jail_name, args.rm)?;

        if let Some(ip) = info.allocated_ip {
            println!("IP allocated: {} on {}", ip, global.alias_interface);
        }
    } else {
        let state = lifecycle.create(config)?;
        println!("Jail '{}' created (id: {})", state.name(), &state.id[..8]);
        if let Some(ip) = info.allocated_ip {
            println!("IP allocated: {} on {}", ip, global.alias_interface);
        }
        println!("Base: {}", info.base_release);
    }
    start_jail(&mut lifecycle, &jail_name, args.wait, args.rm)
}

fn start_jail(
    lifecycle: &mut JailLifecycle,
    jail_name: &str,
    wait: bool,
    auto_remove: bool,
) -> anyhow::Result<()> {
    if wait {
        let original_id = lifecycle.get(jail_name).map(|state| state.id.clone());
        let result = lifecycle.start_foreground(jail_name);
        // Waiting releases the writer lock. Another operation may replace this
        // jail; never stop or clean up that newer incarnation on foreground exit.
        if lifecycle.get(jail_name).map(|state| state.id.clone()) != original_id {
            std::process::exit(result?);
        }
        let exit_code = match result {
            Ok(code) => code,
            Err(e) => {
                tracing::warn!("start failed, attempting to clean up jail '{}'", jail_name);
                match lifecycle.remove(jail_name, true) {
                    Ok(()) => {}
                    Err(cleanup_err) => {
                        tracing::error!(
                            "Failed to clean up jail '{}' after failed start (may need manual cleanup): {}",
                            jail_name,
                            cleanup_err
                        );
                    }
                }
                return Err(e.into());
            }
        };
        // Stop the jail after CMD exits (stop() will auto-remove if --rm was set)
        if let Err(e) = lifecycle.stop(jail_name) {
            tracing::warn!(
                "failed to stop jail '{}' after CMD exited: {}",
                jail_name,
                e
            );
        }
        std::process::exit(exit_code);
    }

    if let Err(e) = lifecycle.start(jail_name) {
        tracing::warn!("start failed, attempting to clean up jail '{}'", jail_name);
        match lifecycle.remove(jail_name, true) {
            Ok(()) => {
                tracing::info!(
                    "Successfully cleaned up jail '{}' after failed start",
                    jail_name
                );
            }
            Err(cleanup_err) => {
                tracing::error!(
                    "Failed to clean up jail '{}' after failed start (may need manual cleanup): {}",
                    jail_name,
                    cleanup_err
                );
            }
        }
        return Err(e.into());
    }
    println!("Jail '{}' started.", jail_name);

    if auto_remove {
        println!("(will be auto-removed on stop)");
    }

    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum ExistingAction {
    Running,
    Start,
    RestartIdle,
}
fn existing_action(
    status: Option<crate::jail::state::JailStatus>,
    replace: bool,
) -> Option<ExistingAction> {
    use crate::jail::state::JailStatus;
    if replace {
        return None;
    }
    status.map(|s| match s {
        JailStatus::Running => ExistingAction::Running,
        JailStatus::Idle => ExistingAction::RestartIdle,
        JailStatus::Created | JailStatus::Stopped => ExistingAction::Start,
    })
}

fn validate_source(
    first: Option<&str>,
    build: Option<&str>,
    rebuild: bool,
    recreate: bool,
) -> anyhow::Result<()> {
    if rebuild && recreate {
        anyhow::bail!("--rebuild and --recreate are mutually exclusive");
    }
    if (rebuild || recreate)
        && build.is_none()
        && !first.is_some_and(|s| s.ends_with(".dail") || git::is_git_url(s))
    {
        anyhow::bail!("--rebuild and --recreate require a .dail file, git URL, or --build");
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum CacheAvailability {
    Missing,
    Incompatible,
    Compatible,
}
fn select_build_mode(
    rebuild: bool,
    backend: &crate::jail::config::StorageKind,
    cache: CacheAvailability,
) -> (BuildMode, Option<&'static str>) {
    if !rebuild {
        return (BuildMode::Full, None);
    }
    if *backend == crate::jail::config::StorageKind::Directory {
        return (
            BuildMode::Full,
            Some("Directory backend has no ZFS build acceleration; performing a full build."),
        );
    }
    match cache {
        CacheAvailability::Compatible => (BuildMode::Fast, None),
        CacheAvailability::Missing => (
            BuildMode::Full,
            Some("No build cache; performing a full build."),
        ),
        CacheAvailability::Incompatible => (
            BuildMode::Full,
            Some("Incompatible build cache; performing a full build."),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jail::config::StorageKind;
    #[test]
    fn ordinary_run_reuses_existing_jail_instead_of_building() {
        use crate::jail::state::JailStatus;
        assert_eq!(
            existing_action(Some(JailStatus::Running), false),
            Some(ExistingAction::Running)
        );
        for status in [JailStatus::Stopped, JailStatus::Created] {
            assert_eq!(
                existing_action(Some(status), false),
                Some(ExistingAction::Start)
            );
            assert_eq!(existing_action(Some(status), true), None);
        }
        assert_eq!(
            existing_action(Some(JailStatus::Idle), false),
            Some(ExistingAction::RestartIdle)
        );
        assert_eq!(existing_action(None, false), None);
    }
    #[test]
    fn flags_require_build_source_and_are_mutually_exclusive() {
        assert!(validate_source(Some("app"), None, true, false).is_err());
        assert!(validate_source(Some("app"), None, false, true).is_err());
        assert!(validate_source(Some("app.dail"), None, true, true).is_err());
        assert!(validate_source(Some("app.dail"), None, true, false).is_ok());
        assert!(validate_source(Some("app"), Some("app.dail"), false, true).is_ok());
        assert!(
            validate_source(Some("https://github.com/user/repo.git"), None, true, false).is_ok()
        );
    }
    #[test]
    fn mode_selection_full_fast_missing_incompatible_and_directory_fallback() {
        for availability in [CacheAvailability::Missing, CacheAvailability::Incompatible] {
            let (mode, reason) = select_build_mode(true, &StorageKind::Zfs, availability);
            assert_eq!(mode, BuildMode::Full);
            assert!(reason.is_some());
        }
        assert_eq!(
            select_build_mode(true, &StorageKind::Zfs, CacheAvailability::Compatible).0,
            BuildMode::Fast
        );
        assert_eq!(
            select_build_mode(false, &StorageKind::Zfs, CacheAvailability::Compatible).0,
            BuildMode::Full
        );
        let (mode, reason) =
            select_build_mode(true, &StorageKind::Directory, CacheAvailability::Compatible);
        assert_eq!(mode, BuildMode::Full);
        assert!(reason.expect("fallback reason").contains("no ZFS"));
    }
}
