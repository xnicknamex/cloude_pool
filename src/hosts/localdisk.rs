//! A storage account backed by a local directory. It simulates accounts for
//! M1-M7 with the real contract: immutable objects, exact lengths, bounded
//! streaming, durable publication, and configurable limits.
//!
//! Layout: `<root>/objects/<name>` holds published objects and
//! `<root>/staging/` holds puts in progress. A put writes and fsyncs a staging
//! file, then hard-links it into `objects/` (which fails if the name exists, so
//! nothing is overwritten), then fsyncs the directory on Unix. Staging files of
//! interrupted puts are removed when the account is opened.
//!
//! Byte and object-slot limits are simulation settings. Usage counters are an
//! in-memory admission estimate rebuilt from disk at open. A put cancelled
//! right after publication can leave the estimate low until the next open;
//! durable capacity reservations belong to placement, not here.
//! Listing reads the whole directory per page, which suits local simulation
//! only.

use std::io::{self, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::BackendError;
use super::backend::{
    Backend, Body, BoxFuture, Capabilities, Limit, ListCursor, ListPage, ObjectName, Quota, Sink,
    StoredObject, Usage, check_list_limit, check_range,
};

/// Streaming buffer size for puts and gets.
pub const STREAM_BUFFER: usize = 64 * 1024;

const OBJECTS_DIR: &str = "objects";
const STAGING_DIR: &str = "staging";

/// Settings of one localdisk account. `None` limits are reported as
/// [`Limit::Unknown`], never as unlimited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalDiskConfig {
    pub root: PathBuf,
    pub quota_bytes: Option<u64>,
    pub max_objects: Option<u64>,
    pub max_object_bytes: Option<u64>,
}

impl LocalDiskConfig {
    /// A root with all limits unknown.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            quota_bytes: None,
            max_objects: None,
            max_object_bytes: None,
        }
    }
}

#[derive(Debug)]
pub struct LocalDisk {
    config: LocalDiskConfig,
    objects: PathBuf,
    staging: PathBuf,
    used_bytes: AtomicU64,
    used_objects: AtomicU64,
    next_staging_id: AtomicU64,
}

fn limit(value: Option<u64>) -> Limit {
    value.map_or(Limit::Unknown, Limit::Finite)
}

fn io_error(e: io::Error) -> BackendError {
    match e.kind() {
        io::ErrorKind::NotFound => BackendError::NotFound,
        io::ErrorKind::StorageFull => BackendError::QuotaExceeded,
        _ => BackendError::Io(e),
    }
}

/// Errors on account infrastructure (not a named object): a missing
/// directory is an I/O failure of the account, not a missing object.
fn account_io_error(e: io::Error) -> BackendError {
    BackendError::Io(e)
}

#[cfg(unix)]
async fn sync_dir(path: &Path) -> io::Result<()> {
    fs::File::open(path).await?.sync_all().await
}

/// Windows cannot open a directory handle through std/Tokio without extra
/// flags; NTFS journals the link itself. Untested platform behavior.
#[cfg(not(unix))]
async fn sync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Releases an in-memory capacity reservation unless committed. This only
/// corrects an admission counter; it is not a rollback of stored data.
struct Reservation<'a> {
    disk: &'a LocalDisk,
    bytes: u64,
    armed: bool,
}

impl Reservation<'_> {
    fn commit(mut self) {
        self.armed = false;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.disk.release(self.bytes);
        }
    }
}

fn try_add(counter: &AtomicU64, amount: u64, max: Option<u64>) -> bool {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            let next = used.checked_add(amount)?;
            match max {
                Some(max) if next > max => None,
                _ => Some(next),
            }
        })
        .is_ok()
}

fn saturating_sub(counter: &AtomicU64, amount: u64) {
    counter.update(Ordering::AcqRel, Ordering::Acquire, |used| {
        used.saturating_sub(amount)
    });
}

impl LocalDisk {
    /// Opens an account rooted at an existing directory, creating its
    /// subdirectories, discarding interrupted puts, and counting usage.
    pub async fn open(config: LocalDiskConfig) -> Result<Self, BackendError> {
        let root_meta = fs::metadata(&config.root).await.map_err(account_io_error)?;
        if !root_meta.is_dir() {
            return Err(BackendError::InvalidRequest(
                "account root is not a directory",
            ));
        }
        let objects = config.root.join(OBJECTS_DIR);
        let staging = config.root.join(STAGING_DIR);
        fs::create_dir_all(&objects)
            .await
            .map_err(account_io_error)?;
        fs::create_dir_all(&staging)
            .await
            .map_err(account_io_error)?;

        let mut leftovers = fs::read_dir(&staging).await.map_err(account_io_error)?;
        while let Some(entry) = leftovers.next_entry().await.map_err(account_io_error)? {
            fs::remove_file(entry.path())
                .await
                .map_err(account_io_error)?;
        }

        let (mut bytes, mut count) = (0u64, 0u64);
        let mut entries = fs::read_dir(&objects).await.map_err(account_io_error)?;
        while let Some(entry) = entries.next_entry().await.map_err(account_io_error)? {
            let meta = entry.metadata().await.map_err(account_io_error)?;
            if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                count += 1;
            }
        }
        Ok(Self {
            config,
            objects,
            staging,
            used_bytes: AtomicU64::new(bytes),
            used_objects: AtomicU64::new(count),
            next_staging_id: AtomicU64::new(0),
        })
    }

    pub fn config(&self) -> &LocalDiskConfig {
        &self.config
    }

    fn object_path(&self, name: &ObjectName) -> PathBuf {
        self.objects.join(name.as_str())
    }

    fn reserve(&self, bytes: u64) -> Result<Reservation<'_>, BackendError> {
        if !try_add(&self.used_bytes, bytes, self.config.quota_bytes) {
            return Err(BackendError::QuotaExceeded);
        }
        if !try_add(&self.used_objects, 1, self.config.max_objects) {
            saturating_sub(&self.used_bytes, bytes);
            return Err(BackendError::ObjectSlotsExhausted);
        }
        Ok(Reservation {
            disk: self,
            bytes,
            armed: true,
        })
    }

    fn release(&self, bytes: u64) {
        saturating_sub(&self.used_bytes, bytes);
        saturating_sub(&self.used_objects, 1);
    }

    async fn put_inner(
        &self,
        name: &ObjectName,
        len: u64,
        body: Body<'_>,
    ) -> Result<StoredObject, BackendError> {
        if let Some(max) = self.config.max_object_bytes
            && len > max
        {
            return Err(BackendError::ObjectTooLarge { len, limit: max });
        }
        let target = self.object_path(name);
        if fs::try_exists(&target).await.map_err(BackendError::Io)? {
            return Err(BackendError::AlreadyExists);
        }
        let reservation = self.reserve(len)?;
        let id = self.next_staging_id.fetch_add(1, Ordering::Relaxed);
        let staged = self
            .staging
            .join(format!("{name}.{}.{id}.tmp", std::process::id()));
        let published = self.write_and_link(&staged, &target, len, body).await;
        // Best effort: a leftover staging file is removed at the next open.
        let _ = fs::remove_file(&staged).await;
        published?;
        reservation.commit();
        sync_dir(&self.objects).await.map_err(BackendError::Io)?;
        Ok(StoredObject {
            name: name.clone(),
            len,
        })
    }

    async fn write_and_link(
        &self,
        staged: &Path,
        target: &Path,
        len: u64,
        body: Body<'_>,
    ) -> Result<(), BackendError> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(staged)
            .await
            .map_err(io_error)?;
        let mut buf = vec![0u8; STREAM_BUFFER];
        let mut remaining = len;
        while remaining > 0 {
            let want =
                usize::try_from(remaining.min(STREAM_BUFFER as u64)).unwrap_or(STREAM_BUFFER);
            let n = body
                .read(&mut buf[..want])
                .await
                .map_err(BackendError::Stream)?;
            if n == 0 {
                return Err(BackendError::BodyTooShort {
                    expected: len,
                    got: len - remaining,
                });
            }
            file.write_all(&buf[..n]).await.map_err(io_error)?;
            remaining -= n as u64;
        }
        let mut probe = [0u8; 1];
        if body.read(&mut probe).await.map_err(BackendError::Stream)? != 0 {
            return Err(BackendError::BodyTooLong { expected: len });
        }
        file.sync_all().await.map_err(io_error)?;
        drop(file);
        match fs::hard_link(staged, target).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(BackendError::AlreadyExists),
            Err(e) => Err(io_error(e)),
        }
    }

    async fn get_inner(
        &self,
        name: &ObjectName,
        range: Range<u64>,
        sink: Sink<'_>,
    ) -> Result<(), BackendError> {
        let mut file = fs::File::open(self.object_path(name))
            .await
            .map_err(io_error)?;
        let object_len = file.metadata().await.map_err(io_error)?.len();
        check_range(&range, object_len)?;
        file.seek(SeekFrom::Start(range.start))
            .await
            .map_err(io_error)?;
        let mut buf = vec![0u8; STREAM_BUFFER];
        let mut remaining = range.end - range.start;
        while remaining > 0 {
            let want =
                usize::try_from(remaining.min(STREAM_BUFFER as u64)).unwrap_or(STREAM_BUFFER);
            let n = file.read(&mut buf[..want]).await.map_err(io_error)?;
            if n == 0 {
                return Err(BackendError::Integrity(
                    "object ended before its reported length",
                ));
            }
            sink.write_all(&buf[..n])
                .await
                .map_err(BackendError::Stream)?;
            remaining -= n as u64;
        }
        sink.flush().await.map_err(BackendError::Stream)
    }

    async fn head_inner(&self, name: &ObjectName) -> Result<StoredObject, BackendError> {
        let meta = fs::metadata(self.object_path(name))
            .await
            .map_err(io_error)?;
        if !meta.is_file() {
            return Err(BackendError::Integrity("object path is not a file"));
        }
        Ok(StoredObject {
            name: name.clone(),
            len: meta.len(),
        })
    }

    async fn list_inner(
        &self,
        prefix: &str,
        cursor: Option<&ListCursor>,
        limit: usize,
    ) -> Result<ListPage, BackendError> {
        check_list_limit(limit)?;
        let after = cursor.map(|c| c.0.as_str());
        let mut names = Vec::new();
        let mut entries = fs::read_dir(&self.objects)
            .await
            .map_err(account_io_error)?;
        while let Some(entry) = entries.next_entry().await.map_err(account_io_error)? {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with(prefix)
                && after.is_none_or(|after| name.as_str() > after)
                && let Ok(name) = ObjectName::new(name)
            {
                names.push(name);
            }
        }
        names.sort();
        let more = names.len() > limit;
        names.truncate(limit);
        let mut objects = Vec::with_capacity(names.len());
        for name in names {
            match self.head_inner(&name).await {
                Ok(object) => objects.push(object),
                // Deleted between the directory read and now.
                Err(BackendError::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        let next = match (more, objects.last()) {
            (true, Some(last)) => Some(ListCursor(last.name.as_str().to_owned())),
            _ => None,
        };
        Ok(ListPage { objects, next })
    }

    async fn delete_inner(&self, name: &ObjectName) -> Result<(), BackendError> {
        let path = self.object_path(name);
        let len = fs::metadata(&path).await.map_err(io_error)?.len();
        fs::remove_file(&path).await.map_err(io_error)?;
        self.release(len);
        sync_dir(&self.objects).await.map_err(BackendError::Io)
    }
}

impl Backend for LocalDisk {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            max_object_bytes: limit(self.config.max_object_bytes),
            consistent_listing: true,
        }
    }

    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            let meta = fs::metadata(&self.objects)
                .await
                .map_err(account_io_error)?;
            if meta.is_dir() {
                Ok(())
            } else {
                Err(BackendError::Integrity("objects path is not a directory"))
            }
        })
    }

    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>> {
        Box::pin(async move {
            Ok(Quota {
                bytes: Usage {
                    used: self.used_bytes.load(Ordering::Acquire),
                    limit: limit(self.config.quota_bytes),
                },
                objects: Usage {
                    used: self.used_objects.load(Ordering::Acquire),
                    limit: limit(self.config.max_objects),
                },
            })
        })
    }

    fn put<'a>(
        &'a self,
        name: &'a ObjectName,
        len: u64,
        body: Body<'a>,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(self.put_inner(name, len, body))
    }

    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(self.get_inner(name, range, sink))
    }

    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(self.head_inner(name))
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        Box::pin(self.list_inner(prefix, cursor, limit))
    }

    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(self.delete_inner(name))
    }
}
