//! A storage account backed by a local directory. It simulates accounts for
//! M1-M7 with the real contract: immutable objects, exact lengths, bounded
//! streaming, durable publication, and configurable limits.
//!
//! Layout: `<root>/objects/<name>` holds published objects and
//! `<root>/staging/` holds puts in progress. A put writes and fsyncs a staging
//! file, then hard-links it into `objects/` (which fails if the name exists, so
//! nothing is overwritten), then fsyncs the directory on Unix. A failure after
//! the link is an unknown outcome, never "not stored". Staging files of
//! interrupted puts are removed when the account is opened; those of puts
//! still running on an earlier instance of the account are left alone.
//!
//! Byte and object-slot limits are simulation settings. Usage counters are an
//! in-memory admission estimate rebuilt from disk at open. A put cancelled
//! right after publication can leave the estimate low until the next open;
//! durable capacity reservations belong to placement, not here.
//! Listing reads the whole directory per page, which suits local simulation
//! only.

use std::collections::BTreeSet;
use std::io::{self, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use std::sync::Arc;

use cloude_pool_backend::{
    AccountConfig, BackendPlugin, Field, FieldError, FieldKind, FieldRole, OpenError, OpenRequest,
    PluginInfo, Settings, ValidConfig, check_fields,
};

use super::{
    Backend, BackendError, Body, BoxFuture, Capabilities, Limit, ListCursor, ListPage, ObjectName,
    Quota, STREAM_BUFFER, Sink, StoredObject, Usage, check_list_limit, check_range,
};

const OBJECTS_DIR: &str = "objects";
const STAGING_DIR: &str = "staging";

/// Staging files of puts running in this process. An account can be opened
/// again (changed settings) while its earlier instance still writes.
static IN_USE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
/// Makes staging names unique across the instances of an account.
static NEXT_STAGING_ID: AtomicU64 = AtomicU64::new(0);

fn in_use() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    // A panic elsewhere cannot leave a plain set inconsistent.
    IN_USE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keeps a put's staging file from being taken for a leftover, until the put
/// ends or is dropped.
struct StagingFile(PathBuf);

impl StagingFile {
    fn claim(path: PathBuf) -> Self {
        in_use().insert(path.clone());
        Self(path)
    }
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        in_use().remove(&self.0);
    }
}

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
    /// Test hook: the next put fails right after publishing its object.
    #[cfg(test)]
    fail_after_publish: std::sync::atomic::AtomicBool,
    /// Test hook: the next listing deletes its page's objects after reading
    /// the directory, as a concurrent delete would.
    #[cfg(test)]
    delete_listed: std::sync::atomic::AtomicBool,
}

fn limit(value: Option<u64>) -> Limit {
    value.map_or(Limit::Unknown, Limit::Finite)
}

/// A missing path is never mapped here: only [`LocalDisk::object_result`]
/// may report [`BackendError::NotFound`], after it has confirmed the
/// account (G1).
fn io_error(e: io::Error) -> BackendError {
    match e.kind() {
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
            let path = entry.path();
            if in_use().contains(&path) {
                continue;
            }
            match fs::remove_file(&path).await {
                // Its put ended just now.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                result => result.map_err(account_io_error)?,
            }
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
            #[cfg(test)]
            fail_after_publish: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            delete_listed: std::sync::atomic::AtomicBool::new(false),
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
        let id = NEXT_STAGING_ID.fetch_add(1, Ordering::Relaxed);
        let staged = StagingFile::claim(
            self.staging
                .join(format!("{name}.{}.{id}.tmp", std::process::id())),
        );
        let published = self.write_and_link(&staged.0, &target, len, body).await;
        // Best effort: a leftover staging file is removed at the next open.
        let _ = fs::remove_file(&staged.0).await;
        drop(staged);
        published?;
        reservation.commit();
        // The object is published: an error from here on cannot mean that
        // nothing was stored (G2), so it is an unknown outcome.
        self.sync_published()
            .await
            .map_err(|_| BackendError::UnknownOutcome)?;
        Ok(StoredObject {
            name: name.clone(),
            len,
        })
    }

    /// Makes the link of a published object durable.
    async fn sync_published(&self) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_after_publish.swap(false, Ordering::AcqRel) {
            return Err(io::Error::other("injected failure after publication"));
        }
        sync_dir(&self.objects).await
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

    /// G1: a missing object path is `NotFound` only while the account's
    /// `objects` directory is there. If the directory is gone (an unmounted
    /// disk, a moved folder), the account is broken, not the object absent.
    async fn object_result<T>(&self, result: io::Result<T>) -> Result<T, BackendError> {
        match result {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.check().await?;
                Err(BackendError::NotFound)
            }
            other => other.map_err(io_error),
        }
    }

    async fn get_inner(
        &self,
        name: &ObjectName,
        range: Range<u64>,
        sink: Sink<'_>,
    ) -> Result<(), BackendError> {
        let mut file = self
            .object_result(fs::File::open(self.object_path(name)).await)
            .await?;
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
        let meta = self
            .object_result(fs::metadata(self.object_path(name)).await)
            .await?;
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
        let after = cursor.map(ListCursor::as_str);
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
        // From the page's last name, not its last object: if every object
        // on the page was deleted meanwhile, the rest must still be listed.
        let next = match (more, names.last()) {
            (true, Some(last)) => Some(ListCursor::new(last.as_str())),
            _ => None,
        };
        #[cfg(test)]
        if self.delete_listed.swap(false, Ordering::AcqRel) {
            for name in &names {
                fs::remove_file(self.object_path(name))
                    .await
                    .map_err(account_io_error)?;
            }
        }
        let mut objects = Vec::with_capacity(names.len());
        for name in names {
            match self.head_inner(&name).await {
                Ok(object) => objects.push(object),
                // Deleted between the directory read and now.
                Err(BackendError::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(ListPage { objects, next })
    }

    async fn delete_inner(&self, name: &ObjectName) -> Result<(), BackendError> {
        let path = self.object_path(name);
        let len = self.object_result(fs::metadata(&path).await).await?.len();
        self.object_result(fs::remove_file(&path).await).await?;
        self.release(len);
        sync_dir(&self.objects).await.map_err(BackendError::Io)
    }
}

impl Backend for LocalDisk {
    /// G3, G4, and G5: a put is published by one hard link before it
    /// returns, an ambiguous put has finished when it returns, and listings
    /// read the directory.
    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::new(limit(self.config.max_object_bytes));
        caps.read_after_write = true;
        caps.settled_put_absence = true;
        caps.consistent_listing = true;
        caps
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
            Ok(Quota::new(
                Usage {
                    used: self.used_bytes.load(Ordering::Acquire),
                    limit: limit(self.config.quota_bytes),
                },
                Usage {
                    used: self.used_objects.load(Ordering::Acquire),
                    limit: limit(self.config.max_objects),
                },
            ))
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

/// The built-in plugin `localdisk`: a local directory as a simulated
/// account. Its root is the storage identity; the registry keeps its own
/// checks (canonical, non-overlapping roots outside the state directory)
/// and its `localdisk_*` columns.
#[derive(Debug)]
pub struct LocalDiskPlugin;

/// The one instance of the built-in plugin.
pub static LOCALDISK: LocalDiskPlugin = LocalDiskPlugin;

/// Every value the registry can store (SQLite integers).
const MAX_SETTING: u64 = i64::MAX as u64;

static LOCALDISK_FIELDS: [Field; 4] = [
    Field::new("root", "Folder", FieldKind::LocalPath, FieldRole::Location)
        .required()
        .with_help(
            "An existing absolute directory. No other account's folder may equal, \
             contain, or lie within it, nor may the state directory.",
        ),
    Field::new(
        "quota_bytes",
        "Byte quota",
        FieldKind::Integer {
            min: 0,
            max: MAX_SETTING,
        },
        FieldRole::Setting,
    )
    .with_help("Simulated byte quota; unknown when empty."),
    Field::new(
        "max_objects",
        "Object limit",
        FieldKind::Integer {
            min: 0,
            max: MAX_SETTING,
        },
        FieldRole::Setting,
    )
    .with_help("Simulated object slots; unknown when empty."),
    Field::new(
        "max_object_bytes",
        "Largest object",
        FieldKind::Integer {
            min: 1,
            max: MAX_SETTING,
        },
        FieldRole::Setting,
    )
    .with_help("Largest object in bytes; unknown when empty."),
];

static LOCALDISK_INFO: PluginInfo =
    PluginInfo::new("localdisk", env!("CARGO_PKG_VERSION"), "Local folder")
        .with_description("A local directory that simulates a storage account (M1-M7).")
        .with_failure_domain_hint("local")
        .with_fields(&LOCALDISK_FIELDS)
        .with_layout(LOCALDISK_LAYOUT);

/// `<root>/objects/<name>`, the only layout localdisk ever issued.
const LOCALDISK_LAYOUT: u32 = 1;

impl LocalDiskPlugin {
    /// The plugin's open request parts for a registry configuration: the
    /// root as storage identity, the layout, and the limits as settings.
    pub fn stored_parts(config: &LocalDiskConfig) -> Result<(String, u32, Settings), BackendError> {
        let root = config
            .root
            .to_str()
            .ok_or(BackendError::InvalidRequest("account root is not UTF-8"))?;
        let mut settings = Settings::new();
        for (key, value) in [
            ("quota_bytes", config.quota_bytes),
            ("max_objects", config.max_objects),
            ("max_object_bytes", config.max_object_bytes),
        ] {
            if let Some(value) = value {
                settings = settings.with(key, value.to_string());
            }
        }
        Ok((root.to_owned(), LOCALDISK_LAYOUT, settings))
    }
}

impl BackendPlugin for LocalDiskPlugin {
    fn info(&self) -> &'static PluginInfo {
        &LOCALDISK_INFO
    }

    /// The descriptor checks, then the root: canonical, an existing
    /// directory, and UTF-8, as the registry requires.
    fn validate(&self, config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>> {
        let checked = check_fields(&LOCALDISK_FIELDS, config)?;
        let root = checked.get("root").unwrap_or_default();
        let canonical = Path::new(root).canonicalize().map_err(|_| {
            vec![FieldError::new(
                "root",
                "does not exist or is not reachable",
            )]
        })?;
        if !canonical.is_dir() {
            return Err(vec![FieldError::new("root", "is not a directory")]);
        }
        let Some(identity) = canonical.to_str() else {
            return Err(vec![FieldError::new("root", "is not valid UTF-8")]);
        };
        Ok(ValidConfig::new(identity, checked.into_settings()))
    }

    fn open<'a>(
        &'a self,
        request: OpenRequest<'a>,
    ) -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>> {
        Box::pin(async move {
            if request.layout != LOCALDISK_LAYOUT {
                return Err(OpenError::LayoutUnsupported(request.layout));
            }
            let settings = request.settings;
            if let Some((key, _)) = settings.iter().find(|(key, _)| {
                !LOCALDISK_FIELDS
                    .iter()
                    .any(|f| f.key == *key && f.role == FieldRole::Setting)
            }) {
                return Err(OpenError::InvalidConfiguration(format!(
                    "unknown setting {key:?}"
                )));
            }
            let config = LocalDiskConfig {
                root: PathBuf::from(request.storage_identity),
                quota_bytes: settings.get_u64("quota_bytes")?,
                max_objects: settings.get_u64("max_objects")?,
                max_object_bytes: settings.get_u64("max_object_bytes")?,
            };
            if config.max_object_bytes == Some(0) {
                return Err(OpenError::InvalidConfiguration(
                    "max_object_bytes is 0".into(),
                ));
            }
            let disk: Arc<dyn Backend> = Arc::new(LocalDisk::open(config).await?);
            Ok(disk)
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// F13: an error after the hard link published the object is an
    /// unknown outcome, and the object is really there.
    #[tokio::test]
    async fn a_failure_after_publication_is_an_unknown_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let disk = LocalDisk::open(LocalDiskConfig::new(dir.path()))
            .await
            .unwrap();
        let name = ObjectName::new("published").unwrap();
        disk.fail_after_publish.store(true, Ordering::Release);
        let mut body: &[u8] = &[1, 2, 3];
        let result = disk.put(&name, 3, &mut body).await;
        assert!(
            matches!(result, Err(BackendError::UnknownOutcome)),
            "{result:?}"
        );
        assert_eq!(disk.head(&name).await.unwrap().len, 3);
        let mut out = Vec::new();
        disk.get(&name, 0..3, &mut out).await.unwrap();
        assert_eq!(out, [1, 2, 3]);
        let quota = disk.quota().await.unwrap();
        assert_eq!((quota.bytes.used, quota.objects.used), (3, 1));

        // The hook fires once; later puts are unaffected.
        let mut body: &[u8] = &[4];
        disk.put(&ObjectName::new("next").unwrap(), 1, &mut body)
            .await
            .unwrap();
    }

    /// A page whose objects were all deleted during the listing still
    /// carries a cursor, so the objects after it are listed.
    #[tokio::test]
    async fn a_page_emptied_during_the_listing_keeps_its_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let disk = LocalDisk::open(LocalDiskConfig::new(dir.path()))
            .await
            .unwrap();
        for name in ["a", "b", "c"] {
            let mut body: &[u8] = &[1];
            disk.put(&ObjectName::new(name).unwrap(), 1, &mut body)
                .await
                .unwrap();
        }
        disk.delete_listed.store(true, Ordering::Release);
        let page = disk.list("", None, 2).await.unwrap();
        assert!(page.objects.is_empty());
        assert!(page.next.is_some(), "no cursor past the emptied page");
        let cursor = page.next.unwrap();
        let rest = disk.list("", Some(&cursor), 2).await.unwrap();
        let names: Vec<&str> = rest.objects.iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["c"]);
        assert!(rest.next.is_none());
    }
}
