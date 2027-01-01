//! Atomic file replacement shared across Branchyard crates.
//!
//! [`write_atomically`] writes bytes into a uniquely named temporary file in
//! the target's own directory (`O_CREAT | O_EXCL`), sets optional Unix mode
//! bits explicitly (overriding the process umask), flushes data and metadata
//! with `sync_all`, renames the temporary file over the target, and syncs the
//! parent directory. Any failure before the rename completes cleans up the
//! temporary file on a best-effort basis and returns the original error.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` to `path` atomically via a same-directory temporary file.
///
/// The parent directory must already exist. On Unix, when `mode` is `Some`,
/// the temporary file is created with those mode bits and explicitly
/// `chmod`ded before rename so the process umask cannot narrow or widen them.
/// On non-Unix platforms `mode` is ignored.
///
/// If writing, setting permissions, syncing, or renaming fails, the temporary
/// file is removed via [`crate::cleanup_file`] and the original [`io::Error`]
/// is returned.
pub fn write_atomically(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    write_atomically_inner(path, bytes, mode, |_| Ok(()))
}

fn write_atomically_inner(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    before_rename: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} does not name a file", path.display()),
        )
    })?;
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let (mut file, temp) = create_temp(dir, &name.to_string_lossy(), mode)?;

    let outcome = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        #[cfg(unix)]
        if let Some(bits) = mode {
            use std::os::unix::fs::PermissionsExt;
            // The umask may have narrowed the mode passed to open(2); set it explicitly.
            file.set_permissions(fs::Permissions::from_mode(bits))?;
        }
        file.sync_all()?;
        drop(file);
        before_rename(&temp)?;
        fs::rename(&temp, path)?;
        sync_dir(dir)?;
        Ok(())
    })();

    if outcome.is_err() {
        crate::cleanup_file(&temp);
    }
    outcome
}

fn create_temp(dir: &Path, name: &str, mode: Option<u32>) -> io::Result<(File, PathBuf)> {
    let pid = std::process::id();
    for _ in 0..8 {
        let mut salt = [0u8; 8];
        crate::rng::fill_random(&mut salt).map_err(io::Error::from)?;
        let nonce = u64::from_le_bytes(salt);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = dir.join(format!(".{name}.{pid}.{seq}.{nonce:016x}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(bits) = mode {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(bits);
        }
        #[cfg(not(unix))]
        let _ = mode;
        match options.open(&temp) {
            Ok(file) => return Ok((file, temp)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not allocate a unique temporary file beside {name} in {}",
            dir.display()
        ),
    ))
}

/// Sync the directory `dir`, so that a file just made or renamed in it is
/// found there after a power cut. A file system that cannot is left alone.
#[cfg(unix)]
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    match File::open(dir).and_then(|d| d.sync_all()) {
        Ok(()) => Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            ) =>
        {
            crate::best_effort(
                "sync parent directory after atomic write",
                Err::<(), _>(err),
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Nothing: only Unix syncs a directory.
#[cfg(not(unix))]
pub fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn entries(dir: &Path) -> Vec<OsString> {
        let mut names: Vec<OsString> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn replaces_existing_content_without_leaving_temp_files() {
        let dir = branchyard_testkit::Scratch::new("write-atomically");
        let path = dir.path().join("state.json");

        write_atomically(&path, b"first\n", None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first\n");
        assert_eq!(entries(dir.path()), [OsString::from("state.json")]);

        write_atomically(&path, b"second version\n", None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second version\n");
        assert_eq!(entries(dir.path()), [OsString::from("state.json")]);
    }

    #[test]
    fn injected_failure_leaves_no_temp_file_and_preserves_target() {
        let dir = branchyard_testkit::Scratch::new("write-atomically");
        let path = dir.path().join("keep.json");
        write_atomically(&path, b"original", None).unwrap();

        let err = write_atomically_inner(&path, b"replacement", Some(0o600), |temp| {
            assert!(temp.is_file(), "temp file must exist before rename");
            Err(io::Error::other("injected write barrier failure"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("injected write barrier failure"));
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert_eq!(entries(dir.path()), [OsString::from("keep.json")]);

        // Also verify real rename failure (target is a non-empty directory) cleans up its temp file.
        let blocking = dir.path().join("as-dir");
        fs::create_dir(&blocking).unwrap();
        fs::write(blocking.join("child"), b"x").unwrap();
        assert!(write_atomically(&blocking, b"data", None).is_err());
        assert_eq!(
            entries(dir.path()),
            [OsString::from("as-dir"), OsString::from("keep.json")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn applies_exact_unix_mode_bits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = branchyard_testkit::Scratch::new("write-atomically");
        let secret = dir.path().join("secret.key");
        write_atomically(&secret, b"key-material", Some(0o600)).unwrap();
        let mode = fs::metadata(&secret).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let script = dir.path().join("tool.sh");
        write_atomically(&script, b"#!/bin/sh\n", Some(0o755)).unwrap();
        let mode = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }
}
