//! Failures partway through a recursive delete: an injected database error
//! after some levels were already tombstoned, and the process being killed
//! while the delete runs. Either way the subtree must be entirely present or
//! entirely deleted, with no orphans and a consistent database file.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cloude_pool::namespace::{DeleteSummary, NamespaceError, Node};
use common::{
    TestPool, bulk_tree, integrity_check, live_subtree_size, metadata_path, names, open_at,
    orphan_count, p, put_file, raw_pool,
};

/// Every live node below `path`, depth first, as (path, node).
async fn walk(ns: &cloude_pool::namespace::Namespace, path: &str) -> Vec<(String, Node)> {
    let mut out = Vec::new();
    let mut stack = vec![path.to_string()];
    while let Some(dir) = stack.pop() {
        let mut cursor = None;
        loop {
            let page = ns.list_dir(&p(&dir), cursor.as_ref(), 100).await.unwrap();
            for node in page.entries {
                let child = format!("{}/{}", dir.trim_end_matches('/'), node.name);
                if node.kind == cloude_pool::namespace::NodeKind::Directory {
                    stack.push(child.clone());
                }
                out.push((child, node));
            }
            match page.next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[tokio::test]
async fn injected_failure_partway_through_delete_changes_nothing() {
    let t = TestPool::new().await;
    // The poisoned directory sits at depth 2 of /tree. Levels 3 and 4 below
    // it, and the bulk subtree, are tombstoned first, so the failure happens
    // after real updates were already made inside the transaction.
    t.ns.create_dir(&p("/tree")).await.unwrap();
    t.ns.create_dir(&p("/tree/a")).await.unwrap();
    t.ns.create_dir(&p("/tree/a/poison")).await.unwrap();
    t.ns.create_dir(&p("/tree/a/poison/x")).await.unwrap();
    t.ns.create_dir(&p("/tree/a/poison/x/y")).await.unwrap();
    put_file(&t.ns, "/tree/a/poison/x/y/deep-file", 3).await;
    put_file(&t.ns, "/tree/top-file", 1).await;
    let bulk = t.ns.create_dir(&p("/tree/bulk")).await.unwrap();
    t.ns.create_dir(&p("/keep")).await.unwrap();

    let db = metadata_path(t.dir.path());
    let raw = raw_pool(&db).await;
    let (bulk_dirs, bulk_files) = bulk_tree(&raw, bulk.id.get(), 4, 3, 2).await;
    let before_tree = walk(&t.ns, "/").await;
    let before_root = t.ns.stat(&p("/")).await.unwrap();

    sqlx::query(
        "CREATE TRIGGER test_inject_failure BEFORE UPDATE OF deleted_at_ms ON nodes \
         WHEN OLD.name = 'poison' BEGIN SELECT RAISE(ABORT, 'injected failure'); END",
    )
    .execute(&raw)
    .await
    .unwrap();

    match t.ns.delete(&p("/tree")).await {
        Err(NamespaceError::Database(error)) => {
            assert!(error.to_string().contains("injected failure"), "{error}");
        }
        other => panic!("expected the injected database error, got {other:?}"),
    }

    // Nothing changed: every node, ID, version pointer, and timestamp,
    // including the parent's modification time.
    assert_eq!(walk(&t.ns, "/").await, before_tree);
    assert_eq!(t.ns.stat(&p("/")).await.unwrap(), before_root);
    assert_eq!(orphan_count(&raw).await, 0);
    assert_eq!(integrity_check(&raw).await, "ok");

    // Remove the fault: the same delete now succeeds with complete counts,
    // so no state leaked from the failed attempt.
    sqlx::query("DROP TRIGGER test_inject_failure")
        .execute(&raw)
        .await
        .unwrap();
    let summary = t.ns.delete(&p("/tree")).await.unwrap();
    assert_eq!(
        summary,
        DeleteSummary {
            directories: 6 + bulk_dirs,
            files: 2 + bulk_files,
        }
    );
    assert_eq!(names(&t.ns, "/").await, ["keep"]);
    assert_eq!(orphan_count(&raw).await, 0);
    raw.close().await;
    t.store.close().await;
}

const CHILD_STATE_ENV: &str = "CLOUDE_POOL_TEST_CRASH_CHILD_STATE";

/// Child-process body for the kill test; does nothing when run directly.
#[tokio::test]
#[ignore = "helper process for process_killed_during_recursive_delete_is_all_or_nothing"]
async fn crash_child_deletes_tree() {
    let Ok(state) = std::env::var(CHILD_STATE_ENV) else {
        return;
    };
    let (store, ns) = open_at(Path::new(&state)).await;
    // Leading newline: libtest prints "test <name> ... " without one.
    println!("\nCHILD deleting");
    let start = Instant::now();
    let summary = ns.delete(&p("/tree")).await.unwrap();
    println!("\nCHILD done {} {:?}", start.elapsed().as_micros(), summary);
    store.close().await;
}

struct ChildRun {
    /// The child reported the delete as committed before it ended.
    reported_done: bool,
    /// Microseconds the delete took, when it completed.
    delete_micros: Option<u128>,
}

/// Runs the child against `db`; kills it `kill_after` after it starts the
/// delete, or lets it finish when `kill_after` is `None`.
fn run_child(state: &Path, kill_after: Option<Duration>) -> ChildRun {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "crash_child_deletes_tree",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_STATE_ENV, state)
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
        if line.trim() == "CHILD deleting" {
            break;
        }
    }
    if let Some(delay) = kill_after {
        std::thread::sleep(delay);
        // Fails only if the child was already reaped, which wait() handles.
        let _already_exited = child.kill().is_err();
    }
    child.wait().unwrap();
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let done = rest.lines().find_map(|l| l.strip_prefix("CHILD done "));
    ChildRun {
        reported_done: done.is_some(),
        delete_micros: done.and_then(|d| d.split(' ').next()?.parse().ok()),
    }
}

/// Builds /keep and a /tree of (dirs, files) nodes in a fresh database.
async fn prepare(state: &Path) -> (i64, i64) {
    let (store, ns) = open_at(state).await;
    ns.create_dir(&p("/keep")).await.unwrap();
    let tree = ns.create_dir(&p("/tree")).await.unwrap();
    store.close().await;
    let raw = raw_pool(&metadata_path(state)).await;
    let (dirs, files) = bulk_tree(&raw, tree.id.get(), 10, 3, 4).await;
    raw.close().await;
    (tree.id.get(), i64::try_from(dirs + files + 1).unwrap())
}

#[test]
fn process_killed_during_recursive_delete_is_all_or_nothing() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Calibrate: how long does this delete take in this build?
    let dir = tempfile::tempdir().unwrap();
    rt.block_on(prepare(dir.path()));
    let calibration = run_child(dir.path(), None);
    let micros = calibration
        .delete_micros
        .expect("uninterrupted delete completes");
    let window = Duration::from_micros(u64::try_from(micros).unwrap());

    let mut intact_after_kill = 0;
    let mut outcomes = Vec::new();
    for fraction in [0.0, 0.1, 0.25, 0.4, 0.55, 0.7, 0.85, 1.0, 1.5] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let (tree_id, total) = rt.block_on(prepare(state));
        let run = run_child(state, Some(window.mul_f64(fraction)));

        rt.block_on(async {
            let raw = raw_pool(&metadata_path(state)).await;
            assert_eq!(integrity_check(&raw).await, "ok", "fraction {fraction}");
            assert_eq!(orphan_count(&raw).await, 0, "fraction {fraction}");
            let live = live_subtree_size(&raw, tree_id).await;
            assert!(
                live == total || live == 0,
                "fraction {fraction}: {live} of {total} nodes live, a partial delete"
            );
            if run.reported_done {
                assert_eq!(live, 0, "a reported commit must be durable");
            } else if live == total {
                intact_after_kill += 1;
            }
            raw.close().await;

            // The reopened store works and agrees with the raw view.
            let (store, ns) = open_at(state).await;
            let top = names(&ns, "/").await;
            assert_eq!(top.contains(&"tree".to_string()), live == total);
            assert!(top.contains(&"keep".to_string()));
            if live == total {
                ns.delete(&p("/tree")).await.unwrap();
            }
            store.close().await;
            outcomes.push((fraction, live == 0));
        });
    }
    println!("delete window {window:?}; (kill fraction, tree deleted): {outcomes:?}");
    assert!(
        intact_after_kill > 0,
        "no kill landed before the commit; outcomes {outcomes:?}"
    );
}
