//! The plugin set of a build, the built-in localdisk plugin's descriptor,
//! validation, and factory, and the command line's refusal of an invalid
//! plugin set before it touches any state (ADR 0012 sections 6.3-6.4, 8).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::process::ExitCode;
use std::sync::Arc;

use cloude_pool::hosts::{
    Backend, BackendError, LOCALDISK, Limit, LocalDiskConfig, LocalDiskPlugin,
};
use cloude_pool::plugins::{
    AccountConfig, BackendPlugin, FieldError, FieldRole, OpenError, OpenRequest, PluginInfo,
    PluginSet, PluginSetError, Settings, ValidConfig,
};
use cloude_pool_backend::{BoxFuture, contract};

/// A plugin that only declares itself.
struct Declared(&'static PluginInfo);

impl BackendPlugin for Declared {
    fn info(&self) -> &'static PluginInfo {
        self.0
    }

    fn validate(&self, _config: &AccountConfig) -> Result<ValidConfig, Vec<FieldError>> {
        Err(vec![FieldError::new("", "not used")])
    }

    fn open<'a>(
        &'a self,
        _request: OpenRequest<'a>,
    ) -> BoxFuture<'a, Result<Arc<dyn Backend>, OpenError>> {
        Box::pin(async { Err(OpenError::InvalidConfiguration("not used".into())) })
    }
}

static GOOD_INFO: PluginInfo = PluginInfo::new("test.example", "0.0.1", "Example");
static GOOD: Declared = Declared(&GOOD_INFO);
static SECOND_INFO: PluginInfo = PluginInfo::new("test.example", "0.0.2", "Another example");
static SECOND: Declared = Declared(&SECOND_INFO);
static BUILTIN_NAME_INFO: PluginInfo = PluginInfo::new("localdisk", "0.0.1", "Impostor");
static BUILTIN_NAME: Declared = Declared(&BUILTIN_NAME_INFO);
static BAD_INFO: PluginInfo = PluginInfo::new("Test.Example", "0.0.1", "Bad");
static BAD: Declared = Declared(&BAD_INFO);

#[test]
fn the_builtin_set_holds_localdisk_with_its_descriptor() {
    let set = PluginSet::builtin();
    assert!(set.check().is_ok());
    assert_eq!(set.ids().collect::<Vec<_>>(), ["localdisk"]);
    let info = set.get("localdisk").unwrap().info();
    assert_eq!((info.id, info.layout), ("localdisk", 1));
    assert_eq!(info.failure_domain_hint, "local");
    let fields: Vec<_> = info
        .fields
        .iter()
        .map(|f| (f.key, f.role, f.required))
        .collect();
    assert_eq!(
        fields,
        [
            ("root", FieldRole::Location, true),
            ("quota_bytes", FieldRole::Setting, false),
            ("max_objects", FieldRole::Setting, false),
            ("max_object_bytes", FieldRole::Setting, false),
        ]
    );
    assert!(set.get("test.example").is_none());
}

#[test]
fn invalid_and_duplicate_ids_are_recorded_and_not_added() {
    let mut set = PluginSet::builtin();
    set.add(&GOOD);
    assert!(set.check().is_ok());
    set.add(&SECOND).add(&BUILTIN_NAME).add(&BAD);
    assert_eq!(set.ids().collect::<Vec<_>>(), ["localdisk", "test.example"]);
    assert_eq!(set.get("test.example").unwrap().info().version, "0.0.1");
    assert_eq!(set.get("localdisk").unwrap().info().name, "Local folder");
    let errors = set.check().unwrap_err();
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert_eq!(errors[0], PluginSetError::Duplicate("test.example".into()));
    assert!(
        matches!(&errors[1], PluginSetError::InvalidId { id, .. } if id == "localdisk"),
        "a plugin outside the core cannot take a built-in's id: {errors:?}"
    );
    assert!(matches!(&errors[2], PluginSetError::InvalidId { id, .. } if id == "Test.Example"));
}

#[test]
fn a_set_can_be_restricted_to_compiled_plugins_only() {
    let mut set = PluginSet::builtin();
    set.add(&GOOD);
    assert!(set.is_enabled("localdisk") && set.is_enabled("test.example"));
    assert!(!set.is_enabled("test.other"), "not compiled");

    let error = set.enable_only(&["localdisk", "test.other"]).unwrap_err();
    assert_eq!(
        error.to_string(),
        "plugin \"test.other\" is not in this build, which contains localdisk, test.example"
    );
    assert!(
        set.is_enabled("test.example"),
        "a refused list changes nothing"
    );

    set.enable_only(&["test.example"]).unwrap();
    assert!(set.is_enabled("test.example") && !set.is_enabled("localdisk"));
    assert!(set.get("localdisk").is_some(), "disabled, still compiled");
    assert_eq!(set.ids().collect::<Vec<_>>(), ["localdisk", "test.example"]);
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn the_command_line_refuses_an_invalid_set_before_touching_state() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir(&state).unwrap();
    let state_arg = state.to_str().unwrap();
    let empty = || std::fs::read_dir(&state).unwrap().next().is_none();

    for command in [
        args(&["--state-dir", state_arg]),
        args(&["--help"]),
        args(&["serve", "--state-dir", state_arg]),
    ] {
        let mut set = PluginSet::builtin();
        set.add(&GOOD).add(&SECOND);
        assert_eq!(cloude_pool::cli::run_args(set, &command), ExitCode::from(2));
        assert!(empty(), "{command:?} touched the state directory");
    }

    let mut set = PluginSet::builtin();
    set.add(&GOOD);
    assert_eq!(
        cloude_pool::cli::run_args(set, &args(&["--state-dir", state_arg])),
        ExitCode::SUCCESS
    );
    assert!(!empty(), "a valid set runs the command");
}

fn config(root: &str) -> AccountConfig {
    AccountConfig::new().with("root", root)
}

fn field_keys(errors: Vec<FieldError>) -> Vec<String> {
    errors.into_iter().map(|e| e.key).collect()
}

#[test]
fn localdisk_validation_canonicalizes_the_root_and_checks_limits() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let nested = dir.path().join("a");
    std::fs::create_dir(&nested).unwrap();
    // A path with `..` names the same directory.
    let indirect = nested.join("..");
    let valid = LOCALDISK
        .validate(
            &config(indirect.to_str().unwrap())
                .with("quota_bytes", "1000")
                .with("max_object_bytes", "0600")
                .with("max_objects", ""),
        )
        .unwrap();
    assert_eq!(valid.storage_identity, canonical.to_str().unwrap());
    assert_eq!(
        valid.settings,
        Settings::new()
            .with("quota_bytes", "1000")
            .with("max_object_bytes", "600")
    );

    let file = dir.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    for (bad, key) in [
        (AccountConfig::new(), "root"),
        (config("relative/dir"), "root"),
        (config(dir.path().join("missing").to_str().unwrap()), "root"),
        (config(file.to_str().unwrap()), "root"),
        (
            config(dir.path().to_str().unwrap()).with("max_object_bytes", "0"),
            "max_object_bytes",
        ),
        (
            config(dir.path().to_str().unwrap()).with("quota_bytes", "-1"),
            "quota_bytes",
        ),
        (
            config(dir.path().to_str().unwrap()).with("max_objects", "9223372036854775808"),
            "max_objects",
        ),
        (
            config(dir.path().to_str().unwrap()).with("color", "red"),
            "color",
        ),
    ] {
        let errors = LOCALDISK.validate(&bad).unwrap_err();
        assert_eq!(field_keys(errors), [key], "{bad:?}");
    }
}

#[test]
fn registry_configurations_map_to_what_validation_produces() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let mut stored = LocalDiskConfig::new(&canonical);
    stored.quota_bytes = Some(1 << 30);
    stored.max_objects = Some(100);
    let (identity, layout, settings) = LocalDiskPlugin::stored_parts(&stored).unwrap();
    let valid = LOCALDISK
        .validate(
            &config(canonical.to_str().unwrap())
                .with("quota_bytes", (1u64 << 30).to_string())
                .with("max_objects", "100"),
        )
        .unwrap();
    assert_eq!(
        (identity, settings),
        (valid.storage_identity, valid.settings)
    );
    assert_eq!(layout, LOCALDISK.info().layout);
}

#[tokio::test]
async fn an_opened_localdisk_account_meets_the_contract_with_its_settings() {
    let dir = tempfile::tempdir().unwrap();
    let valid = LOCALDISK
        .validate(
            &config(dir.path().to_str().unwrap())
                .with("quota_bytes", "10000000")
                .with("max_objects", "500")
                .with("max_object_bytes", "2000000"),
        )
        .unwrap();
    let layout = LOCALDISK.info().layout;
    let backend = LOCALDISK
        .open(OpenRequest::new(
            &valid.storage_identity,
            layout,
            &valid.settings,
        ))
        .await
        .unwrap();
    assert_eq!(
        backend.capabilities().max_object_bytes,
        Limit::Finite(2_000_000)
    );
    let quota = backend.quota().await.unwrap();
    assert_eq!(quota.bytes.limit, Limit::Finite(10_000_000));
    assert_eq!(quota.objects.limit, Limit::Finite(500));
    contract::run(backend.as_ref()).await;
}

async fn open(identity: &str, layout: u32, settings: &Settings) -> Result<(), OpenError> {
    LOCALDISK
        .open(OpenRequest::new(identity, layout, settings))
        .await
        .map(|_| ())
}

#[tokio::test]
async fn localdisk_open_refuses_what_it_cannot_honor() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let root = root.to_str().unwrap();
    assert!(open(root, 1, &Settings::new()).await.is_ok());
    assert!(matches!(
        open(root, 2, &Settings::new()).await,
        Err(OpenError::LayoutUnsupported(2))
    ));
    for settings in [
        Settings::new().with("color", "red"),
        Settings::new().with("quota_bytes", "lots"),
        Settings::new().with("max_object_bytes", "0"),
        // A Location field is not a setting.
        Settings::new().with("root", "/elsewhere"),
    ] {
        let result = open(root, 1, &settings).await;
        assert!(
            matches!(result, Err(OpenError::InvalidConfiguration(_))),
            "{settings:?}: {result:?}"
        );
    }
    let missing = dir.path().join("missing");
    assert!(matches!(
        open(missing.to_str().unwrap(), 1, &Settings::new()).await,
        Err(OpenError::Backend(BackendError::Io(_)))
    ));
}
