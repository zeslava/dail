//! Whole-filesystem build generations. Callers hold OperationLock while using this module.
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::service::{Accounts, ManagedService};
use crate::error::DailError;
use crate::freebsd::zfs::Zfs;
use crate::jail::config::{GlobalConfig, JailConfig, JailType};
use crate::jail::lifecycle::validate_jail_name;

/// The state index is shared across names, so serialize writers before loading it.
/// Cache operations use the same gate, including operations on names without a jail.
/// flock releases automatically after crashes; the lock file must never be unlinked.
pub struct OperationLock(File);
impl OperationLock {
    pub fn acquire(config: &GlobalConfig) -> Result<Self, DailError> {
        std::fs::create_dir_all(&config.root_dir)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .mode(0o600)
            .read(true)
            .write(true)
            .open(config.root_dir.join("operations.lock"))?;
        // SAFETY: the descriptor belongs to file and remains open for the guard's lifetime.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(file))
    }
}
impl Drop for OperationLock {
    fn drop(&mut self) {
        // SAFETY: this guard still owns the open descriptor.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub const FORMAT_VERSION: u32 = 1;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Metadata {
    pub format_version: u32,
    pub generation: String,
    pub base_snapshot: String,
    pub base_guid: String,
    pub architecture: String,
    pub jail_type: JailType,
    pub completed_at: chrono::DateTime<chrono::Utc>,
    pub services: Vec<ManagedService>,
    pub accounts: Accounts,
    pub pending: bool,
}

pub trait CacheZfs {
    fn exists(&self, dataset: &str) -> Result<bool, DailError>;
    fn guid(&self, snapshot: &str) -> Result<String, DailError>;
    fn parent(&self, dataset: &str) -> Result<(), DailError>;
    fn unmount_root(&self, dataset: &str) -> Result<(), DailError>;
    fn rename(&self, source: &str, target: &str) -> Result<(), DailError>;
    fn mountpoint_none(&self, dataset: &str) -> Result<(), DailError>;
    fn snapshot(&self, dataset: &str) -> Result<(), DailError>;
    fn clone_root(&self, snapshot: &str, target: &str, root: &Path) -> Result<(), DailError>;
    fn blockers(&self, dataset: &str) -> Result<Vec<String>, DailError>;
    fn destroy(&self, dataset: &str) -> Result<(), DailError>;
}

pub struct SystemZfs;
impl CacheZfs for SystemZfs {
    fn exists(&self, dataset: &str) -> Result<bool, DailError> {
        Ok(Zfs::dataset_exists(dataset)?)
    }
    fn guid(&self, snapshot: &str) -> Result<String, DailError> {
        Ok(Zfs::get_property(snapshot, "guid")?)
    }
    fn parent(&self, dataset: &str) -> Result<(), DailError> {
        if !self.exists(dataset)? {
            Zfs::create_at(dataset, Path::new("none"))?;
        }
        Ok(())
    }
    fn unmount_root(&self, dataset: &str) -> Result<(), DailError> {
        Ok(Zfs::unmount_build_root(dataset)?)
    }
    fn rename(&self, source: &str, target: &str) -> Result<(), DailError> {
        Ok(Zfs::rename_unmounted(source, target)?)
    }
    fn mountpoint_none(&self, dataset: &str) -> Result<(), DailError> {
        Ok(Zfs::set_property(dataset, "mountpoint", "none")?)
    }
    fn snapshot(&self, dataset: &str) -> Result<(), DailError> {
        Ok(Zfs::snapshot(dataset, "ready")?)
    }
    fn clone_root(&self, snapshot: &str, target: &str, root: &Path) -> Result<(), DailError> {
        Ok(Zfs::clone_at(snapshot, target, root)?)
    }
    fn blockers(&self, dataset: &str) -> Result<Vec<String>, DailError> {
        let output = std::process::Command::new("zfs")
            .args(["list", "-H", "-t", "snapshot", "-o", "name", "-r", dataset])
            .output()?;
        if !output.status.success() {
            return Err(DailError::Storage(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        let mut reasons = Vec::new();
        for snapshot in String::from_utf8_lossy(&output.stdout).lines() {
            if snapshot != format!("{dataset}@ready") {
                reasons.push(format!("user snapshot: {snapshot}"));
            }
            let clones = Zfs::get_property(snapshot, "clones")?;
            if clones != "-" && !clones.is_empty() {
                reasons.push(format!("clones: {clones}"));
            }
            let holds = Zfs::holds(snapshot)?;
            if !holds.is_empty() {
                reasons.push(format!("holds: {}", holds.replace('\n', ", ")));
            }
        }
        Ok(reasons)
    }
    fn destroy(&self, dataset: &str) -> Result<(), DailError> {
        // Delete only the snapshot we own and then the filesystem. Plain destroy
        // refuses newly added user snapshots, children, holds or dependent clones.
        let ready = format!("{dataset}@ready");
        if self.exists(&ready)? {
            Zfs::destroy_dataset(&ready, false)?;
        }
        Zfs::destroy_dataset(dataset, false)?;
        Ok(())
    }
}

pub struct BuildCache<'a, Z = SystemZfs> {
    config: &'a GlobalConfig,
    name: &'a str,
    zfs: Z,
}
impl<'a> BuildCache<'a> {
    pub fn new(config: &'a GlobalConfig, name: &'a str) -> Result<Self, DailError> {
        validate_jail_name(name)?;
        Ok(Self {
            config,
            name,
            zfs: SystemZfs,
        })
    }
}
impl<Z: CacheZfs> BuildCache<'_, Z> {
    fn dir(&self) -> PathBuf {
        self.config.root_dir.join("build-cache").join(self.name)
    }
    fn parent(&self) -> Result<String, DailError> {
        let pool = self
            .config
            .zfs_pool
            .as_ref()
            .ok_or_else(|| DailError::Config("zfs_pool not configured".into()))?;
        Ok(format!("{pool}/dail/build-cache/{}", self.name))
    }
    fn dataset(&self, generation: &str) -> Result<String, DailError> {
        Uuid::parse_str(generation)
            .map_err(|_| DailError::Build("invalid cache generation".into()))?;
        Ok(format!("{}/{}", self.parent()?, generation))
    }
    fn current(&self) -> Result<Option<String>, DailError> {
        match std::fs::read_to_string(self.dir().join("current.json")) {
            Ok(s) => {
                let generation: String = serde_json::from_str(&s)
                    .map_err(|e| DailError::Build(format!("invalid cache pointer: {e}")))?;
                self.dataset(&generation)?;
                Ok(Some(generation))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn write_metadata(&self, metadata: &Metadata) -> Result<(), DailError> {
        atomic_json(
            &self.dir().join(format!("{}.json", metadata.generation)),
            metadata,
        )
    }
    pub fn lookup(&self, config: &JailConfig) -> Result<Option<Metadata>, DailError> {
        let Some(generation) = self.current()? else {
            return Ok(None);
        };
        let metadata: Metadata = serde_json::from_slice(&std::fs::read(
            self.dir().join(format!("{generation}.json")),
        )?)
        .map_err(|e| DailError::Build(format!("invalid cache metadata: {e}")))?;
        super::service::validate_managed(&metadata.services)?;
        let release = config
            .base
            .as_deref()
            .ok_or_else(|| DailError::Build("FROM is required".into()))?;
        let base = format!(
            "{}/dail/bases/{release}@base",
            self.config.zfs_pool.as_deref().unwrap_or_default()
        );
        let compatible = !metadata.pending
            && metadata.generation == generation
            && metadata.format_version == FORMAT_VERSION
            && metadata.base_snapshot == base
            && metadata.architecture == crate::storage::freebsd_arch()
            && metadata.jail_type == config.jail_type
            && self.zfs.exists(&base)?
            && metadata.base_guid == self.zfs.guid(&base)?
            && self
                .zfs
                .exists(&format!("{}@ready", self.dataset(&generation)?))?;
        if !compatible {
            return Err(DailError::Build(
                "build cache is incompatible with base, architecture, jail type or format".into(),
            ));
        }
        Ok(Some(metadata))
    }
    /// Publish only after snapshot AND replacement clone exist. Failure keeps the old pointer.
    pub fn publish(
        &self,
        config: &JailConfig,
        source: &str,
        root: &Path,
        services: Vec<ManagedService>,
        accounts: Accounts,
    ) -> Result<(), DailError> {
        let generation = Uuid::new_v4().to_string();
        let dataset = self.dataset(&generation)?;
        let base_snapshot = format!(
            "{}/dail/bases/{}@base",
            self.config.zfs_pool.as_deref().unwrap_or_default(),
            config
                .base
                .as_deref()
                .ok_or_else(|| DailError::Build("FROM is required".into()))?
        );
        let mut metadata = Metadata {
            format_version: FORMAT_VERSION,
            generation: generation.clone(),
            base_guid: self.zfs.guid(&base_snapshot)?,
            base_snapshot,
            architecture: crate::storage::freebsd_arch(),
            jail_type: config.jail_type,
            completed_at: chrono::Utc::now(),
            services,
            accounts,
            pending: true,
        };
        self.zfs.parent(&self.parent()?)?;
        self.write_metadata(&metadata)?; // durable recovery marker BEFORE moving the root
        tracing::info!("Publishing build cache for '{}' from {}", self.name, source);
        // A busy root must fail before it leaves the working jail's namespace.
        // rename -u then leaves it unmounted until the replacement clone is ready.
        self.zfs.unmount_root(source).map_err(|e| DailError::Build(format!(
            "cannot unmount completed build at {} for cache publication; working dataset remains at {source}: {e}. Inspect `jls -d` and `fstat -f {}` before retrying",
            root.display(), root.display()
        )))?;
        self.zfs.rename(source, &dataset)?;
        self.zfs.mountpoint_none(&dataset)?;
        self.zfs.snapshot(&dataset)?;
        self.zfs
            .clone_root(&format!("{dataset}@ready"), source, root)?;
        metadata.pending = false;
        self.write_metadata(&metadata)?;
        atomic_json(&self.dir().join("current.json"), &generation)?;
        tracing::info!("Build cache saved: {}@ready", dataset);
        if let Err(e) = self.prune(false) {
            tracing::warn!("Build succeeded; cache retention failed: {e}");
        }
        Ok(())
    }
    pub fn restore(&self, metadata: &Metadata, target: &str, root: &Path) -> Result<(), DailError> {
        self.zfs.clone_root(
            &format!("{}@ready", self.dataset(&metadata.generation)?),
            target,
            root,
        )
    }
    pub fn entries(&self) -> Result<Vec<Metadata>, DailError> {
        let mut entries = Vec::new();
        if !self.dir().exists() {
            return Ok(entries);
        }
        for entry in std::fs::read_dir(self.dir())? {
            let path = entry?.path();
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if path.extension().and_then(|s| s.to_str()) != Some("json")
                || Uuid::parse_str(stem).is_err()
            {
                continue;
            }
            let metadata: Metadata = serde_json::from_slice(&std::fs::read(&path)?)
                .map_err(|e| DailError::Build(format!("{}: {e}", path.display())))?;
            if metadata.generation != stem {
                return Err(DailError::Build(
                    "cache metadata generation mismatch".into(),
                ));
            }
            entries.push(metadata);
        }
        entries.sort_by_key(|e| e.completed_at);
        Ok(entries)
    }
    pub fn describe(&self, entry: &Metadata) -> Result<(bool, Vec<String>), DailError> {
        let dataset = self.dataset(&entry.generation)?;
        let current = self.current()?.as_deref() == Some(&entry.generation);
        let mut reasons = if self.zfs.exists(&dataset)? {
            self.zfs.blockers(&dataset)?
        } else {
            vec!["dataset missing".into()]
        };
        if entry.pending {
            reasons.push("incomplete publication".into());
        }
        Ok((current, reasons))
    }
    pub fn prune(&self, all: bool) -> Result<(), DailError> {
        let current = self.current()?;
        for entry in self.entries()? {
            if !all && !entry.pending && current.as_deref() == Some(&entry.generation) {
                continue;
            }
            self.remove_unused(&entry, current.as_deref())?;
        }
        Ok(())
    }
    pub fn recover(&self) -> Result<(), DailError> {
        self.prune(false)
    }
    fn remove_unused(&self, entry: &Metadata, current: Option<&str>) -> Result<(), DailError> {
        let dataset = self.dataset(&entry.generation)?;
        if self.zfs.exists(&dataset)? {
            let blockers = self.zfs.blockers(&dataset)?;
            if !blockers.is_empty() {
                tracing::info!("Keeping {}: {}", entry.generation, blockers.join("; "));
                return Ok(());
            }
            self.zfs.destroy(&dataset)?;
        }
        if current == Some(&entry.generation) {
            std::fs::remove_file(self.dir().join("current.json"))?;
        }
        std::fs::remove_file(self.dir().join(format!("{}.json", entry.generation)))?;
        Ok(())
    }
}

fn atomic_json(path: &Path, value: &impl Serialize) -> Result<(), DailError> {
    let parent = path
        .parent()
        .ok_or_else(|| DailError::Build("cache path has no parent".into()))?;
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut tmp, value).map_err(|e| DailError::Build(e.to_string()))?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Default)]
    struct FakeState {
        datasets: BTreeSet<String>,
        mounted: BTreeSet<String>,
        origins: BTreeMap<String, String>,
        holds: BTreeSet<String>,
        fail: Option<&'static str>,
        calls: Vec<String>,
    }
    #[derive(Default)]
    struct FakeZfs(RefCell<FakeState>);
    impl FakeZfs {
        fn step(&self, step: &'static str) -> Result<(), DailError> {
            let mut s = self.0.borrow_mut();
            s.calls.push(step.into());
            if s.fail == Some(step) {
                return Err(DailError::Storage(format!("injected {step} failure")));
            }
            Ok(())
        }
        fn drop_working(&self) {
            let mut s = self.0.borrow_mut();
            s.datasets.remove("tank/dail/jails/app/root");
            s.mounted.remove("tank/dail/jails/app/root");
            s.origins.remove("tank/dail/jails/app/root");
        }
        fn fresh_root(&self) {
            self.drop_working();
            let mut s = self.0.borrow_mut();
            s.datasets.insert("tank/dail/jails/app/root".into());
            s.mounted.insert("tank/dail/jails/app/root".into());
        }
    }
    impl CacheZfs for FakeZfs {
        fn exists(&self, name: &str) -> Result<bool, DailError> {
            Ok(self.0.borrow().datasets.contains(name))
        }
        fn guid(&self, _: &str) -> Result<String, DailError> {
            Ok("base-guid".into())
        }
        fn parent(&self, name: &str) -> Result<(), DailError> {
            self.0.borrow_mut().datasets.insert(name.into());
            Ok(())
        }
        fn unmount_root(&self, name: &str) -> Result<(), DailError> {
            self.step("unmount")?;
            self.0.borrow_mut().mounted.remove(name);
            Ok(())
        }
        fn rename(&self, source: &str, target: &str) -> Result<(), DailError> {
            self.step("rename")?;
            let mut s = self.0.borrow_mut();
            assert!(
                !s.mounted.contains(source),
                "must unmount before moving a build root"
            );
            assert!(s.datasets.remove(source));
            s.datasets.insert(target.into());
            Ok(())
        }
        fn mountpoint_none(&self, name: &str) -> Result<(), DailError> {
            assert!(!self.0.borrow().mounted.contains(name));
            self.step("mountpoint")
        }
        fn snapshot(&self, name: &str) -> Result<(), DailError> {
            self.step("snapshot")?;
            self.0.borrow_mut().datasets.insert(format!("{name}@ready"));
            Ok(())
        }
        fn clone_root(&self, snap: &str, target: &str, _: &Path) -> Result<(), DailError> {
            self.step("clone")?;
            let mut s = self.0.borrow_mut();
            assert!(s.datasets.contains(snap));
            assert!(!s.datasets.contains(target));
            s.datasets.insert(target.into());
            s.mounted.insert(target.into());
            s.origins.insert(target.into(), snap.into());
            Ok(())
        }
        fn blockers(&self, name: &str) -> Result<Vec<String>, DailError> {
            let s = self.0.borrow();
            let mut reasons = Vec::new();
            for snapshot in s
                .datasets
                .iter()
                .filter(|d| d.starts_with(&format!("{name}@")) && *d != &format!("{name}@ready"))
            {
                reasons.push(format!("user snapshot: {snapshot}"));
            }
            if s.origins
                .values()
                .any(|o| o.starts_with(&format!("{name}@")))
            {
                reasons.push("clones".into());
            }
            if s.holds.contains(name) {
                reasons.push("holds".into());
            }
            Ok(reasons)
        }
        fn destroy(&self, name: &str) -> Result<(), DailError> {
            self.step("destroy")?;
            assert!(self.blockers(name)?.is_empty());
            self.0
                .borrow_mut()
                .datasets
                .retain(|d| d != name && !d.starts_with(&format!("{name}@")));
            Ok(())
        }
    }
    fn global(path: &Path) -> GlobalConfig {
        GlobalConfig {
            root_dir: path.into(),
            zfs_pool: Some("tank".into()),
            ..Default::default()
        }
    }
    fn config() -> JailConfig {
        let mut c = JailConfig::new("app".into());
        c.base = Some("15.0-RELEASE".into());
        c
    }
    fn fixture(global: &GlobalConfig) -> BuildCache<'_, FakeZfs> {
        let zfs = FakeZfs::default();
        zfs.0
            .borrow_mut()
            .datasets
            .insert("tank/dail/bases/15.0-RELEASE@base".into());
        zfs.fresh_root();
        BuildCache {
            config: global,
            name: "app",
            zfs,
        }
    }
    fn publish(cache: &BuildCache<'_, FakeZfs>) -> Result<(), DailError> {
        cache.publish(
            &config(),
            "tank/dail/jails/app/root",
            Path::new("/jails/app/root"),
            vec![],
            Accounts::default(),
        )
    }
    #[test]
    fn replaces_current_only_after_snapshot_and_clone_and_prunes_old() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global = global(temp.path());
        let cache = fixture(&global);
        assert!(cache.lookup(&config()).expect("missing cache").is_none());
        publish(&cache).expect("first publication");
        let old = cache.current().expect("pointer").expect("current");
        let metadata = cache
            .lookup(&config())
            .expect("compatible")
            .expect("metadata");
        assert!(!metadata.pending);
        assert_eq!(
            cache.zfs.0.borrow().calls,
            ["unmount", "rename", "mountpoint", "snapshot", "clone"]
        );
        cache.zfs.fresh_root();
        publish(&cache).expect("replacement");
        assert_ne!(cache.current().expect("pointer"), Some(old.clone()));
        assert!(
            !cache
                .zfs
                .exists(&cache.dataset(&old).expect("dataset"))
                .expect("exists")
        );
        assert_eq!(cache.entries().expect("entries").len(), 1);
        let before = cache.current().expect("pointer");
        cache.zfs.drop_working();
        cache
            .restore(
                &cache.lookup(&config()).expect("lookup").expect("cache"),
                "tank/dail/jails/app/root",
                Path::new("/root"),
            )
            .expect("restore");
        assert_eq!(
            cache.current().expect("pointer"),
            before,
            "fast restore never publishes"
        );
        assert_eq!(cache.entries().expect("entries").len(), 1);
    }
    #[test]
    fn failed_publication_keeps_previous_cache_and_recovers_interrupted_generations() {
        for failure in ["unmount", "rename", "mountpoint", "snapshot", "clone"] {
            let temp = tempfile::tempdir().expect("tempdir");
            let global = global(temp.path());
            let cache = fixture(&global);
            publish(&cache).expect("initial publication");
            let previous = cache.current().expect("pointer");
            cache.zfs.fresh_root();
            cache.zfs.0.borrow_mut().fail = Some(failure);
            assert!(publish(&cache).is_err());
            if failure == "unmount" {
                assert!(
                    cache
                        .zfs
                        .exists("tank/dail/jails/app/root")
                        .expect("working root preserved")
                );
                assert_eq!(
                    cache.zfs.0.borrow().calls.last().map(String::as_str),
                    Some("unmount")
                );
                assert!(
                    cache
                        .zfs
                        .0
                        .borrow()
                        .mounted
                        .contains("tank/dail/jails/app/root")
                );
            }
            assert_eq!(cache.current().expect("pointer"), previous);
            assert!(cache.lookup(&config()).expect("old cache").is_some());
            assert!(cache.entries().expect("entries").iter().any(|e| e.pending));
            cache.zfs.0.borrow_mut().fail = None;
            cache.recover().expect("recover");
            assert_eq!(cache.entries().expect("entries").len(), 1);
        }
    }
    #[test]
    fn clones_and_holds_retain_old_generations_and_clean_keeps_in_use_current() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global = global(temp.path());
        let cache = fixture(&global);
        publish(&cache).expect("publish");
        let old = cache.lookup(&config()).expect("lookup").expect("current");
        let old_dataset = cache.dataset(&old.generation).expect("dataset");
        cache
            .zfs
            .0
            .borrow_mut()
            .origins
            .insert("external/clone".into(), format!("{old_dataset}@ready"));
        cache.zfs.0.borrow_mut().holds.insert(old_dataset.clone());
        cache.zfs.fresh_root();
        publish(&cache).expect("publish replacement");
        assert_eq!(cache.entries().expect("entries").len(), 2);
        assert_eq!(
            cache.describe(&old).expect("describe"),
            (false, vec!["clones".into(), "holds".into()])
        );
        cache.prune(true).expect("clean");
        assert_eq!(cache.entries().expect("entries").len(), 2);
        cache.zfs.drop_working();
        cache.prune(true).expect("clean unused current");
        assert!(cache.current().expect("pointer").is_none());
        cache.zfs.0.borrow_mut().origins.remove("external/clone");
        cache.prune(false).expect("hold retained");
        assert_eq!(cache.entries().expect("entries").len(), 1);
        cache.zfs.0.borrow_mut().holds.clear();
        cache.prune(false).expect("remove released generation");
        assert!(cache.entries().expect("entries").is_empty());
        assert!(
            cache
                .zfs
                .exists("tank/dail/bases/15.0-RELEASE@base")
                .expect("base preserved")
        );
    }
    #[test]
    fn retention_failure_does_not_invalidate_successful_build() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global = global(temp.path());
        let cache = fixture(&global);
        publish(&cache).expect("first");
        let old = cache.current().expect("pointer");
        cache.zfs.fresh_root();
        cache.zfs.0.borrow_mut().fail = Some("destroy");
        publish(&cache).expect("successful build despite retention failure");
        assert_ne!(old, cache.current().expect("pointer"));
        assert!(cache.lookup(&config()).expect("valid new cache").is_some());
    }
    #[test]
    fn interrupted_generation_with_working_clone_is_retained_until_unused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global = global(temp.path());
        let cache = fixture(&global);
        publish(&cache).expect("publish");
        let mut metadata = cache.lookup(&config()).expect("lookup").expect("cache");
        metadata.pending = true;
        cache
            .write_metadata(&metadata)
            .expect("interrupted metadata");
        std::fs::remove_file(cache.dir().join("current.json"))
            .expect("simulate crash before pointer");
        cache.recover().expect("retain used pending");
        assert_eq!(cache.entries().expect("entries").len(), 1);
        cache.zfs.drop_working();
        cache.recover().expect("remove unused pending");
        assert!(cache.entries().expect("entries").is_empty());
    }
    #[test]
    fn compatibility_checks_base_guid_architecture_type_format_and_snapshot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global = global(temp.path());
        let cache = fixture(&global);
        publish(&cache).expect("publish");
        let original = cache.lookup(&config()).expect("lookup").expect("metadata");
        for field in ["base", "guid", "arch", "type", "version", "pending"] {
            let mut metadata = original.clone();
            match field {
                "base" => metadata.base_snapshot = "another@base".into(),
                "guid" => metadata.base_guid = "changed".into(),
                "arch" => metadata.architecture = "another".into(),
                "type" => metadata.jail_type = JailType::Thick,
                "version" => metadata.format_version += 1,
                _ => metadata.pending = true,
            }
            cache.write_metadata(&metadata).expect("write");
            assert!(cache.lookup(&config()).is_err(), "{field}");
        }
        cache.write_metadata(&original).expect("restore metadata");
        cache.zfs.0.borrow_mut().datasets.remove(&format!(
            "{}@ready",
            cache.dataset(&original.generation).expect("dataset")
        ));
        assert!(cache.lookup(&config()).is_err());
    }
    #[test]
    fn user_snapshots_are_never_destroyed_by_retention() {
        let temp = tempfile::tempdir().expect("tempdir");
        let global = global(temp.path());
        let cache = fixture(&global);
        publish(&cache).expect("first");
        let old = cache.lookup(&config()).expect("lookup").expect("current");
        let snapshot = format!("{}@user", cache.dataset(&old.generation).expect("dataset"));
        cache.zfs.0.borrow_mut().datasets.insert(snapshot.clone());
        cache.zfs.fresh_root();
        publish(&cache).expect("new generation");
        cache.prune(true).expect("clean");
        assert!(
            cache
                .zfs
                .exists(&snapshot)
                .expect("user snapshot preserved")
        );
        assert_eq!(cache.entries().expect("entries").len(), 2);
    }
    #[test]
    fn operations_serialize_and_lock_is_released_by_guard() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = global(temp.path());
        let lock = OperationLock::acquire(&config).expect("lock");
        let file = File::open(config.root_dir.join("operations.lock")).expect("second descriptor");
        // SAFETY: this test owns a valid descriptor and uses nonblocking flock.
        assert_ne!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        drop(lock);
        // SAFETY: descriptor remains open; lock must now be available.
        assert_eq!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
    }
}
