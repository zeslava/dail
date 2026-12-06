//! Ignored tests: real FreeBSD jail/ZFS operations in a disposable file-backed pool.
use std::path::Path;
use std::process::Command;

use super::cache::{BuildCache, Metadata};
use super::dailfile::Dailfile;
use super::executor::BuildExecutor;
use crate::freebsd::zfs::Zfs;
use crate::jail::config::{GlobalConfig, JailConfig, JailType, MountSpec};
use crate::jail::lifecycle::JailLifecycle;
use crate::storage::{StorageBackend, zfs_backend::ZfsBackend};

struct TestPool {
    name: String,
    _dir: tempfile::TempDir,
    jails: Vec<String>,
}
impl Drop for TestPool {
    fn drop(&mut self) {
        for name in &self.jails {
            let _ = crate::freebsd::jail_sys::JailSys::remove(name);
        }
        if let Ok(output) = Command::new("mount").arg("-p").output() {
            let mut mounts: Vec<_> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| {
                    let fields: Vec<_> = line.split_whitespace().collect();
                    (fields.len() > 2
                        && fields[2] != "zfs"
                        && Path::new(fields[1]).starts_with(self._dir.path()))
                    .then(|| fields[1].to_string())
                })
                .collect();
            mounts.sort_by(|a, b| b.cmp(a));
            for mount in mounts {
                let _ = crate::freebsd::mount::NullfsMount::force_unmount(Path::new(&mount));
            }
        }
        // The name is generated exclusively for this test, never a user pool.
        let status = Command::new("zpool")
            .args(["destroy", "-f", &self.name])
            .status();
        if !status.is_ok_and(|s| s.success()) {
            eprintln!("could not destroy test pool {}", self.name);
        }
    }
}
fn command(program: &str, args: &[&str]) {
    let output = Command::new(program)
        .args(args)
        .output()
        .expect("system command");
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
fn metadata(config: &GlobalConfig, jail: &JailConfig) -> Metadata {
    BuildCache::new(config, &jail.name)
        .expect("cache")
        .lookup(jail)
        .expect("lookup")
        .expect("current generation")
}
fn full(lifecycle: &mut JailLifecycle, recipe: &Dailfile, cli: &JailConfig, context: &Path) {
    let plan = BuildExecutor::prepare(
        recipe,
        &cli.name,
        Some(cli),
        context,
        lifecycle.global_config(),
    )
    .expect("preflight");
    BuildExecutor::execute(lifecycle, recipe, plan, None).expect("full build");
}
fn fast(lifecycle: &mut JailLifecycle, recipe: &Dailfile, cli: &JailConfig, context: &Path) {
    let plan = BuildExecutor::prepare(
        recipe,
        &cli.name,
        Some(cli),
        context,
        lifecycle.global_config(),
    )
    .expect("preflight");
    let cache = metadata(lifecycle.global_config(), &plan.config);
    super::service::validate_rebuild(
        &cache.services,
        &cache.accounts,
        &plan.services,
        plan.config.service_uid,
    )
    .expect("account preflight");
    lifecycle
        .remove(&cli.name, true)
        .expect("remove working jail");
    BuildExecutor::execute(lifecycle, recipe, plan, Some(&cache)).expect("fast build");
}
fn inspect_snapshot(config: &GlobalConfig, jail: &JailConfig, path: &Path, tag: &str) {
    let cache = metadata(config, jail);
    let dataset = format!(
        "{}/dail/build-cache/{}/{}",
        config.zfs_pool.as_deref().expect("pool"),
        jail.name,
        cache.generation
    );
    let clone = format!(
        "{}/inspection-{tag}",
        config.zfs_pool.as_deref().expect("pool")
    );
    Zfs::clone_at(&format!("{dataset}@ready"), &clone, path).expect("inspect clone");
    assert!(path.join("build-marker").exists());
    assert!(!path.join("runtime-marker").exists());
    assert!(
        !path.join("data/persistent").exists(),
        "mounted data must not be in snapshot"
    );
    assert!(
        !path.join("var/cache/pkg/test-package").exists(),
        "shared pkg downloads must not be in snapshot"
    );
    Zfs::destroy_dataset(&clone, true).expect("destroy inspection clone");
}

#[test]
#[ignore = "requires FreeBSD root, ZFS and base download; creates disposable file-backed pool"]
fn freebsd_cache_roundtrip() {
    assert_eq!(
        std::env::consts::OS,
        "freebsd",
        "this ignored test runs only on FreeBSD"
    );
    // SAFETY: getuid has no preconditions or side effects.
    assert_eq!(
        unsafe { libc::getuid() },
        0,
        "run this ignored test as root"
    );
    let dir = tempfile::tempdir().expect("test directory");
    let name = format!("dailtest{}", uuid::Uuid::new_v4().simple());
    let vdev = dir.path().join("vdev");
    std::fs::File::create(&vdev)
        .expect("vdev")
        .set_len(4 * 1024 * 1024 * 1024)
        .expect("sparse vdev size");
    let pool_mount = dir.path().join("pool");
    command(
        "zpool",
        &[
            "create",
            "-m",
            pool_mount.to_str().expect("pool mountpoint"),
            &name,
            vdev.to_str().expect("vdev path"),
        ],
    );
    let mut pool = TestPool {
        name: name.clone(),
        _dir: dir,
        jails: Vec::new(),
    };
    let global = GlobalConfig {
        root_dir: pool._dir.path().join("state"),
        zfs_pool: Some(name.clone()),
        ..Default::default()
    };
    std::fs::create_dir_all(global.jails_dir()).expect("state dirs");
    ZfsBackend
        .prepare_base(&global, &global.default_base)
        .expect("download base");
    let mut lifecycle = JailLifecycle::new(global.clone()).expect("lifecycle");
    std::fs::create_dir_all(global.pkg_cache_dir()).expect("pkg cache");
    std::fs::write(
        global.pkg_cache_dir().join("test-package"),
        "cached archive",
    )
    .expect("pkg marker");

    for jail_type in [JailType::Thin, JailType::Thick] {
        let jail_name_string = format!(
            "{}{}",
            if jail_type == JailType::Thin {
                "cachethin"
            } else {
                "cachethick"
            },
            &name[8..16]
        );
        pool.jails.push(jail_name_string.clone());
        let jail_name = jail_name_string.as_str();
        let context = pool._dir.path().join(jail_name);
        std::fs::create_dir_all(&context).expect("context");
        let data = context.join("data");
        std::fs::create_dir(&data).expect("data mount");
        std::fs::write(data.join("persistent"), "host data").expect("host data");
        std::fs::write(context.join("binary"), "version one").expect("binary");
        let recipe_text = format!(
            "FROM {}\nRUN echo full > /build-marker\nCOPY binary /app.bin\nSERVICE app -- /bin/sleep 300\nCMD echo runtime > /runtime-marker; sleep 300\n",
            global.default_base
        );
        let recipe = Dailfile::parse(&recipe_text).expect("recipe");
        let mut cli = JailConfig::new(jail_name.into());
        cli.jail_type = jail_type;
        cli.base = Some(global.default_base.clone());
        cli.mounts.push(MountSpec {
            source: data.clone(),
            destination: "/data".into(),
            readonly: false,
            fs_type: "nullfs".into(),
        });
        full(&mut lifecycle, &recipe, &cli, &context);
        let first = metadata(&global, &cli);
        let root = lifecycle.get(jail_name).expect("state").root_path.clone();
        let root_dataset =
            ZfsBackend::root_dataset(&global, lifecycle.get(jail_name).expect("state"))
                .expect("actual root dataset");
        assert_eq!(root_dataset, format!("{name}/dail/jails/{jail_name}/root"));
        assert_eq!(
            std::path::PathBuf::from(Zfs::get_mountpoint(&root_dataset).expect("mountpoint")),
            root
        );
        // A host process retaining its cwd reproduces the busy filesystem error.
        // The build-root unmount must wait for that reference, without -f.
        let mut holder = Command::new("/bin/sleep")
            .arg("1")
            .current_dir(&root)
            .spawn()
            .expect("temporary cwd holder");
        let unmount = Zfs::unmount_build_root(&root_dataset);
        holder.wait().expect("cwd holder exit");
        unmount.expect("busy root eventually released");
        assert_eq!(
            Zfs::get_property(&root_dataset, "mounted").expect("mounted state"),
            "no"
        );
        command("zfs", &["mount", &root_dataset]);
        inspect_snapshot(&global, &cli, &context.join("inspection"), "first");
        lifecycle.start(jail_name).expect("runtime start");
        let status = lifecycle
            .exec(
                jail_name,
                &[
                    "/bin/sh",
                    "-c",
                    "echo runtime > /runtime-marker; echo changed > /data/persistent",
                ],
            )
            .expect("write runtime data");
        assert!(status.success());
        std::fs::write(context.join("binary"), "version two").expect("binary update");
        let fast_recipe = Dailfile::parse(&recipe_text.replace(
            "echo full > /build-marker",
            "echo recreated > /build-marker",
        ))
        .expect("updated RUN");
        fast(&mut lifecycle, &fast_recipe, &cli, &context);
        assert_eq!(
            std::fs::read_to_string(root.join("app.bin")).expect("copied binary"),
            "version two"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("build-marker")).expect("RUN skipped"),
            "full\n"
        );
        assert!(!root.join("runtime-marker").exists());
        assert_eq!(metadata(&global, &cli).generation, first.generation);
        assert_eq!(
            BuildCache::new(&global, jail_name)
                .expect("cache")
                .entries()
                .expect("entries")
                .len(),
            1
        );
        assert_eq!(
            std::fs::read_to_string(data.join("persistent")).expect("mounted data retained"),
            "changed\n"
        );

        let old_snapshot = format!(
            "{name}/dail/build-cache/{jail_name}/{}@ready",
            first.generation
        );
        command("zfs", &["hold", "test-retention", &old_snapshot]);
        let external = format!("{name}/held-clone-{jail_name}");
        Zfs::clone_at(&old_snapshot, &external, &context.join("external")).expect("external clone");
        lifecycle
            .remove(jail_name, true)
            .expect("remove for recreate");
        full(&mut lifecycle, &fast_recipe, &cli, &context);
        assert_eq!(
            std::fs::read_to_string(root.join("build-marker")).expect("RUN replayed"),
            "recreated\n"
        );
        assert_ne!(metadata(&global, &cli).generation, first.generation);
        inspect_snapshot(&global, &cli, &context.join("inspection2"), "second");
        let cache = BuildCache::new(&global, jail_name).expect("cache");
        assert_eq!(cache.entries().expect("held old generation").len(), 2);
        assert!(
            cache
                .describe(&first)
                .expect("blockers")
                .1
                .iter()
                .any(|r| r.starts_with("clones:"))
        );
        assert!(
            cache
                .describe(&first)
                .expect("blockers")
                .1
                .iter()
                .any(|r| r.starts_with("holds:"))
        );
        Zfs::destroy_dataset(&external, true).expect("external clone cleanup");
        command("zfs", &["release", "test-retention", &old_snapshot]);
        cache.prune(false).expect("prune released old generation");
        assert_eq!(cache.entries().expect("last full only").len(), 1);
        lifecycle
            .remove(jail_name, true)
            .expect("rm preserves cache");
        assert!(cache.lookup(&cli).expect("cache after rm").is_some());
        assert!(global.pkg_cache_dir().join("test-package").exists());
        assert_eq!(
            std::fs::read_to_string(data.join("persistent")).expect("mounted data"),
            "changed\n"
        );
        cache.prune(true).expect("clean current unused");
        assert!(cache.lookup(&cli).expect("clean cache").is_none());
    }
}
