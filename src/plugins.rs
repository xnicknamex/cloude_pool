//! The hoster plugins compiled into this binary (ADR 0012 section 8).
//!
//! A deployment starts from [`PluginSet::builtin`] and adds each plugin
//! crate's `static` value, then hands the set to [`crate::cli::run`]:
//!
//! ```ignore
//! let mut plugins = cloude_pool::plugins::PluginSet::builtin();
//! plugins.add(&hoster_a::PLUGIN);
//! cloude_pool::cli::run(plugins)
//! ```
//!
//! Ids are data: no core code matches on them. A bad or duplicate id is
//! recorded by [`PluginSet::add`] and refused by [`PluginSet::check`],
//! which the command line calls before it opens any state.

use std::fmt;

pub use cloude_pool_backend::{
    AccountConfig, BackendPlugin, CheckedFields, Credential, CredentialError, CredentialStore,
    Field, FieldError, FieldKind, FieldRole, OpenError, OpenRequest, PluginInfo, Secret, Settings,
    ValidConfig, check_fields, check_settings, secret_field,
};

use crate::hosts::LOCALDISK;

/// Maximum plugin id length in bytes.
pub const MAX_PLUGIN_ID_LEN: usize = 64;

/// Why a plugin could not join a set.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PluginSetError {
    #[error("plugin id {id:?} is invalid: {reason}")]
    InvalidId { id: String, reason: &'static str },
    #[error("plugin id {0:?} is registered more than once")]
    Duplicate(String),
    #[error("plugin {0:?} has more than one secret field")]
    SeveralSecrets(String),
    #[error("plugin {id:?} is not in this build, which contains {}", .compiled.join(", "))]
    NotCompiled {
        id: String,
        compiled: Vec<&'static str>,
    },
}

/// Checks a plugin id: lowercase labels `[a-z0-9]+(-[a-z0-9]+)*` joined by
/// `.`, at most [`MAX_PLUGIN_ID_LEN`] bytes. A plugin outside the core
/// needs two or more labels; single labels are reserved for built-ins.
pub fn check_plugin_id(id: &str, builtin: bool) -> Result<(), &'static str> {
    if id.is_empty() {
        return Err("empty");
    }
    if id.len() > MAX_PLUGIN_ID_LEN {
        return Err("longer than 64 bytes");
    }
    let mut labels = 0;
    for label in id.split('.') {
        labels += 1;
        if label.is_empty() {
            return Err("empty label");
        }
        if !label
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        {
            return Err("only a-z, 0-9, '-', and '.' are allowed");
        }
        if label.starts_with('-') || label.ends_with('-') || label.contains("--") {
            return Err("a '-' must join two letters or digits");
        }
    }
    if !builtin && labels < 2 {
        return Err("a plugin outside the core needs two or more labels, as in vendor.name");
    }
    Ok(())
}

/// The plugins of one build, in registration order. All are enabled unless
/// [`PluginSet::enable_only`] restricts them.
#[derive(Clone)]
pub struct PluginSet {
    plugins: Vec<&'static dyn BackendPlugin>,
    /// Ids enabled for this run; `None` means all.
    enabled: Option<Vec<String>>,
    errors: Vec<PluginSetError>,
}

impl fmt::Debug for PluginSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginSet")
            .field("ids", &self.ids().collect::<Vec<_>>())
            .field("enabled", &self.enabled)
            .field("errors", &self.errors)
            .finish()
    }
}

impl PluginSet {
    /// The plugins built into the core: `localdisk`.
    pub fn builtin() -> Self {
        let mut set = Self {
            plugins: Vec::new(),
            enabled: None,
            errors: Vec::new(),
        };
        set.insert(&LOCALDISK, true);
        set
    }

    /// Adds a plugin from outside the core. An invalid or duplicate id is
    /// not added; it is recorded and makes [`Self::check`] fail.
    pub fn add(&mut self, plugin: &'static dyn BackendPlugin) -> &mut Self {
        self.insert(plugin, false);
        self
    }

    fn insert(&mut self, plugin: &'static dyn BackendPlugin, builtin: bool) {
        let id = plugin.info().id;
        if let Err(reason) = check_plugin_id(id, builtin) {
            self.errors.push(PluginSetError::InvalidId {
                id: id.to_owned(),
                reason,
            });
        } else if self.get(id).is_some() {
            self.errors.push(PluginSetError::Duplicate(id.to_owned()));
        } else if plugin
            .info()
            .fields
            .iter()
            .filter(|f| f.kind == FieldKind::Secret)
            .count()
            > 1
        {
            self.errors
                .push(PluginSetError::SeveralSecrets(id.to_owned()));
        } else {
            self.plugins.push(plugin);
        }
    }

    /// Every problem recorded while the set was built.
    pub fn check(&self) -> Result<(), &[PluginSetError]> {
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(&self.errors)
        }
    }

    /// Enables only `ids` for this run (decision D4). The other compiled
    /// plugins are disabled: their accounts are unavailable, not gone. An id
    /// that is not compiled is an error and changes nothing.
    pub fn enable_only<S: AsRef<str>>(&mut self, ids: &[S]) -> Result<(), PluginSetError> {
        let ids = ids.iter().map(S::as_ref);
        if let Some(id) = ids.clone().find(|id| self.get(id).is_none()) {
            return Err(PluginSetError::NotCompiled {
                id: id.to_owned(),
                compiled: self.ids().collect(),
            });
        }
        self.enabled = Some(ids.map(str::to_owned).collect());
        Ok(())
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        self.get(id).is_some()
            && self
                .enabled
                .as_ref()
                .is_none_or(|ids| ids.iter().any(|e| e == id))
    }

    /// A compiled plugin, enabled or not.
    pub fn get(&self, id: &str) -> Option<&'static dyn BackendPlugin> {
        self.plugins.iter().copied().find(|p| p.info().id == id)
    }

    pub fn ids(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.plugins.iter().map(|p| p.info().id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &'static dyn BackendPlugin> + '_ {
        self.plugins.iter().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_grammar_is_enforced() {
        for good in [
            "a.b",
            "acme.store",
            "acme-corp.cold-store.v2",
            "0.9",
            &format!("a.{}", "b".repeat(62)),
        ] {
            assert_eq!(check_plugin_id(good, false), Ok(()), "{good}");
        }
        for bad in [
            "",
            "acme",
            "Acme.store",
            "acme..store",
            ".acme.store",
            "acme.store.",
            "acme.-store",
            "acme.store-",
            "acme.st--ore",
            "acme.st_ore",
            "acme/store",
            "acme.störe",
            "acme. store",
            &format!("a.{}", "b".repeat(63)),
        ] {
            assert!(check_plugin_id(bad, false).is_err(), "{bad:?}");
        }
        assert_eq!(check_plugin_id("localdisk", true), Ok(()));
        assert!(check_plugin_id("localdisk", false).is_err());
        assert!(check_plugin_id("Local", true).is_err());
    }
}
