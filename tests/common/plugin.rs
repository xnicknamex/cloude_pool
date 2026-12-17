//! Test-only hoster plugins with localdisk's behavior under their own ids.

use std::sync::Arc;

use cloude_pool::clock::SystemClock;
use cloude_pool::hosts::{FaultyBackend, LOCALDISK, LocalDisk, LocalDiskConfig};
use cloude_pool_backend::{
    AccountConfig, Backend, BackendPlugin, BoxFuture, FieldError, OpenError, OpenRequest,
    PluginInfo, ValidConfig,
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
