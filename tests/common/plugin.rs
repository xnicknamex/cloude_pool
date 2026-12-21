//! Test-only hoster plugins with localdisk's behavior under their own ids.

use std::sync::Arc;

use cloude_pool::clock::SystemClock;
use cloude_pool::hosts::{FaultyBackend, LOCALDISK, LocalDisk, LocalDiskConfig};
use cloude_pool_backend::{
    AccountConfig, Backend, BackendPlugin, BoxFuture, Field, FieldError, FieldKind, FieldRole,
    OpenError, OpenRequest, PluginInfo, ValidConfig, check_fields,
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
