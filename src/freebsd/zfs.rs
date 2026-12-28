#[derive(Debug, thiserror::Error)]
pub enum ZfsError {
    #[error("zfs command failed: {0}")]
    CommandFailed(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub struct Zfs;

impl Zfs {
    /// Create a ZFS dataset.
    pub fn create_dataset(name: &str) -> Result<(), ZfsError> {
        run_zfs(&["create", "-p", name])
    }

    /// Destroy a ZFS dataset.
    pub fn destroy_dataset(name: &str, recursive: bool) -> Result<(), ZfsError> {
        if recursive {
            run_zfs(&["destroy", "-rf", name])
        } else {
            run_zfs(&["destroy", name])
        }
    }

    /// Create a snapshot.
    pub fn snapshot(dataset: &str, snap_name: &str) -> Result<(), ZfsError> {
        let snap = format!("{dataset}@{snap_name}");
        run_zfs(&["snapshot", &snap])
    }

    pub fn create_at(name: &str, mountpoint: &std::path::Path) -> Result<(), ZfsError> {
        run_zfs(&[
            "create",
            "-p",
            "-o",
            &format!("mountpoint={}", mountpoint.display()),
            name,
        ])
    }

    pub fn clone_at(
        snapshot: &str,
        target: &str,
        mountpoint: &std::path::Path,
    ) -> Result<(), ZfsError> {
        run_zfs(&[
            "clone",
            "-o",
            &format!("mountpoint={}", mountpoint.display()),
            snapshot,
            target,
        ])
    }

    /// The caller has already unmounted the root; do not remount it at its old
    /// path while transferring it into the build-cache hierarchy.
    pub fn rename_unmounted(source: &str, target: &str) -> Result<(), ZfsError> {
        run_zfs(&["rename", "-u", source, target])
    }

    /// Jail teardown can release vnode references after jail(8) has returned.
    /// Retry a busy root for up to 120 seconds, without force-unmounting it.
    pub fn unmount_build_root(dataset: &str) -> Result<(), ZfsError> {
        retry_busy(
            601,
            || {
                if Self::get_property(dataset, "mounted")? == "no" {
                    return Ok(());
                }
                run_zfs(&["unmount", dataset])?;
                if Self::get_property(dataset, "mounted")? != "no" {
                    return Err(ZfsError::CommandFailed(format!(
                        "{dataset} remains mounted after zfs unmount"
                    )));
                }
                Ok(())
            },
            || std::thread::sleep(std::time::Duration::from_millis(200)),
        )
    }

    pub fn set_property(dataset: &str, property: &str, value: &str) -> Result<(), ZfsError> {
        run_zfs(&["set", &format!("{property}={value}"), dataset])
    }

    pub fn holds(snapshot: &str) -> Result<String, ZfsError> {
        let output = std::process::Command::new("zfs")
            .args(["holds", "-H", snapshot])
            .output()?;
        if !output.status.success() {
            return Err(ZfsError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Get a ZFS property value for a dataset.
    pub fn get_property(dataset: &str, property: &str) -> Result<String, ZfsError> {
        let output = std::process::Command::new("zfs")
            .args(["get", "-H", "-o", "value", property, dataset])
            .output()?;

        if !output.status.success() {
            return Err(ZfsError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Get the mountpoint of a dataset.
    pub fn get_mountpoint(dataset: &str) -> Result<String, ZfsError> {
        Self::get_property(dataset, "mountpoint")
    }

    /// Check if a dataset exists.
    pub fn dataset_exists(name: &str) -> Result<bool, ZfsError> {
        let output = std::process::Command::new("zfs")
            .args(["list", "-H", name])
            .output()?;

        Ok(output.status.success())
    }
}

fn run_zfs(args: &[&str]) -> Result<(), ZfsError> {
    let output = std::process::Command::new("zfs").args(args).output()?;

    if !output.status.success() {
        return Err(ZfsError::CommandFailed(format!(
            "zfs {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn retry_busy(
    attempts: usize,
    mut operation: impl FnMut() -> Result<(), ZfsError>,
    mut wait: impl FnMut(),
) -> Result<(), ZfsError> {
    for attempt in 0..attempts.max(1) {
        match operation() {
            Err(ZfsError::CommandFailed(message))
                if message.to_ascii_lowercase().contains("busy") && attempt + 1 < attempts =>
            {
                if attempt == 0 {
                    tracing::info!(
                        "Build root is still busy after jail shutdown; waiting for release"
                    );
                }
                wait();
            }
            result => return result,
        }
    }
    unreachable!("at least one attempt runs and the final attempt returns")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_unmount_waits_for_release() {
        let mut calls = 0;
        let mut waits = 0;
        retry_busy(
            4,
            || {
                calls += 1;
                if calls < 3 {
                    Err(ZfsError::CommandFailed("pool or dataset is busy".into()))
                } else {
                    Ok(())
                }
            },
            || waits += 1,
        )
        .expect("released root");
        assert_eq!((calls, waits), (3, 2));
    }

    #[test]
    fn busy_unmount_has_bounded_retries_and_other_errors_fail_immediately() {
        for (error, expected) in [("dataset is busy", (3, 2)), ("permission denied", (1, 0))] {
            let mut calls = 0;
            let mut waits = 0;
            let result = retry_busy(
                3,
                || {
                    calls += 1;
                    Err(ZfsError::CommandFailed(error.into()))
                },
                || waits += 1,
            );
            assert!(result.is_err());
            assert_eq!((calls, waits), expected);
        }
    }
}
