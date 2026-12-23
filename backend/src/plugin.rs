//! Static plugin metadata, the configuration descriptor, and the factory
//! that opens one account (ADR 0012 sections 6.3, 6.4, and 10).
//!
//! A plugin is behavior, not a host or an account. The core stores its id
//! as data in each account and never matches on it. `validate` and `open`
//! send no provider traffic: `validate` checks and canonicalizes what the
//! owner entered, `open` builds a backend from what the core stored.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use crate::backend::{Backend, BackendError, BoxFuture};
use crate::credential::{CredentialStore, Secret};

/// What a plugin declares about itself. Every value is fixed at build time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PluginInfo {
    /// Stable identity, stored in every account of this plugin: lowercase
    /// labels `[a-z0-9]+(-[a-z0-9]+)*` joined by `.`, at most 64
    /// characters, two or more labels for a plugin outside the core. Never
    /// derived from a repository URL or crate name; a rename is a new
    /// plugin.
    pub id: &'static str,
    /// Informational, normally `env!("CARGO_PKG_VERSION")`.
    pub version: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// Default failure domain of hosts using this plugin; the owner can
    /// change it per host.
    pub failure_domain_hint: &'static str,
    pub fields: &'static [Field],
    /// The layout given to new accounts. A plugin opens every layout it
    /// ever issued.
    pub layout: u32,
    /// Whether an account gets data only after its provider account is
    /// confirmed through [`Backend::provider_account`]. Set it whenever two
    /// storage locations can belong to one provider account, which shares
    /// quota, suspension, and outage between them.
    pub provider_account: bool,
}

impl PluginInfo {
    /// Info with no description, no fields, layout 1, the id as the failure
    /// domain hint, and no provider account to confirm.
    pub const fn new(id: &'static str, version: &'static str, name: &'static str) -> Self {
        Self {
            id,
            version,
            name,
            description: "",
            failure_domain_hint: id,
            fields: &[],
            layout: 1,
            provider_account: false,
        }
    }

    pub const fn with_description(mut self, description: &'static str) -> Self {
        self.description = description;
        self
    }

    pub const fn with_failure_domain_hint(mut self, hint: &'static str) -> Self {
        self.failure_domain_hint = hint;
        self
    }

    pub const fn with_fields(mut self, fields: &'static [Field]) -> Self {
        self.fields = fields;
        self
    }

    pub const fn with_layout(mut self, layout: u32) -> Self {
        self.layout = layout;
        self
    }

    pub const fn with_provider_account(mut self) -> Self {
        self.provider_account = true;
        self
    }
}

/// The type of a configuration value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldKind {
    Text,
    /// A decimal integer within `min..=max`.
    Integer {
        min: u64,
        max: u64,
    },
    /// `true` or `false`.
    Bool,
    /// Exactly one of the listed values.
    Choice(&'static [&'static str]),
    /// An absolute path on the server.
    LocalPath,
    /// The account's credential, at most one per plugin
    /// ([`Field::secret`]). The core stores it encrypted, never shows it,
    /// and gives it to `open` as [`OpenRequest::credentials`]. It is no
    /// setting; the owner replaces it by logging in again. A plugin whose
    /// credential decides which provider account is reached sets
    /// [`PluginInfo::provider_account`].
    Secret,
}

/// Whether a field identifies the storage or tunes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldRole {
    /// Determines the storage identity; immutable after creation.
    Location,
    /// Mutable. A change opens the account again; operations that already
    /// run finish on the instance they started with.
    Setting,
}

/// One configuration field, rendered as a form input by the admin UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: FieldKind,
    pub required: bool,
    pub role: FieldRole,
}

impl Field {
    /// An optional field without help text.
    pub const fn new(
        key: &'static str,
        label: &'static str,
        kind: FieldKind,
        role: FieldRole,
    ) -> Self {
        Self {
            key,
            label,
            help: "",
            kind,
            required: false,
            role,
        }
    }

    /// The optional credential field.
    pub const fn secret(key: &'static str, label: &'static str) -> Self {
        Self::new(key, label, FieldKind::Secret, FieldRole::Setting)
    }

    pub const fn required(mut self) -> Self {
        self.required = true;
        self
    }

    pub const fn with_help(mut self, help: &'static str) -> Self {
        self.help = help;
        self
    }
}

/// Values the owner entered, by field key, as text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountConfig {
    values: BTreeMap<String, String>,
    secrets: BTreeMap<String, Secret>,
}

impl AccountConfig {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets one value, replacing an earlier one of the same key.
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.values.insert(key.into(), value.into());
        self
    }

    /// Sets the value of a [`FieldKind::Secret`] field.
    pub fn with_secret(mut self, key: impl Into<String>, value: Secret) -> Self {
        self.secrets.insert(key.into(), value);
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// A secret that was entered; an empty one counts as absent.
    pub fn secret(&self, key: &str) -> Option<&Secret> {
        self.secrets.get(key).filter(|s| !s.expose().is_empty())
    }

    /// The values that are no secrets.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// The credential field of a descriptor, if it has one.
pub fn secret_field(fields: &'static [Field]) -> Option<&'static Field> {
    fields.iter().find(|f| f.kind == FieldKind::Secret)
}

/// Why one entered value was refused, for display next to its field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldError {
    pub key: String,
    pub message: String,
}

impl FieldError {
    pub fn new(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            message: message.into(),
        }
    }
}

/// The canonical text of an account's `Setting` fields, as the core stores
/// it and gives it back to `open`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    values: BTreeMap<String, String>,
}

impl Settings {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.values.insert(key.into(), value.into());
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// An optional decimal integer setting.
    pub fn get_u64(&self, key: &str) -> Result<Option<u64>, OpenError> {
        self.get(key)
            .map(|text| {
                parse_decimal(text).ok_or_else(|| {
                    OpenError::InvalidConfiguration(format!("setting {key:?} is not an integer"))
                })
            })
            .transpose()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// The result of the descriptor checks in [`check_fields`]: every present
/// value in canonical text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckedFields {
    values: BTreeMap<&'static str, String>,
    settings: Settings,
}

impl CheckedFields {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    /// The canonical values of the `Setting` fields.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn into_settings(self) -> Settings {
        self.settings
    }
}

fn parse_decimal(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Checks `config` against a descriptor: no unknown keys, every required
/// field present and non-empty, and each value of its kind. An empty
/// optional value counts as absent. Plugin-specific checks (for example,
/// that a path exists) come after this, in the plugin's `validate`.
pub fn check_fields(
    fields: &'static [Field],
    config: &AccountConfig,
) -> Result<CheckedFields, Vec<FieldError>> {
    check_some(fields, config, |_| true)
}

/// [`check_fields`] for the `Setting` fields only, to change them on an
/// existing account. What the plugin itself objects to shows when the
/// account is opened with them.
pub fn check_settings(
    fields: &'static [Field],
    config: &AccountConfig,
) -> Result<Settings, Vec<FieldError>> {
    check_some(fields, config, |f| {
        f.role == FieldRole::Setting && f.kind != FieldKind::Secret
    })
    .map(CheckedFields::into_settings)
}

fn check_some(
    fields: &'static [Field],
    config: &AccountConfig,
    wanted: impl Fn(&Field) -> bool,
) -> Result<CheckedFields, Vec<FieldError>> {
    let mut errors = Vec::new();
    for (key, _) in config.iter() {
        if !fields.iter().any(|f| f.key == key && wanted(f)) {
            errors.push(FieldError::new(key, "unknown field"));
        }
    }
    for key in config.secrets.keys() {
        if !fields
            .iter()
            .any(|f| f.key == key && f.kind == FieldKind::Secret && wanted(f))
        {
            errors.push(FieldError::new(key, "unknown secret"));
        }
    }
    let mut checked = CheckedFields::default();
    for field in fields.iter().filter(|f| wanted(f)) {
        if field.kind == FieldKind::Secret {
            if config.get(field.key).is_some() {
                errors.push(FieldError::new(field.key, "must be entered as a secret"));
            } else if field.required && config.secret(field.key).is_none() {
                errors.push(FieldError::new(field.key, "required"));
            }
            continue;
        }
        let value = config.get(field.key).filter(|v| !v.is_empty());
        let Some(value) = value else {
            if field.required {
                errors.push(FieldError::new(field.key, "required"));
            }
            continue;
        };
        let canonical = match field.kind {
            // Secrets were handled above.
            FieldKind::Text | FieldKind::Secret => Ok(value.to_owned()),
            FieldKind::Integer { min, max } => match parse_decimal(value) {
                Some(n) if (min..=max).contains(&n) => Ok(n.to_string()),
                Some(_) => Err(format!("must be from {min} to {max}")),
                None => Err("must be a whole number".to_owned()),
            },
            FieldKind::Bool => match value {
                "true" | "false" => Ok(value.to_owned()),
                _ => Err("must be true or false".to_owned()),
            },
            FieldKind::Choice(choices) => {
                if choices.contains(&value) {
                    Ok(value.to_owned())
                } else {
                    Err(format!("must be one of {}", choices.join(", ")))
                }
            }
            FieldKind::LocalPath => {
                if Path::new(value).is_absolute() {
                    Ok(value.to_owned())
                } else {
                    Err("must be an absolute path".to_owned())
                }
            }
        };
        match canonical {
            Ok(text) => {
                if field.role == FieldRole::Setting {
                    checked
                        .settings
                        .values
                        .insert(field.key.into(), text.clone());
                }
                checked.values.insert(field.key, text);
            }
            Err(message) => errors.push(FieldError::new(field.key, message)),
        }
    }
    if errors.is_empty() {
        Ok(checked)
    } else {
        Err(errors)
    }
}

/// A configuration the plugin accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ValidConfig {
    /// The canonical location derived from the `Location` fields, for
    /// example endpoint, container, and prefix. Two accounts of one plugin
    /// never share it.
    pub storage_identity: String,
    pub settings: Settings,
}

impl ValidConfig {
    pub fn new(storage_identity: impl Into<String>, settings: Settings) -> Self {
        Self {
            storage_identity: storage_identity.into(),
            settings,
        }
    }
}

/// What the core gives `open` for one account: its stored identity,
/// layout, settings, and credential. Never the metadata database or keys.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct OpenRequest<'a> {
    pub storage_identity: &'a str,
    pub layout: u32,
    pub settings: &'a Settings,
    /// The provider account confirmed for this account. A plugin refuses
    /// with [`BackendError::IdentityMismatch`] what would reach another.
    pub provider_account: Option<&'a str>,
    /// Present if the plugin has a [`FieldKind::Secret`] field.
    pub credentials: Option<&'a Arc<dyn CredentialStore>>,
}

impl fmt::Debug for OpenRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenRequest")
            .field("storage_identity", &self.storage_identity)
            .field("layout", &self.layout)
            .field("settings", &self.settings)
            .field("provider_account", &self.provider_account)
            .finish_non_exhaustive()
    }
}

impl<'a> OpenRequest<'a> {
    pub fn new(storage_identity: &'a str, layout: u32, settings: &'a Settings) -> Self {
        Self {
            storage_identity,
            layout,
            settings,
            provider_account: None,
            credentials: None,
        }
    }

    pub fn with_provider_account(mut self, confirmed: Option<&'a str>) -> Self {
        self.provider_account = confirmed;
        self
    }

    pub fn with_credentials(mut self, credentials: Option<&'a Arc<dyn CredentialStore>>) -> Self {
        self.credentials = credentials;
        self
    }
}

/// Why an account could not be opened. The core reports it as the reason
/// the account is unavailable; it never means the account's data is gone.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OpenError {
    #[error("layout {0} is not supported by this plugin version")]
    LayoutUnsupported(u32),
    #[error("stored configuration is invalid: {0}")]
    InvalidConfiguration(String),
    #[error(transparent)]
    Backend(#[from] BackendError),
}

/// A compiled-in hoster plugin: a `static` value the deployment registers.
pub trait BackendPlugin: Send + Sync + 'static {
    fn info(&self) -> &'static PluginInfo;

    /// Checks and canonicalizes an entered configuration and derives the
    /// storage identity. No network.
    fn validate(&self, config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>>;

    /// Opens one account from its stored identity, layout, and settings.
    /// No provider traffic.
    fn open<'a>(
        &'a self,
        request: OpenRequest<'a>,
    ) -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>>;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    static FIELDS: [Field; 5] = [
        Field::new("path", "Path", FieldKind::LocalPath, FieldRole::Location).required(),
        Field::new(
            "size",
            "Size",
            FieldKind::Integer { min: 1, max: 100 },
            FieldRole::Setting,
        ),
        Field::new("fast", "Fast", FieldKind::Bool, FieldRole::Setting),
        Field::new(
            "mode",
            "Mode",
            FieldKind::Choice(&["a", "b"]),
            FieldRole::Location,
        ),
        Field::new("note", "Note", FieldKind::Text, FieldRole::Setting).with_help("free text"),
    ];

    fn root() -> &'static str {
        if cfg!(windows) { r"C:\data" } else { "/data" }
    }

    #[test]
    fn valid_values_are_canonical_and_settings_are_split_out() {
        let config = AccountConfig::new()
            .with("path", root())
            .with("size", "042")
            .with("fast", "true")
            .with("mode", "b")
            .with("note", "");
        let checked = check_fields(&FIELDS, &config).unwrap();
        assert_eq!(checked.get("path"), Some(root()));
        assert_eq!(checked.get("size"), Some("42"));
        assert_eq!(checked.get("note"), None, "empty optional is absent");
        let settings = checked.settings();
        assert_eq!(
            settings.iter().collect::<Vec<_>>(),
            [("fast", "true"), ("size", "42")]
        );
        assert_eq!(settings.get_u64("size").unwrap(), Some(42));
        assert_eq!(settings.get_u64("absent").unwrap(), None);
        for bad in ["+5", "-5", " 5", "5 ", "", "0x5"] {
            let stored = Settings::new().with("n", bad);
            assert!(
                matches!(stored.get_u64("n"), Err(OpenError::InvalidConfiguration(_))),
                "{bad:?}"
            );
        }
        assert!(matches!(
            settings.get_u64("fast"),
            Err(OpenError::InvalidConfiguration(_))
        ));
    }

    #[test]
    fn settings_are_checked_without_the_location() {
        let config = AccountConfig::new().with("size", "7").with("fast", "");
        let settings = check_settings(&FIELDS, &config).unwrap();
        assert_eq!(settings.iter().collect::<Vec<_>>(), [("size", "7")]);
        let bad = config.with("path", root()).with("size", "0");
        let errors = check_settings(&FIELDS, &bad).unwrap_err();
        let mut keys: Vec<_> = errors.iter().map(|e| e.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["path", "size"]);
    }

    #[test]
    fn secrets_stay_out_of_settings_errors_and_debug_output() {
        static WITH_SECRET: [Field; 2] = [
            Field::secret("token", "Token").required(),
            Field::new("note", "Note", FieldKind::Text, FieldRole::Setting),
        ];
        let config = AccountConfig::new()
            .with("note", "n")
            .with_secret("token", Secret::new("s3cret"));
        let checked = check_fields(&WITH_SECRET, &config).unwrap();
        assert_eq!(checked.get("token"), None);
        assert!(!format!("{config:?} {checked:?}").contains("s3cret"));
        let errors = |config: &AccountConfig| {
            let errors = check_fields(&WITH_SECRET, config).unwrap_err();
            errors.into_iter().map(|e| e.message).collect::<Vec<_>>()
        };
        assert_eq!(errors(&AccountConfig::new()), ["required"]);
        let empty = AccountConfig::new().with_secret("token", Secret::new(""));
        assert_eq!(errors(&empty), ["required"]);
        let plain = AccountConfig::new().with("token", "s3cret");
        assert_eq!(errors(&plain), ["must be entered as a secret"]);
        let other = config.clone().with_secret("note", Secret::new("x"));
        assert_eq!(errors(&other), ["unknown secret"]);
        // The credential is replaced by logging in again, not as a setting.
        assert!(check_settings(&WITH_SECRET, &config).is_err());
    }

    #[test]
    fn every_bad_value_is_reported_by_key() {
        let config = AccountConfig::new()
            .with("path", "relative/dir")
            .with("size", "101")
            .with("fast", "yes")
            .with("mode", "c")
            .with("extra", "1");
        let errors = check_fields(&FIELDS, &config).unwrap_err();
        let mut keys: Vec<_> = errors.iter().map(|e| e.key.as_str()).collect();
        keys.sort();
        assert_eq!(keys, ["extra", "fast", "mode", "path", "size"]);

        let missing = check_fields(&FIELDS, &AccountConfig::new()).unwrap_err();
        assert_eq!(missing, [FieldError::new("path", "required")]);
        for bad in [
            "",
            "-1",
            "+1",
            "1.0",
            " 1",
            "x",
            "0",
            "99999999999999999999999",
        ] {
            let config = AccountConfig::new().with("path", root()).with("size", bad);
            let result = check_fields(&FIELDS, &config);
            if bad.is_empty() {
                assert!(result.is_ok(), "empty optional is absent");
            } else {
                assert_eq!(result.unwrap_err()[0].key, "size", "{bad:?}");
            }
        }
    }

    #[test]
    fn info_builders_set_each_value() {
        const INFO: PluginInfo = PluginInfo::new("example.test", "1.2.3", "Example")
            .with_description("d")
            .with_failure_domain_hint("example")
            .with_fields(&FIELDS)
            .with_layout(3)
            .with_provider_account();
        assert_eq!(
            (INFO.id, INFO.version, INFO.name, INFO.description),
            ("example.test", "1.2.3", "Example", "d")
        );
        assert_eq!(
            (INFO.failure_domain_hint, INFO.fields.len(), INFO.layout),
            ("example", 5, 3)
        );
        let plain = PluginInfo::new("x.y", "0", "X");
        assert!(INFO.provider_account && !plain.provider_account);
        assert_eq!(
            (plain.failure_domain_hint, plain.layout, plain.fields.len()),
            ("x.y", 1, 0)
        );
        assert!(FIELDS[0].required && !FIELDS[1].required);
        assert_eq!(FIELDS[4].help, "free text");
    }
}
