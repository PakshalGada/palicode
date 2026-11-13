//! Atomic file writes.
//!
//! Mutating tools write through [`write_atomic`] so a crash never leaves a
//! partially written file: content lands in a sibling temp file, is fsynced,
//! then renamed over the target. Existing mode bits are preserved.

use anyhow::{Context, Result};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Write `bytes` to `path` atomically (temp file + fsync + rename), keeping
/// the target's mode bits when the file already exists.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create {}", parent.display()))?;
    let temp = temp_sibling(path);
    {
        let mut file = std::fs::File::create(&temp)
            .with_context(|| format!("cannot create temp file {}", temp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("cannot write {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("cannot fsync {}", temp.display()))?;
    }
    // Preserve mode bits across the rename. The temp file gets the process
    // umask mode, so copy the existing target's permissions.
    if let Ok(metadata) = std::fs::metadata(path) {
        copy_permissions(&metadata, &temp);
    }
    std::fs::rename(&temp, path)
        .with_context(|| format!("cannot replace {} with {}", path.display(), temp.display()))?;
    Ok(())
}

fn temp_sibling(path: &Path) -> std::path::PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| "palicode".into());
    name.push(format!(".tmp-{stamp}-{:x}", std::process::id()));
    path.with_file_name(name)
}

#[cfg(unix)]
fn copy_permissions(metadata: &std::fs::Metadata, temp: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = metadata.permissions().mode();
    let _ = std::fs::set_permissions(temp, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn copy_permissions(_metadata: &std::fs::Metadata, _temp: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn writes_atomically_and_replaces_content() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "old").unwrap();
        write_atomic(&path, b"new content").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new content");
        // No temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| name.contains(".tmp-"))
                    .unwrap_or(false)
            })
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn preserves_mode_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("script.sh");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_atomic(&path, b"#!/bin/sh\necho hi\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn creates_missing_parents() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested/dir/file.txt");
        write_atomic(&path, b"hi").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hi");
    }
}
