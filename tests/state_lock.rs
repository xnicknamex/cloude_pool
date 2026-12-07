//! One process per state directory: a second process (library or daemon
//! binary) is refused while the lock is held, and a killed holder does not
//! leave a stale lock behind.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};

use cloude_pool::config::Config;
use cloude_pool::state::{StateLock, StateLockError};
use common::{names, open_at, p};

const CHILD_STATE_ENV: &str = "CLOUDE_POOL_TEST_LOCK_CHILD_STATE";

/// Child-process body: open the store (taking the lock), report, then hold
/// it until stdin closes or the process is killed.
#[tokio::test]
#[ignore = "helper process for a_second_process_is_refused_while_the_lock_is_held"]
async fn lock_child_holds_state() {
    let Ok(state) = std::env::var(CHILD_STATE_ENV) else {
        return;
    };
    let (store, ns) = open_at(Path::new(&state)).await;
    ns.create_dir(&p("/written-by-child")).await.unwrap();
    // Leading newline: libtest prints "test <name> ... " without one.
    println!("\nCHILD locked");
    let mut sink = Vec::new();
    std::io::stdin().read_to_end(&mut sink).unwrap();
    store.close().await;
}

fn run_daemon(state: &Path, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .arg("--state-dir")
        .arg(state)
        .args(extra)
        .output()
        .unwrap()
}

#[test]
fn a_second_process_is_refused_while_the_lock_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "lock_child_holds_state",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_STATE_ENV, state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            stdout.read_line(&mut line).unwrap() > 0,
            "child exited early"
        );
        if line.trim() == "CHILD locked" {
            break;
        }
    }

    // The library refuses a second holder in another process.
    let config = Config::new(state).unwrap();
    assert!(matches!(
        StateLock::acquire(&config),
        Err(StateLockError::AlreadyLocked(_))
    ));
    // So does the daemon binary, with a clear message and exit code 1.
    let refused = run_daemon(state, &[]);
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("in use by another cloude_pool process"),
        "{stderr}"
    );

    // Kill the holder (no graceful close): the OS releases the lock.
    child.kill().unwrap();
    child.wait().unwrap();
    let lock = StateLock::acquire(&config).unwrap();
    drop(lock);

    // The daemon now starts and reports the configured connection counts.
    let ok = run_daemon(state, &["--read-connections", "6"]);
    assert_eq!(
        ok.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(stdout.contains("connections: 6 read, 1 write"), "{stdout}");

    // The child's committed write survived the kill.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (store, ns) = open_at(state).await;
        assert_eq!(names(&ns, "/").await, ["written-by-child"]);
        store.close().await;
    });
}

#[test]
fn daemon_rejects_invalid_connection_settings() {
    let dir = tempfile::tempdir().unwrap();
    for bad in [["--read-connections", "0"], ["--read-connections", "65"]] {
        let out = run_daemon(dir.path(), &bad);
        assert_eq!(out.status.code(), Some(1), "{bad:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("read connections must be between 1 and 64"),
            "{bad:?}"
        );
    }
    let out = run_daemon(dir.path(), &["--read-connections", "x"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "unparseable count is a usage error"
    );
    // There is no writer setting: always exactly one writer.
    let out = run_daemon(dir.path(), &["--write-connections", "2"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unexpected argument"));
}
