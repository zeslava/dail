use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum MountError {
    #[error("mount failed: {0}")]
    CommandFailed(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub struct NullfsMount;

impl NullfsMount {
    /// Read mount(8)'s fstab table and select by path components, not substrings.
    pub fn mounted_under(root: &Path) -> Result<Vec<std::path::PathBuf>, MountError> {
        let output = std::process::Command::new("mount").arg("-p").output()?;
        if !output.status.success() {
            return Err(MountError::CommandFailed(
                "cannot inspect mount table".into(),
            ));
        }
        parse_mounts(&String::from_utf8_lossy(&output.stdout), root)
    }

    /// Mount a nullfs filesystem.
    pub fn mount(source: &Path, target: &Path, readonly: bool) -> Result<(), MountError> {
        let mut args = vec!["-t", "nullfs"];
        if readonly {
            args.extend(["-o", "ro"]);
        }
        args.push(source.to_str().unwrap_or_default());
        args.push(target.to_str().unwrap_or_default());

        let output = std::process::Command::new("mount").args(&args).output()?;

        if !output.status.success() {
            return Err(MountError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        Ok(())
    }

    /// Unmount a filesystem.
    pub fn unmount(target: &Path) -> Result<(), MountError> {
        let output = std::process::Command::new("umount")
            .arg(target.to_str().unwrap_or_default())
            .output()?;

        if !output.status.success() {
            return Err(MountError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        Ok(())
    }

    /// Force unmount.
    pub fn force_unmount(target: &Path) -> Result<(), MountError> {
        let output = std::process::Command::new("umount")
            .args(["-f", target.to_str().unwrap_or_default()])
            .output()?;

        if !output.status.success() {
            return Err(MountError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        Ok(())
    }

    /// Mount devfs inside a jail root.
    pub fn mount_devfs(jail_root: &Path) -> Result<(), MountError> {
        let devfs_path = jail_root.join("dev");
        std::fs::create_dir_all(&devfs_path).map_err(MountError::Io)?;

        let output = std::process::Command::new("mount")
            .args([
                "-t",
                "devfs",
                "devfs",
                devfs_path.to_str().unwrap_or_default(),
            ])
            .output()?;

        if !output.status.success() {
            return Err(MountError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        Ok(())
    }
}

fn parse_mounts(table: &str, root: &Path) -> Result<Vec<std::path::PathBuf>, MountError> {
    use std::os::unix::ffi::OsStringExt;
    let mut paths = Vec::new();
    for line in table.lines().filter(|l| !l.trim().is_empty()) {
        let field = line
            .split_whitespace()
            .nth(1)
            .ok_or_else(|| MountError::CommandFailed("invalid mount table entry".into()))?;
        // mount -p escapes spaces, tabs and backslashes as octal fstab fields.
        let mut bytes = Vec::new();
        let mut input = field.as_bytes().iter().copied();
        while let Some(b) = input.next() {
            if b == b'\\' {
                let mut octal = 0u16;
                for _ in 0..3 {
                    let digit = input
                        .next()
                        .filter(|d| (b'0'..=b'7').contains(d))
                        .ok_or_else(|| {
                            MountError::CommandFailed("invalid mount path escape".into())
                        })?;
                    octal = octal * 8 + u16::from(digit - b'0');
                }
                bytes.push(
                    u8::try_from(octal).map_err(|_| {
                        MountError::CommandFailed("invalid mount path escape".into())
                    })?,
                );
            } else {
                bytes.push(b);
            }
        }
        let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(bytes));
        if path.starts_with(root) {
            paths.push(path);
        }
    }
    paths.sort_by(|a, b| b.cmp(a));
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mount_table_uses_path_boundaries_decodes_escapes_and_orders_children_first() {
        let table = "host /jails/app/root nullfs rw 0 0\nhost /jails/app/root/data nullfs rw 0 0\nhost /jails/app-other/root nullfs rw 0 0\n";
        assert_eq!(
            parse_mounts(table, Path::new("/jails/app")).expect("table"),
            vec![
                std::path::PathBuf::from("/jails/app/root/data"),
                std::path::PathBuf::from("/jails/app/root")
            ]
        );
        let escaped = r"host /jails/app\040space/root/data\134files nullfs rw 0 0";
        assert_eq!(
            parse_mounts(escaped, Path::new("/jails/app space")).expect("escaped path"),
            vec![std::path::PathBuf::from(
                r"/jails/app space/root/data\files"
            )]
        );
        assert!(parse_mounts("bad-entry", Path::new("/jails")).is_err());
    }
}
