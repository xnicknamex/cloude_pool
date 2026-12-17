//! Exclusive ownership of a state directory by one daemon process.
//!
//! The lock is an OS advisory lock (`flock` on Unix, `LockFileEx` on
//! Windows) on `<state_dir>/cloude_pool.lock`. The OS releases it when the
//! holding process exits for any reason, including a crash or kill, so a
//! stale lock file never blocks a restart. The file's existence means
//! nothing; only the held lock does.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use crate::config::Config;

/// File name of the lock file inside the state directory.
pub const LOCK_FILE_NAME: &str = "cloude_pool.lock";

#[derive(Debug, thiserror::Error)]
pub enum StateLockError {
    #[error("state directory {} is in use by another cloude_pool process", .0.display())]
    AlreadyLocked(PathBuf),
    #[error("cannot lock state directory {}: {source}", .path.display())]
    Io { path: PathBuf, source: io::Error },
}

/// Proof that this process exclusively owns a state directory. Required to
/// open the metadata store. Released when dropped or when the process ends.
#[derive(Debug)]
pub struct StateLock {
    state_dir: PathBuf,
    metadata_path: PathBuf,
    // Held only for its OS lock.
    _file: File,
}

impl StateLock {
    /// Takes the lock without waiting; fails if another holder exists,
    /// including another `StateLock` in this same process.
    pub fn acquire(config: &Config) -> Result<Self, StateLockError> {
        let path = config.state_dir().join(LOCK_FILE_NAME);
        let io_error = |source| StateLockError::Io {
            path: path.clone(),
            source,
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(io_error)?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                state_dir: config.state_dir().to_path_buf(),
                metadata_path: config.metadata_path(),
                _file: file,
            }),
            Err(TryLockError::WouldBlock) => Err(StateLockError::AlreadyLocked(
                config.state_dir().to_path_buf(),
            )),
            Err(TryLockError::Error(source)) => Err(io_error(source)),
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Path of the metadata database inside the locked directory.
    pub fn metadata_path(&self) -> &Path {
        &self.metadata_path
    }
}

/// Creates `dir`, on Unix for the owner only. Fails if it exists.
pub(crate) async fn create_private_dir(dir: &Path) -> io::Result<()> {
    // Only Unix sets a mode; elsewhere the builder is used as created.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_holder_is_refused_until_the_first_releases() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let config = Config::new(dir.path())?;
        let first = StateLock::acquire(&config)?;
        assert!(matches!(
            StateLock::acquire(&config),
            Err(StateLockError::AlreadyLocked(_))
        ));
        drop(first);
        let again = StateLock::acquire(&config)?;
        assert_eq!(again.metadata_path(), config.metadata_path());
        Ok(())
    }

    #[test]
    fn different_state_directories_lock_independently() -> Result<(), Box<dyn std::error::Error>> {
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let _lock_a = StateLock::acquire(&Config::new(a.path())?)?;
        let _lock_b = StateLock::acquire(&Config::new(b.path())?)?;
        Ok(())
    }
}
