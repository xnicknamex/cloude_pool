//! Test-only hoster plugins with localdisk's behavior under their own ids.

use std::sync::Arc;

use cloude_pool::clock::SystemClock;
use cloude_pool::hosts::{FaultyBackend, LOCALDISK, LocalDisk, LocalDiskConfig};
use cloude_pool_backend::{
    AccountConfig, Backend, BackendError, BackendPlugin, Body, BoxFuture, Capabilities,
    CredentialStore, Field, FieldError, FieldKind, FieldRole, ListCursor, ListPage, ObjectName,
    OpenError, OpenRequest, PluginInfo, Quota, Secret, Sink, StoredObject, ValidConfig,
    check_fields,
};

pub struct FolderPlugin(pub &'static PluginInfo);

#[allow(dead_code)]
pub static FOLDER: FolderPlugin = FolderPlugin(&PluginInfo::new("test.folder", "1", "Test folder"));

impl BackendPlugin for FolderPlugin {
    fn info(&self) -> &'static PluginInfo {
        self.0
    }

    fn validate(&self, config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>> {
        LOCALDISK.validate(config)
    }

    fn open<'a>(
        &'a self,
        request: OpenRequest<'a>,
    ) -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>> {
        LOCALDISK.open(request)
    }
}

/// Needs a confirmed provider account: the text of the file
/// `provider-account` in the account's folder when it is opened.
pub struct IdentifiedPlugin;

#[allow(dead_code)]
pub static IDENTIFIED: IdentifiedPlugin = IdentifiedPlugin;

static IDENTIFIED_INFO: PluginInfo =
    PluginInfo::new("test.identified", "1", "Test provider").with_provider_account();

impl BackendPlugin for IdentifiedPlugin {
    fn info(&self) -> &'static PluginInfo {
        &IDENTIFIED_INFO
    }

    fn validate(&self, config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>> {
        LOCALDISK.validate(config)
    }

    fn open<'a>(
        &'a self,
        request: OpenRequest<'a>,
    ) -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>> {
        Box::pin(async move {
            let mut config = LocalDiskConfig::new(request.storage_identity);
            config.quota_bytes = request.settings.get_u64("quota_bytes")?;
            config.max_objects = request.settings.get_u64("max_objects")?;
            config.max_object_bytes = request.settings.get_u64("max_object_bytes")?;
            let identity = std::fs::read_to_string(config.root.join("provider-account")).ok();
            let disk = LocalDisk::open(config).await?;
            let backend = FaultyBackend::new(disk, Arc::new(SystemClock::new()));
            backend.faults().set_provider_account(identity.as_deref());
            Ok(Arc::new(backend) as Arc<dyn Backend>)
        })
    }
}

/// One field of every kind. The storage identity is `<region>:<folder>`;
/// it opens as localdisk on the folder.
pub struct FormPlugin;

#[allow(dead_code)]
pub static FORM: FormPlugin = FormPlugin;

static FORM_FIELDS: [Field; 5] = [
    Field::new("path", "Folder", FieldKind::LocalPath, FieldRole::Location)
        .required()
        .with_help("Where the objects go."),
    Field::new(
        "region",
        "Region",
        FieldKind::Choice(&["eu", "us"]),
        FieldRole::Location,
    )
    .required(),
    Field::new("note", "Note", FieldKind::Text, FieldRole::Setting),
    Field::new(
        "parts",
        "Parts",
        FieldKind::Integer { min: 1, max: 10 },
        FieldRole::Setting,
    ),
    Field::new("fast", "Fast", FieldKind::Bool, FieldRole::Setting),
];

static FORM_INFO: PluginInfo = PluginInfo::new("test.form", "1", "Test form")
    .with_description("Every field kind.")
    .with_failure_domain_hint("test-region")
    .with_fields(&FORM_FIELDS);

impl BackendPlugin for FormPlugin {
    fn info(&self) -> &'static PluginInfo {
        &FORM_INFO
    }

    fn validate(&self, config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>> {
        let checked = check_fields(&FORM_FIELDS, config)?;
        let identity = format!(
            "{}:{}",
            checked.get("region").unwrap_or_default(),
            checked.get("path").unwrap_or_default()
        );
        Ok(ValidConfig::new(identity, checked.into_settings()))
    }

    fn open<'a>(
        &'a self,
        request: OpenRequest<'a>,
    ) -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>> {
        Box::pin(async move {
            let (_, path) = request.storage_identity.split_once(':').unwrap_or_default();
            let mut config = LocalDiskConfig::new(path);
            config.quota_bytes = Some(1 << 30);
            config.max_objects = Some(1000);
            config.max_object_bytes = Some(1 << 20);
            Ok(Arc::new(LocalDisk::open(config).await?) as Arc<dyn Backend>)
        })
    }
}

/// Counts every call of its plugin methods, to show that a plugin in the
/// build is never asked anything without an account.
pub struct QuietPlugin;

#[allow(dead_code)]
pub static QUIET: QuietPlugin = QuietPlugin;
#[allow(dead_code)]
pub static QUIET_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

static QUIET_INFO: PluginInfo =
    PluginInfo::new("test.quiet", "1", "Test quiet").with_fields(&FORM_FIELDS);

impl BackendPlugin for QuietPlugin {
    fn info(&self) -> &'static PluginInfo {
        &QUIET_INFO
    }

    fn validate(&self, config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>> {
        QUIET_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        FORM.validate(config)
    }

    fn open<'a>(
        &'a self,
        request: OpenRequest<'a>,
    ) -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>> {
        QUIET_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        FORM.open(request)
    }
}

/// A synthetic provider with logins. Its state is in the account's folder:
/// `valid` lists the tokens it accepts, `<principal>:<rest>` each. While
/// `rotate` exists, every use of a token invalidates it for a new one; if
/// `lose` exists too, the client dies before it can store that one.
pub struct TokenPlugin;

#[allow(dead_code)]
pub static TOKEN: TokenPlugin = TokenPlugin;

static TOKEN_FIELDS: [Field; 3] = [
    Field::new("root", "Folder", FieldKind::LocalPath, FieldRole::Location).required(),
    Field::secret("token", "Token").required(),
    Field::new("note", "Note", FieldKind::Text, FieldRole::Setting),
];

static TOKEN_INFO: PluginInfo = PluginInfo::new("test.token", "1", "Test login")
    .with_fields(&TOKEN_FIELDS)
    .with_provider_account();

impl BackendPlugin for TokenPlugin {
    fn info(&self) -> &'static PluginInfo {
        &TOKEN_INFO
    }

    fn validate(&self, config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>> {
        let checked = check_fields(&TOKEN_FIELDS, config)?;
        let root = checked.get("root").unwrap_or_default().to_owned();
        Ok(ValidConfig::new(root, checked.into_settings()))
    }

    fn open<'a>(
        &'a self,
        request: OpenRequest<'a>,
    ) -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>> {
        Box::pin(async move {
            let mut config = LocalDiskConfig::new(request.storage_identity);
            config.quota_bytes = Some(1 << 30);
            config.max_objects = Some(1000);
            config.max_object_bytes = Some(64 << 20);
            let credentials = request.credentials.cloned().ok_or_else(|| {
                OpenError::InvalidConfiguration("no credential handle".to_owned())
            })?;
            Ok(Arc::new(TokenBackend {
                root: config.root.clone(),
                disk: LocalDisk::open(config).await?,
                confirmed: request.provider_account.map(str::to_owned),
                credentials,
                unstored: tokio::sync::Mutex::new(None),
            }) as Arc<dyn Backend>)
        })
    }
}

struct TokenBackend {
    root: std::path::PathBuf,
    disk: LocalDisk,
    confirmed: Option<String>,
    credentials: Arc<dyn CredentialStore>,
    /// A newer token that could not be stored. Its lock makes refreshes
    /// single-flight.
    unstored: tokio::sync::Mutex<Option<String>>,
}

impl TokenBackend {
    /// Uses the token once and returns the principal it belongs to.
    async fn login(&self) -> Result<String, BackendError> {
        let mut unstored = self.unstored.lock().await;
        let stored = self
            .credentials
            .current()
            .await
            .map_err(|_| BackendError::Unavailable)?
            .ok_or(BackendError::AuthExpired)?;
        let token = unstored
            .clone()
            .unwrap_or_else(|| stored.secret.expose().to_owned());
        let valid = self.root.join("valid");
        let accepted = std::fs::read_to_string(&valid).map_err(BackendError::Io)?;
        if !accepted.lines().any(|line| line == token) {
            return Err(BackendError::AuthExpired);
        }
        let principal = token.split(':').next().unwrap_or_default().to_owned();
        if self.confirmed.as_ref().is_some_and(|c| *c != principal) {
            return Err(BackendError::IdentityMismatch);
        }
        if self.root.join("rotate").exists() {
            let next = format!("{token}+");
            let lines: Vec<&str> = accepted
                .lines()
                .map(|line| if line == token { next.as_str() } else { line })
                .collect();
            std::fs::write(&valid, lines.join("\n")).map_err(BackendError::Io)?;
            if self.root.join("lose").exists() {
                return Err(BackendError::Unavailable);
            }
            *unstored = match self
                .credentials
                .replace(Secret::new(next.as_str()), stored.generation)
                .await
            {
                Ok(_) => None,
                Err(_) => Some(next),
            };
        }
        Ok(principal)
    }
}

impl Backend for TokenBackend {
    fn capabilities(&self) -> Capabilities {
        self.disk.capabilities()
    }

    fn check(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async {
            self.login().await?;
            self.disk.check().await
        })
    }

    fn quota(&self) -> BoxFuture<'_, Result<Quota, BackendError>> {
        Box::pin(async {
            self.login().await?;
            self.disk.quota().await
        })
    }

    fn provider_account(&self) -> BoxFuture<'_, Result<Option<String>, BackendError>> {
        Box::pin(async { self.login().await.map(Some) })
    }

    fn put<'a>(
        &'a self,
        name: &'a ObjectName,
        len: u64,
        body: Body<'a>,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(async move {
            self.login().await?;
            self.disk.put(name, len, body).await
        })
    }

    fn get<'a>(
        &'a self,
        name: &'a ObjectName,
        range: std::ops::Range<u64>,
        sink: Sink<'a>,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            self.login().await?;
            self.disk.get(name, range, sink).await
        })
    }

    fn head<'a>(
        &'a self,
        name: &'a ObjectName,
    ) -> BoxFuture<'a, Result<StoredObject, BackendError>> {
        Box::pin(async move {
            self.login().await?;
            self.disk.head(name).await
        })
    }

    fn delete<'a>(&'a self, name: &'a ObjectName) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            self.login().await?;
            self.disk.delete(name).await
        })
    }

    fn list<'a>(
        &'a self,
        prefix: &'a str,
        cursor: Option<&'a ListCursor>,
        limit: usize,
    ) -> BoxFuture<'a, Result<ListPage, BackendError>> {
        Box::pin(async move {
            self.login().await?;
            self.disk.list(prefix, cursor, limit).await
        })
    }
}
