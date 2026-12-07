//! Validated local configuration.

use std::io;
use std::path::{Path, PathBuf};

/// File name of the metadata database inside the state directory.
pub const METADATA_FILE_NAME: &str = "metadata.sqlite3";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("state directory must be an absolute path: {}", .0.display())]
    NotAbsolute(PathBuf),
    #[error("state directory is not a directory: {}", .0.display())]
    NotADirectory(PathBuf),
    #[error("cannot access state directory {}: {source}", .path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("read connections must be between 1 and {max}, got {0}", max = ReadConnections::MAX)]
    InvalidReadConnections(u32),
}

/// Number of read-only SQLite connections. Reads run concurrently on
/// committed WAL snapshots.
///
/// There is deliberately no write-connection setting: all writes go through
/// exactly one writer connection. SQLite executes one write transaction at a
/// time regardless, so more writers would add contention, not throughput.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadConnections(u32);

impl ReadConnections {
    pub const DEFAULT: ReadConnections = ReadConnections(4);
    pub const MAX: u32 = 64;

    pub fn new(count: u32) -> Result<Self, ConfigError> {
        if count == 0 || count > Self::MAX {
            return Err(ConfigError::InvalidReadConnections(count));
        }
        Ok(Self(count))
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

impl Default for ReadConnections {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Local daemon configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    state_dir: PathBuf,
    read_connections: ReadConnections,
}

impl Config {
    /// Validates that `state_dir` is an absolute path to an existing
    /// directory. The directory is not created implicitly, so a mistyped
    /// path fails instead of silently starting an empty pool. The read
    /// connection count starts at its default.
    pub fn new(state_dir: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let state_dir = state_dir.into();
        if !state_dir.is_absolute() {
            return Err(ConfigError::NotAbsolute(state_dir));
        }
        let metadata = std::fs::metadata(&state_dir).map_err(|source| ConfigError::Io {
            path: state_dir.clone(),
            source,
        })?;
        if !metadata.is_dir() {
            return Err(ConfigError::NotADirectory(state_dir));
        }
        Ok(Self {
            state_dir,
            read_connections: ReadConnections::default(),
        })
    }

    /// Replaces the read connection count.
    pub fn with_read_connections(mut self, read_connections: ReadConnections) -> Self {
        self.read_connections = read_connections;
        self
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn read_connections(&self) -> ReadConnections {
        self.read_connections
    }

    /// Path of the SQLite metadata database.
    pub fn metadata_path(&self) -> PathBuf {
        self.state_dir.join(METADATA_FILE_NAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_existing_absolute_directory() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let config = Config::new(dir.path())?;
        assert_eq!(config.metadata_path(), dir.path().join(METADATA_FILE_NAME));
        Ok(())
    }

    #[test]
    fn rejects_relative_missing_and_file_paths() -> Result<(), Box<dyn std::error::Error>> {
        assert!(matches!(
            Config::new("relative/state"),
            Err(ConfigError::NotAbsolute(_))
        ));
        let dir = tempfile::tempdir()?;
        assert!(matches!(
            Config::new(dir.path().join("missing")),
            Err(ConfigError::Io { .. })
        ));
        let file = dir.path().join("file");
        std::fs::write(&file, b"x")?;
        assert!(matches!(
            Config::new(&file),
            Err(ConfigError::NotADirectory(_))
        ));
        Ok(())
    }

    #[test]
    fn read_connections_are_validated() {
        assert_eq!(ReadConnections::default().get(), 4);
        assert_eq!(
            ReadConnections::new(1).map(ReadConnections::get).ok(),
            Some(1)
        );
        assert!(ReadConnections::new(ReadConnections::MAX).is_ok());
        for bad in [0, ReadConnections::MAX + 1] {
            assert!(matches!(
                ReadConnections::new(bad),
                Err(ConfigError::InvalidReadConnections(n)) if n == bad
            ));
        }
    }
}
