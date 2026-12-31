use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NONCE: AtomicU64 = AtomicU64::new(0);

/// Per-user data root for tilde state. Mirrors session resolution:
/// `$XDG_DATA_HOME/tilde`, then `~/.local/share/tilde`, with
/// `LOCALAPPDATA`/`USERPROFILE` for Windows; falls back to the temp dir.
pub fn data_root() -> PathBuf {
    let env_path = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let base = env_path("XDG_DATA_HOME")
        .or_else(|| env_path("LOCALAPPDATA"))
        .or_else(|| {
            env_path("HOME")
                .or_else(|| env_path("USERPROFILE"))
                .map(|home| home.join(".local").join("share"))
        });
    let Some(base) = base else {
        return std::env::temp_dir().join("tilde");
    };
    base.join("tilde")
}

/// Ensures `path` exists as a directory only the current user can access (0700
/// on Unix). Existing ancestors are left alone; every newly created directory
/// and the leaf itself are tightened to 0700.
pub fn private_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        tighten_dir(path)?;
        return Ok(());
    }
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(error) => return Err(error),
    }
    tighten_dir(path)
}

fn tighten_dir(path: &Path) -> io::Result<()> {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a symlink", path.display()),
            ));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Creates a fresh private subdirectory of `parent` with a random name. Fails
/// noisily rather than reusing an existing path.
pub fn new_private_dir(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    private_dir(parent)?;
    for _ in 0..32 {
        let candidate = parent.join(format!("{prefix}-{}", random_token()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => {
                tighten_dir(&candidate)?;
                return Ok(candidate);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not allocate a private directory under {}",
            parent.display()
        ),
    ))
}

/// Writes `bytes` to a path that must not exist yet (`O_EXCL`/`create_new`),
/// mode 0600 on Unix. A partial file is removed when writing fails.
pub fn write_private_new_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.flush()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Tightens an existing regular file to 0600 on Unix.
pub fn tighten_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a symlink", path.display()),
            ));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Opens `path` for append, creating it mode 0600 and tightening an existing
/// file.
pub fn open_private_append(path: &Path) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    // LockFileEx (File::try_lock on Windows) requires a handle opened with
    // GENERIC_READ or GENERIC_WRITE; an append-only handle has neither.
    options.create(true).append(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    tighten_file(path)?;
    Ok(file)
}

/// Opens (creating if missing) the sidecar file that carries a session lock.
///
/// Windows byte-range locks are mandatory, so the lock cannot live on the log
/// itself without blocking every other read of the log.
#[cfg(windows)]
pub fn open_private_lock(path: &Path) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    let file = options.open(path)?;
    tighten_file(path)?;
    Ok(file)
}

/// Creates or truncates `path` (0600 on Unix) and writes `bytes`.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    drop(file);
    tighten_file(path)
}

/// Copies `source` into a new 0600 file at `target` (`create_new`). A partial
/// target is removed when the copy fails.
pub fn copy_private_new_file(source: &Path, target: &Path) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut input = fs::File::open(source)?;
    let mut output = options.open(target)?;
    if let Err(error) = io::copy(&mut input, &mut output).and_then(|_| output.flush()) {
        drop(output);
        let _ = fs::remove_file(target);
        return Err(error);
    }
    drop(output);
    tighten_file(target)
}

/// 128-bit random hex token for private directory and temp-file names.
pub fn random_token() -> String {
    #[cfg(unix)]
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        let mut bytes = [0u8; 16];
        if file.read_exact(&mut bytes).is_ok() {
            let mut token = String::with_capacity(32);
            for byte in bytes {
                token.push_str(&format!("{byte:02x}"));
            }
            return token;
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{nanos}:{}:{nonce}", std::process::id());
    let hash = blake3::hash(seed.as_bytes()).to_hex();
    hash.as_str()[..32].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_dirs_and_files_are_owner_only() {
        let parent = std::env::temp_dir().join(format!(
            "tilde-storage-{}-{}",
            std::process::id(),
            random_token()
        ));
        let dir = new_private_dir(&parent, "run").unwrap();
        let file = dir.join("blob");
        write_private_new_file(&file, b"secret").unwrap();
        assert!(write_private_new_file(&file, b"again").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let appended = dir.join("log.jsonl");
        open_private_append(&appended).unwrap();
        write_private_file(&appended, b"line\n").unwrap();
        let copy_source = dir.join("blob");
        let copy_target = dir.join("copy");
        copy_private_new_file(&copy_source, &copy_target).unwrap();
        assert!(copy_private_new_file(&copy_source, &copy_target).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [&appended, &copy_target] {
                assert_eq!(
                    fs::metadata(file).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
        let _ = fs::remove_dir_all(&parent);
    }
}
