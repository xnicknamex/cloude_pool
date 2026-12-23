//! Scenarios of docs/failure-handling.md section 7 that no other test file
//! shows (M7-1).

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::time::Duration;

use cloude_pool::hosts::{Condition, HostId};
use cloude_pool::mirrors::JobState;
use cloude_pool::namespace::{Actor, MirrorChoice, MoveMode};
use cloude_pool::storage::pool::PoolError;
use common::mirror::{MIB, World};
use common::{data, names, p};

const NOW: i64 = 1_800_000_000_000;

async fn two_hosts(first: usize, second: usize) -> (World, HostId, HostId) {
    let mut w = World::new().await;
    let a = w.host("a", first).await;
    let b = w.host("b", second).await;
    for host in [a, b] {
        w.choose("/", host, Some(MirrorChoice::Include)).await;
    }
    w.open().await;
    (w, a, b)
}

/// The local disk refuses the staging files, as a full one does.
#[tokio::test]
async fn a_staging_disk_that_takes_nothing_keeps_the_previous_version() {
    let (w, a, b) = two_hosts(5, 5).await;
    let old = data(MIB, 1);
    w.put("/f", &old).await;
    let objects = (w.objects_on(a), w.objects_on(b));
    let staging = w.t().dir.path().join("staging");
    std::fs::remove_dir_all(&staging).unwrap();

    let new = data(2 * MIB, 2);
    let refused = w
        .pool()
        .write(&[a, b], new.len() as u64, &mut &new[..])
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, PoolError::WriteAborted { cause, .. }
            if matches!(**cause, PoolError::Staging(_))),
        "{refused:?}"
    );
    assert_eq!(w.read("/f").await, old, "reads need no staging");
    assert_eq!((w.objects_on(a), w.objects_on(b)), objects);
    let reserved = "SELECT COUNT(*) FROM capacity_reservations";
    assert_eq!(w.sql_i64(reserved).await, 0);

    // Once there is room again, the next write works without a restart.
    std::fs::create_dir(&staging).unwrap();
    w.put("/f", &new).await;
    assert_eq!(w.read("/f").await, new);
}

/// Three of a host's accounts out: the other host serves the file, and the
/// indexes that can be reached are counted once, however many hosts have
/// them. Nothing is moved or repaired for it.
#[tokio::test]
async fn three_accounts_out_leave_the_other_host_serving() {
    let (w, a, b) = two_hosts(5, 13).await;
    let bytes = data(3 * MIB, 1);
    let version = w.put("/f", &bytes).await;
    for account in &w.accounts(a)[..3] {
        w.faults[account].set(Condition::Unavailable, None);
    }
    assert_eq!(w.read("/f").await, bytes);
    w.set_down(b, true);
    let len = bytes.len() as u64;
    let mut out = Vec::new();
    let read = w.pool().read_path(&p("/f"), 0..len, &mut out).await;
    assert!(
        matches!(
            read,
            Err(PoolError::NotEnoughShards {
                needed: 3,
                found: 2,
                ..
            })
        ),
        "{read:?}"
    );
    assert!(out.is_empty(), "nothing made up in its place");
    assert!(w.mirrors().step(NOW).await.unwrap().is_empty());
    w.set_down(b, false);
    assert_eq!(w.read("/f").await, bytes);
    assert!(w.complete_on(version, b).await);
}

/// Renamed during its repair, a file is repaired under its new name; deleted
/// during it, the repair stops and brings nothing back.
#[tokio::test]
async fn a_rename_or_delete_during_a_repair_leaves_nothing_stale() {
    for delete in [false, true] {
        let (w, a, b) = two_hosts(5, 5).await;
        let bytes = data(4 * MIB, 1);
        let version = w.put("/f", &bytes).await;
        w.t().ns.create_dir(&p("/d")).await.unwrap();
        for i in 0..w.accounts(b).len() {
            let dir = w.roots.path().join(format!("b-{i}/objects"));
            for entry in std::fs::read_dir(dir).unwrap() {
                std::fs::remove_file(entry.unwrap().path()).unwrap();
            }
        }
        w.mirrors()
            .repair(&p("/f"), b, &Actor::system())
            .await
            .unwrap();
        for account in w.accounts(b) {
            w.faults[account].set_latency(Duration::from_millis(30));
        }
        let change = async {
            while w.objects_on(b) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if delete {
                w.t().ns.delete(&p("/f")).await.unwrap();
            } else {
                let (from, to) = (p("/f"), p("/d/g"));
                w.t()
                    .ns
                    .move_node(&from, &to, MoveMode::NoReplace)
                    .await
                    .unwrap();
            }
            assert_eq!(w.job_states().await[0].0, JobState::Running);
        };
        let (report, ()) = tokio::join!(w.mirrors().step(NOW), change);
        report.unwrap();
        if delete {
            assert!(names(&w.t().ns, "/").await == ["d"]);
            assert_eq!(w.job_states().await[0].0, JobState::Cancelled);
            assert!(!w.complete_on(version, b).await);
        } else {
            assert_eq!(w.job_states().await[0].0, JobState::Done);
            assert!(w.complete_on(version, b).await);
            w.set_down(a, true);
            assert_eq!(w.read("/d/g").await, bytes);
        }
        let planned = "SELECT COUNT(*) FROM shard_objects WHERE state = 'planned'";
        assert_eq!(w.sql_i64(planned).await, 0);
        let reserved = "SELECT COUNT(*) FROM capacity_reservations";
        assert_eq!(w.sql_i64(reserved).await, 0);
    }
}
