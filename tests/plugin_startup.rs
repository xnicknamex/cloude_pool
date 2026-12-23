//! A synthetic deployment binary: the real `cli::run` entry point, with its
//! process arguments, exit status, and standard error, as a deployment crate
//! would build it (ADR 0012 section 8). `tests/plugins.rs` checks the same
//! refusals in-process through `cli::run_args`; this runs them as a child
//! process and checks that the state directory stays untouched.
//!
//! No test harness (`harness = false` in Cargo.toml): run without the
//! environment variable, `main` starts itself once per case.

#![allow(clippy::unwrap_used)]

#[path = "common/plugin.rs"]
mod plugin;

use std::io::{BufRead, BufReader};
use std::process::{Command, ExitCode, Stdio};

use cloude_pool::auth::{Auth, AuthPolicy, Password};
use cloude_pool::clock::SystemWallClock;
use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::hosts::{LOCALDISK, LocalDiskConfig, Registry};
use cloude_pool::keys::Keyring;
use cloude_pool::metadata::MetadataStore;
use cloude_pool::plugins::{AccountConfig, BackendPlugin, PluginInfo, PluginSet};
use cloude_pool::state::StateLock;
use plugin::{FOLDER, FolderPlugin, IDENTIFIED};

static VALID: FolderPlugin = FolderPlugin(&PluginInfo::new("test.disk", "1", "Test disk"));
/// One label: reserved for plugins built into the core.
static RESERVED: FolderPlugin = FolderPlugin(&PluginInfo::new("reserved", "1", "Reserved"));

const CASE: &str = "CLOUDE_POOL_TEST_PLUGIN_STARTUP";

/// The deployment's `main` for one case.
fn deployment(case: &str) -> ExitCode {
    let mut plugins = PluginSet::builtin();
    plugins.add(&VALID).add(&IDENTIFIED);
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
    listing_and_allowlist(state);
    ExitCode::SUCCESS
}

fn deployed(args: &[&str]) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.env(CASE, "valid").args(args);
    command
}

/// `plugins` and `serve --plugins` of a build with `localdisk` and
/// two test plugins, over accounts of each and one of a plugin it lacks.
fn listing_and_allowlist(state: &std::path::Path) {
    let run = |args: &[&str]| {
        let output = deployed(args).output().unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    let (code, out, err) = run(&["plugins"]);
    assert_eq!(code, Some(0), "{err}");
    let version = env!("CARGO_PKG_VERSION");
    for line in [
        &format!("plugin localdisk version {version} layout 1 (enabled): Local folder"),
        "plugin test.disk version 1 layout 1 (enabled): Test disk",
    ] {
        assert!(out.lines().any(|l| l == line), "{out}");
    }
    assert!(
        out.contains("\n  root (Location, LocalPath, required): "),
        "{out}"
    );
    assert!(!out.contains("accounts of"), "{out}");
    println!("plugin startup list: ok");

    let untouched = tempfile::tempdir().unwrap();
    let empty = untouched.path().to_str().unwrap();
    for command in ["serve", "plugins"] {
        let (code, _, err) = run(&[command, "--state-dir", empty, "--plugins", "localdisk,a.b"]);
        assert_eq!(code, Some(2), "{err}");
        assert!(
            err.contains(
                "\"a.b\" is not in this build, which contains localdisk, test.disk, test.identified"
            ),
            "{err}"
        );
        assert_eq!(untouched.path().read_dir().unwrap().count(), 0);
    }
    println!("plugin startup unknown-id: ok");

    let roots = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(add_accounts(state, roots.path()));
    let state = state.to_str().unwrap();
    let (code, out, err) = run(&["plugins", "--state-dir", state, "--plugins", "localdisk"]);
    assert_eq!(code, Some(0), "{err}");
    let used: Vec<&str> = out.lines().filter(|l| l.contains("accounts of")).collect();
    assert_eq!(
        used,
        [
            "accounts of localdisk: 1 (enabled)",
            "accounts of test.disk: 2 (disabled)",
            "accounts of test.folder: 1 (not in this build)",
            "accounts of test.identified: 1 (disabled)",
        ]
    );
    println!("plugin startup accounts: ok");

    for (restrict, disabled, unconfirmed) in [(true, 2, 0), (false, 0, 1)] {
        let mut command = deployed(&["serve", "--state-dir", state, "--listen", "127.0.0.1:0"]);
        if restrict {
            command.args(["--plugins", "localdisk"]);
        }
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        let mut lines = Vec::new();
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            // Messages are quoted: `\"` for a quote inside.
            let line = line.unwrap().replace("\\\"", "\"");
            let listening = line.starts_with("listening on ");
            lines.push(line);
            if listening {
                break;
            }
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            lines.last().unwrap().starts_with("listening on "),
            "{lines:?}"
        );
        let count = |text: &str| lines.iter().filter(|l| l.contains(text)).count();
        assert_eq!(
            count("is unavailable: plugin \"test.disk\" is disabled"),
            disabled,
            "{lines:?}"
        );
        assert_eq!(
            count("is unavailable: plugin \"test.folder\" is not in this build"),
            1,
            "{lines:?}"
        );
        assert_eq!(
            count("gets no data until its provider account is confirmed"),
            unconfirmed,
            "{lines:?}"
        );
    }
    println!("plugin startup serve: ok");
}

async fn add_accounts(state: &std::path::Path, roots: &std::path::Path) {
    let lock = StateLock::acquire(&Config::new(state).unwrap()).unwrap();
    let store = MetadataStore::open(lock, ReadConnections::default())
        .await
        .unwrap();
    let clock = std::sync::Arc::new(SystemWallClock);
    Auth::new(&store, clock, AuthPolicy::default())
        .unwrap()
        .create_owner(
            "owner",
            &Password::new("correct horse battery staple").unwrap(),
        )
        .await
        .unwrap();
    Keyring::new(&store).initialize().await.unwrap();
    let registry = Registry::new(&store);
    let host = registry.create_host("h", "local").await.unwrap().id;
    let folder = |name: &str| {
        let root = roots.join(name);
        std::fs::create_dir(&root).unwrap();
        root
    };
    registry
        .add_localdisk_account(host, "disk", LocalDiskConfig::new(folder("disk")))
        .await
        .unwrap();
    let accounts: [(&str, &dyn BackendPlugin); 4] = [
        ("a", &VALID),
        ("b", &VALID),
        ("c", &FOLDER),
        ("d", &IDENTIFIED),
    ];
    for (name, plugin) in accounts {
        let config = AccountConfig::new().with("root", folder(name).to_str().unwrap());
        registry
            .add_plugin_account(host, name, plugin, &config)
            .await
            .unwrap();
    }
    store.close().await;
}
