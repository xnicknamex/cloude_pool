//! A second, test-only hoster plugin: its own id, localdisk's behavior.

use std::sync::Arc;

use cloude_pool::hosts::LOCALDISK;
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
