use crate::jail::config::GlobalConfig;

pub fn clean(build: bool) -> anyhow::Result<()> {
    let config = GlobalConfig::load()?;
    if build {
        return manage(&config, Action::Clean);
    }
    let _lock = crate::build::cache::OperationLock::acquire(&config)?;
    let cache = config.cache_dir();
    if cache.exists() {
        std::fs::remove_dir_all(&cache)?;
        println!("Cache cleaned: {}", cache.display());
    } else {
        println!("Nothing to clean");
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub enum Action {
    List,
    Prune,
    Clean,
}

pub fn builds(action: Action) -> anyhow::Result<()> {
    manage(&GlobalConfig::load()?, action)
}

fn manage(config: &GlobalConfig, action: Action) -> anyhow::Result<()> {
    use crate::build::cache::{BuildCache, OperationLock};
    let _lock = OperationLock::acquire(config)?;
    if config.storage_backend != crate::jail::config::StorageKind::Zfs {
        println!("Build cache requires the ZFS backend.");
        return Ok(());
    }
    let parent = config.root_dir.join("build-cache");
    if !parent.exists() {
        println!("No build cache.");
        return Ok(());
    }
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let cache = BuildCache::new(config, &name)?;
        cache.recover()?;
        match action {
            Action::List => {
                for generation in cache.entries()? {
                    let (current, reasons) = cache.describe(&generation)?;
                    println!(
                        "{} {} {} {} {}",
                        name,
                        generation.generation,
                        if current { "current" } else { "old" },
                        generation.completed_at,
                        if reasons.is_empty() {
                            "unused".to_string()
                        } else {
                            reasons.join("; ")
                        }
                    );
                }
            }
            Action::Prune => cache.prune(false)?,
            Action::Clean => cache.prune(true)?,
        }
    }
    Ok(())
}
