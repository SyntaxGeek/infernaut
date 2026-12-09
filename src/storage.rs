//! Small filesystem primitives shared by credentials and the configuration editor.
use std::io::Write;
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

/// The lock file stays in place; dropping the handle releases the OS lock.
pub fn lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("failed to open lock {}", path.display()))?;
    file.try_lock().with_context(|| {
        format!(
            "another process is updating {}; retry shortly",
            path.display()
        )
    })?;
    Ok(file)
}

/// The gateway state directory: `$HOME/.infernaut`.
pub fn state_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        anyhow::anyhow!("HOME is not set; cannot resolve gateway state directory")
    })?;
    Ok(PathBuf::from(home).join(".infernaut"))
}

/// Write `bytes` to `path` through a same-directory temp file and an atomic
/// rename, so readers never observe a partially written snapshot.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new(""));
    if !dir.as_os_str().is_empty() {
        fs::create_dir_all(dir)
            .with_context(|| format!("failed to create directory {}", dir.display()))?;
    }
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("infernaut");
    let unique = std::time::UNIX_EPOCH
        .elapsed()
        .map(|since| since.as_nanos())
        .unwrap_or_default();
    let temp = dir.join(format!(".{stem}-{}-{unique}.tmp", std::process::id()));
    let written = (|| -> Result<()> {
        let mut file = File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written?;
    fs::rename(&temp, path)
        .with_context(|| format!("failed to replace {} atomically", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lock_excludes_other_handles_and_releases_on_drop() {
        let path = std::env::temp_dir().join(format!("infernaut-lock-{}", rand::random::<u128>()));
        let first = lock(&path).unwrap();
        assert!(lock(&path).is_err());
        drop(first);
        drop(lock(&path).unwrap());
        std::fs::remove_file(path).unwrap();
    }
}
