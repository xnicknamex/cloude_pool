//! A plugin written against the SDK alone: one file per object in a folder.

use std::io::{ErrorKind, SeekFrom};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cloude_pool_backend::{
    AccountConfig, Backend, BackendError, BackendPlugin, Body, BoxFuture, Capabilities, Field,
    FieldError, FieldKind, FieldRole, Limit, ListCursor, ListPage, ObjectName, OpenError,
    OpenRequest, PluginInfo, Quota, STREAM_BUFFER, Sink, StoredObject, Usage, ValidConfig,
    check_fields, check_list_limit, check_range,
};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

static FIELDS: [Field; 1] =
    [Field::new("root", "Folder", FieldKind::LocalPath, FieldRole::Location).required()];
static INFO: PluginInfo = PluginInfo::new("@ID@", "0.1.0", "Example @X@").with_fields(&FIELDS);

pub static PLUGIN: Plugin = Plugin;

pub struct Plugin;

impl BackendPlugin for Plugin {
    fn info(&self) -> &'static PluginInfo {
        &INFO
    }

    fn validate(&self, config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>> {
        let checked = check_fields(&FIELDS, config)?;
        let root = checked.get("root").unwrap_or_default().to_owned();
        Ok(ValidConfig::new(root, checked.into_settings()))
    }

    fn open<'a>(
        &'a self,
        request: OpenRequest<'a>,
    ) -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>> {
        Box::pin(async move {
            let folder = Folder {
                root: request.storage_identity.into(),
                uploads: AtomicU64::new(0),
            };
            folder.check().await?;
            Ok(Arc::new(folder) as Arc<dyn Backend>)
        })
    }
}

struct Folder {
    root: PathBuf,
    uploads: AtomicU64,
}

impl Folder {
    /// G1: an absent object counts only while the folder is there.
    async fn absent(&self) -> BackendError {
        match self.check().await {
            Ok(()) => BackendError::NotFound,
            Err(e) => e,
        }
    }

    async fn open(&self, name: &ObjectName) -> Result<(fs::File, u64), BackendError> {
        match fs::File::open(self.root.join(name.as_str())).await {
            Ok(file) => {
                let len = file.metadata().await.map_err(BackendError::Io)?.len();
                Ok((file, len))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Err(self.absent().await),
            Err(e) => Err(BackendError::Io(e)),
        }
    }

    async fn receive(&self, to: &PathBuf, len: u64, body: Body<'_>) -> Result<(), BackendError> {
        let mut file = fs::File::create_new(to).await.map_err(BackendError::Io)?;
        let mut buffer = vec![0; STREAM_BUFFER];
        let mut got = 0;
        loop {
            let n = body.read(&mut buffer).await.map_err(BackendError::Stream)?;
            if n == 0 {
                break;
            }
            got += n as u64;
            if got > len {
                return Err(BackendError::BodyTooLong { expected: len });
            }
            file.write_all(&buffer[..n]).await.map_err(BackendError::Io)?;
        }
        if got < len {
            return Err(BackendError::BodyTooShort { expected: len, got });
        }
        file.sync_all().await.map_err(BackendError::Io)
    }
}

impl Backend for Folder {
    fn capabilities(&self) -> Capabilities {
        let mut capabilities = Capabilities::new(Limit::Finite(1 << 30));
        capabilities.read_after_write = true;
        capabilities.consistent_listing = true;
        capabilities
    }

    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async {
            match fs::metadata(&self.root).await {
                Ok(m) if m.is_dir() => Ok(()),
                _ => Err(BackendError::Unavailable),
            }
        })
    }

    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>> {
        Box::pin(async {
            let (mut bytes, mut objects) = (0, 0);
            let mut entries = fs::read_dir(&self.root).await.map_err(BackendError::Io)?;
            while let Some(entry) = entries.next_entry().await.map_err(BackendError::Io)? {
                bytes += entry.metadata().await.map_err(BackendError::Io)?.len();
                objects += 1;
            }
            let usage = |used, limit| Usage {
                used,
                limit: Limit::Finite(limit),
            };
            Ok(Quota::new(usage(bytes, 1 << 34), usage(objects, 1 << 20)))
        })
    }

    fn put<'a>(
        &'a self,
        name: &'a ObjectName,
        len: u64,
        body: Body<'a>,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(async move {
            // No object name starts with a dot.
            let upload = self.uploads.fetch_add(1, Ordering::Relaxed);
            let part = self.root.join(format!(".{upload}-{}", std::process::id()));
            let received = self.receive(&part, len, body).await;
            // A link never replaces an object.
            let done = match received {
                Ok(()) => match fs::hard_link(&part, self.root.join(name.as_str())).await {
                    Ok(()) => Ok(StoredObject {
                        name: name.clone(),
                        len,
                    }),
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                        Err(BackendError::AlreadyExists)
                    }
                    Err(e) => Err(BackendError::Io(e)),
                },
                Err(e) => Err(e),
            };
            let _ = fs::remove_file(&part).await;
            done
        })
    }

    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let (mut file, len) = self.open(name).await?;
            check_range(&range, len)?;
            file.seek(SeekFrom::Start(range.start))
                .await
                .map_err(BackendError::Io)?;
            let mut left = range.end - range.start;
            let mut buffer = vec![0; STREAM_BUFFER];
            while left > 0 {
                let want = buffer.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                let n = file.read(&mut buffer[..want]).await.map_err(BackendError::Io)?;
                if n == 0 {
                    return Err(BackendError::Integrity("short read"));
                }
                sink.write_all(&buffer[..n])
                    .await
                    .map_err(BackendError::Stream)?;
                left -= n as u64;
            }
            sink.flush().await.map_err(BackendError::Stream)
        })
    }

    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(async move {
            let (_, len) = self.open(name).await?;
            Ok(StoredObject {
                name: name.clone(),
                len,
            })
        })
    }

    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            match fs::remove_file(self.root.join(name.as_str())).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Err(self.absent().await),
                Err(e) => Err(BackendError::Io(e)),
            }
        })
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        Box::pin(async move {
            check_list_limit(limit)?;
            let mut objects = Vec::new();
            let mut entries = fs::read_dir(&self.root).await.map_err(BackendError::Io)?;
            while let Some(entry) = entries.next_entry().await.map_err(BackendError::Io)? {
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let after = cursor.is_none_or(|c| name.as_str() > c.as_str());
                if !name.starts_with('.') && name.starts_with(prefix) && after {
                    let len = entry.metadata().await.map_err(BackendError::Io)?.len();
                    objects.push(StoredObject {
                        name: ObjectName::new(name)?,
                        len,
                    });
                }
            }
            objects.sort_by(|a, b| a.name.cmp(&b.name));
            let more = objects.len() > limit;
            objects.truncate(limit);
            let last = objects.last().filter(|_| more);
            Ok(ListPage {
                next: last.map(|o| ListCursor::new(o.name.as_str())),
                objects,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keeps_the_contract() {
        let root = tempfile::tempdir().unwrap();
        let folder = Folder {
            root: root.path().into(),
            uploads: AtomicU64::new(0),
        };
        cloude_pool_backend::contract::run(&folder).await;
    }
}
