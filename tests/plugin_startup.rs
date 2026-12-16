//! A synthetic deployment binary: the real `cli::run` entry point, with its
//! process arguments, exit status, and standard error, as a deployment crate
//! would build it (ADR 0012 section 8). `tests/plugins.rs` checks the same
//! refusals in-process through `cli::run_args`; this runs them as a child
//! process and checks that the state directory stays untouched.
//!
//! No test harness (`harness = false` in Cargo.toml): run without the
//! environment variable, `main` starts itself once per case.

#![allow(clippy::unwrap_used)]

use std::process::{Command, ExitCode};
use std::sync::Arc;

use cloude_pool::hosts::LOCALDISK;
use cloude_pool::plugins::PluginSet;
use cloude_pool_backend::{
    AccountConfig, Backend, BackendPlugin, BoxFuture, FieldError, OpenError, OpenRequest,
    PluginInfo, ValidConfig,
};

/// A plugin with its own id and localdisk's behavior.
struct Fixture(&'static PluginInfo);

static VALID: Fixture = Fixture(&PluginInfo::new("test.disk", "1", "Test disk"));
/// One label: reserved for plugins built into the core.
static RESERVED: Fixture = Fixture(&PluginInfo::new("reserved", "1", "Reserved"));

impl BackendPlugin for Fixture {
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

const CASE: &str = "CLOUDE_POOL_TEST_PLUGIN_STARTUP";

/// The deployment's `main` for one case.
fn deployment(case: &str) -> ExitCode {
    let mut plugins = PluginSet::builtin();
    plugins.add(&VALID);
    match case {
        "valid" => {}
        "duplicate" => {
            plugins.add(&VALID);
        }
        "builtin" => {
            plugins.add(&LOCALDISK);
        }
        "reserved" => {
            plugins.add(&RESERVED);
        }
        "several" => {
            plugins.add(&VALID).add(&RESERVED);
        }
        other => panic!("unknown case {other:?}"),
    }
    cloude_pool::cli::run(plugins)
}

fn main() -> ExitCode {
    if let Ok(case) = std::env::var(CASE) {
        return deployment(&case);
    }
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    for (case, expected) in [
        (
            "duplicate",
            &[r#""test.disk" is registered more than once"#][..],
        ),
        ("builtin", &[r#""localdisk" is invalid"#]),
        ("reserved", &[r#""reserved" is invalid"#]),
        (
            "several",
            &[
                r#""test.disk" is registered more than once"#,
                r#""reserved" is invalid"#,
            ],
        ),
        // Last, so the refusals above ran against an empty directory.
        ("valid", &[]),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .env(CASE, case)
            .arg("--state-dir")
            .arg(state)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if case == "valid" {
            assert_eq!(output.status.code(), Some(0), "{case}: {stderr}");
            assert!(
                state
                    .join(cloude_pool::config::METADATA_FILE_NAME)
                    .is_file(),
                "{case}: no metadata"
            );
        } else {
            assert_eq!(output.status.code(), Some(2), "{case}: {stderr}");
            for text in expected {
                assert!(stderr.contains(text), "{case}: {stderr}");
            }
            assert!(stderr.contains("nothing was started"), "{case}: {stderr}");
            assert_eq!(state.read_dir().unwrap().count(), 0, "{case}: state");
        }
        println!("plugin startup {case}: ok");
    }
    ExitCode::SUCCESS
}
