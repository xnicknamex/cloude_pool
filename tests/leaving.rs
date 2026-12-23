//! Draining accounts and declaring them lost (M6-5, ADR 0014 section 6).

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use cloude_pool::hosts::{Condition, HostId, Lifecycle, ObjectName, Registry};
use cloude_pool::metadata::{FenceRejected, WriteFence};
use cloude_pool::mirrors::{JobKind, JobState, MirrorError, RETRY_AFTER_MS};
use cloude_pool::namespace::{Actor, FileVersionId, MirrorChoice};
use cloude_pool::plugins::PluginSet;
use cloude_pool::storage::pool::PoolError;
use common::mirror::World;
use common::{data, p};
use tokio::io::AsyncReadExt;

fn now() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    since.as_millis() as i64
}

async fn world(accounts: usize) -> (World, HostId) {
    let mut w = World::new().await;
    let host = w.host("a", accounts).await;
    w.choose("/", host, Some(MirrorChoice::Include)).await;
    w.open().await;
    (w, host)
}

async fn step(w: &World) -> (u64, u64) {
    let report = w.mirrors().step(now()).await.unwrap();
    (report.done, report.blocked)
}

/// Rows that may name an object on account `i` of the only host.
async fn rows_on(w: &World, host: HostId, i: usize) -> i64 {
    let account = w.accounts(host)[i].get();
    w.sql_i64(&format!(
        "SELECT COUNT(*) FROM shard_objects WHERE account_id = {account} AND state <> 'absent'"
    ))
    .await
}

fn files_on(w: &World, i: usize) -> usize {
    let dir = w.roots.path().join(format!("a-{i}/objects"));
    std::fs::read_dir(dir).unwrap().count()
}

/// Every counted slot once, and no two indexes of a stripe on one account.
async fn assert_layout(w: &World) {
    for sql in [
        "SELECT COUNT(*) FROM (SELECT 1 FROM shard_objects WHERE state = 'stored' \
         AND retiring = 0 GROUP BY version_id, host_id, stripe, shard_index HAVING COUNT(*) > 1)",
        "SELECT COUNT(*) FROM (SELECT 1 FROM shard_objects WHERE state <> 'absent' \
         GROUP BY version_id, host_id, stripe, account_id HAVING COUNT(*) > 1)",
    ] {
        assert_eq!(w.sql_i64(sql).await, 0, "{sql}");
    }
}

async fn lifecycle(w: &World, host: HostId, i: usize) -> Lifecycle {
    let registry = Registry::new(&w.t().store);
    let account = registry.account(w.accounts(host)[i]).await.unwrap();
    account.lifecycle
}

async fn min_indexes(w: &World, version: FileVersionId) -> u8 {
    let placement = w.pool().placement(version).await.unwrap().unwrap();
    placement.min_available_indexes
}

#[tokio::test]
async fn a_drain_moves_every_shard_and_nothing_new_arrives() {
    let (w, host) = world(6).await;
    let (large, small) = (data(3_000_000, 1), data(1000, 2));
    let old = w.put("/f", &data(1_500_000, 3)).await;
    let version = w.put("/f", &large).await;
    w.put("/s", &small).await;
    w.put("/gone", &data(600_000, 4)).await;
    let deleted_here = {
        let before = rows_on(&w, host, 0).await;
        w.t().ns.delete(&p("/gone")).await.unwrap();
        before
    };
    let account = w.accounts(host)[0];
    let preview = w.mirrors().drain_preview(account).await.unwrap();
    assert_eq!(
        (preview.room.reason.clone(), preview.holds_backups),
        (None, false)
    );
    assert!(
        preview.room.objects > 0 && preview.room.others > 0,
        "{preview:?}"
    );
    assert_eq!(
        (preview.room.objects + preview.room.others) as i64,
        deleted_here
    );
    assert_eq!(
        lifecycle(&w, host, 0).await,
        Lifecycle::Active,
        "only looked"
    );

    w.mirrors()
        .start_drain(account, &Actor::system())
        .await
        .unwrap();
    let new = w.put("/new", &data(2_000_000, 5)).await;
    assert_eq!(rows_on(&w, host, 0).await, deleted_here, "no new data");
    let (done, blocked) = step(&w).await;
    assert!(done > 0 && blocked == 0, "{:?}", w.job_states().await);
    let left = w.mirrors().leaving(account).await.unwrap().unwrap();
    assert_eq!((left.to_move, left.others), (0, preview.room.others));
    assert_eq!(files_on(&w, 0) as u64, preview.room.others);
    assert_layout(&w).await;
    w.faults[&account].set(Condition::Unavailable, None);
    for v in [old, version, new] {
        assert!(w.complete_on(v, host).await);
        assert_eq!(min_indexes(&w, v).await, 5);
    }
    assert_eq!((w.read("/f").await, w.read("/s").await), (large, small));
    let of_deleted = "SELECT COUNT(*) FROM mirror_jobs j JOIN file_versions v \
        ON v.id = j.version_id JOIN nodes n ON n.id = v.node_id \
        WHERE n.deleted_at_ms IS NOT NULL";
    assert_eq!(w.sql_i64(of_deleted).await, 0);
    // Moved once, and the usage of both accounts is right.
    assert_eq!(step(&w).await, (0, 0));
    let wrong = "SELECT COUNT(*) FROM account_capacity c WHERE objects_used <> \
        (SELECT COUNT(*) FROM shard_objects s WHERE s.account_id = c.account_id \
         AND s.state = 'stored')";
    assert_eq!(w.sql_i64(wrong).await, 0);
    assert_eq!(
        w.sql_i64("SELECT COUNT(*) FROM capacity_reservations")
            .await,
        0
    );
}

/// Gate: without a distinct destination a drain blocks; indexes are never
/// co-located.
#[tokio::test]
async fn a_drain_without_a_destination_is_refused_or_waits() {
    let (w, host) = world(5).await;
    let version = w.put("/f", &data(2_000_000, 1)).await;
    let account = w.accounts(host)[0];
    let preview = w.mirrors().drain_preview(account).await.unwrap();
    assert_eq!(preview.room.blocked_versions, 1);
    assert_eq!(preview.room.first_blocked, [version]);
    let refused = w.mirrors().start_drain(account, &Actor::system()).await;
    assert!(
        matches!(&refused, Err(MirrorError::DrainBlocked(why)) if why.contains("4 usable accounts")
            || why.contains("distinct accounts")),
        "{refused:?}"
    );
    assert_eq!(lifecycle(&w, host, 0).await, Lifecycle::Active);

    // Room that disappears after the start only delays it.
    let (w, host) = world(6).await;
    let version = w.put("/f", &data(3_000_000, 2)).await;
    let account = w.accounts(host)[0];
    w.mirrors()
        .start_drain(account, &Actor::system())
        .await
        .unwrap();
    let registry = Registry::new(&w.t().store);
    let spare = w.accounts(host)[5];
    registry.set_account_enabled(spare, false).await.unwrap();
    let before = rows_on(&w, host, 0).await;
    assert_eq!(step(&w).await, (0, 1));
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    assert_eq!((job.kind, job.state), (JobKind::Move, JobState::Blocked));
    assert_eq!(rows_on(&w, host, 0).await, before);
    assert!(w.complete_on(version, host).await);
    assert_layout(&w).await;
    registry.set_account_enabled(spare, true).await.unwrap();
    let report = w.mirrors().step(now() + RETRY_AFTER_MS).await.unwrap();
    assert_eq!((report.done, report.blocked), (1, 0));
    assert_eq!(rows_on(&w, host, 0).await, 0);
}

#[tokio::test]
async fn a_drain_is_refused_when_the_others_lack_room_for_all_of_it() {
    let mut w = World::new().await;
    let host = w.host("a", 6).await;
    w.choose("/", host, Some(MirrorChoice::Include)).await;
    w.open().await;
    for i in 0..20 {
        w.put(&format!("/{i}"), &data(200_000, i)).await;
    }
    let account = w.accounts(host)[0];
    // Each file fits on its own; together they need more free slots.
    w.sql_i64(
        "UPDATE account_capacity SET objects_limit = objects_used + 1 \
         WHERE account_id <> 1 RETURNING 1",
    )
    .await;
    let room = w.mirrors().drain_preview(account).await.unwrap().room;
    assert!(room.objects > 5, "{room:?}");
    assert_eq!(room.blocked_versions, 0, "{room:?}");
    let refused = w.mirrors().start_drain(account, &Actor::system()).await;
    assert!(matches!(refused, Err(MirrorError::DrainBlocked(_))));
}

/// Gate: a stop at any point resumes; at every moment one whole copy
/// counts, and reads are exact.
#[tokio::test]
async fn a_drain_stopped_at_any_point_resumes_and_never_loses_a_copy() {
    let (mut w, host) = world(6).await;
    let bytes = data(4_000_000, 1);
    let version = w.put("/f", &bytes).await;
    let account = w.accounts(host)[0];
    let start = rows_on(&w, host, 0).await;
    w.mirrors()
        .start_drain(account, &Actor::system())
        .await
        .unwrap();
    let mut finished = false;
    let mut stops = 0;
    for round in 0..60u64 {
        for a in w.accounts(host) {
            w.faults[a].set_latency(Duration::from_millis(15));
        }
        let limit = Duration::from_millis(40 + 13 * round);
        match tokio::time::timeout(limit, w.mirrors().step(now())).await {
            Ok(report) => {
                assert_eq!(report.unwrap().blocked, 0, "{:?}", w.job_states().await);
                finished = true;
            }
            Err(_) => stops += 1,
        }
        w.restart().await;
        assert!(w.complete_on(version, host).await, "round {round}");
        assert_layout(&w).await;
        if round % 5 == 0 {
            assert_eq!(w.read("/f").await, bytes, "round {round}");
        }
        if finished {
            break;
        }
    }
    assert!(finished && stops > 3, "{stops} stops");
    assert_eq!((rows_on(&w, host, 0).await, files_on(&w, 0)), (0, 0));
    assert!(start > 0);
    let stored = w
        .sql_i64("SELECT COUNT(*) FROM shard_objects WHERE state = 'stored'")
        .await;
    assert_eq!(w.objects_on(host) as i64, stored, "no strays");
    assert_eq!(w.read("/f").await, bytes);
}

/// A healthy account's shards are copied, not rebuilt; copies the file no
/// longer wants on the host are left alone.
#[tokio::test]
async fn a_drain_reads_only_what_it_moves() {
    let (w, host) = world(6).await;
    w.put("/f", &data(3_000_000, 1)).await;
    let excluded = w.put("/x", &data(3_000_000, 2)).await;
    w.choose("/x", host, Some(MirrorChoice::Exclude)).await;
    let account = w.accounts(host)[0];
    let room = w.mirrors().drain_preview(account).await.unwrap().room;
    assert_eq!(room.versions, 1);
    assert!(room.others > 0);
    for a in w.accounts(host) {
        w.faults[a].record_gets();
    }
    w.mirrors()
        .start_drain(account, &Actor::system())
        .await
        .unwrap();
    assert_eq!(step(&w).await, (1, 0));
    let of = |a| {
        w.faults[a]
            .recorded_gets()
            .into_iter()
            .map(|(name, _)| name)
    };
    let moved: BTreeSet<ObjectName> = of(&account).collect();
    assert_eq!(moved.len() as u64, room.objects);
    let others: BTreeSet<ObjectName> = w.accounts(host)[1..].iter().flat_map(of).collect();
    assert_eq!(others, moved, "only the new copies were read back");
    let jobs = format!(
        "SELECT COUNT(*) FROM mirror_jobs WHERE version_id = {}",
        excluded.get()
    );
    assert_eq!(w.sql_i64(&jobs).await, 0);
}

/// A read that chose the old shard finishes with it.
#[tokio::test]
async fn old_objects_outlive_the_reads_that_may_use_them() {
    let (w, host) = world(6).await;
    let bytes = data(9_000_000, 1);
    w.put("/f", &bytes).await;
    let pool = w.pool.clone().unwrap();
    let (mut sink, mut source) = tokio::io::duplex(1024);
    let read = tokio::spawn(async move {
        pool.read_path(&p("/f"), 0..9_000_000, &mut sink)
            .await
            .unwrap();
    });
    let mut got = vec![0; 1024];
    source.read_exact(&mut got).await.unwrap();
    let account = w.accounts(host)[0];
    let held = files_on(&w, 0);
    w.mirrors()
        .start_drain(account, &Actor::system())
        .await
        .unwrap();
    let finish = async {
        let retiring = "SELECT COUNT(*) FROM shard_objects WHERE retiring = 1";
        while (w.sql_i64(retiring).await as usize) < held {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(files_on(&w, 0), held, "still being read");
        source.read_to_end(&mut got).await.unwrap();
    };
    let (report, ()) = tokio::join!(w.mirrors().step(now()), finish);
    read.await.unwrap();
    assert!(got == bytes);
    assert_eq!(report.unwrap().done, 1);
    assert_eq!(files_on(&w, 0), 0);
}

/// The old object goes only after a verified replacement counts.
#[tokio::test]
async fn an_old_shard_whose_delete_fails_counts_for_nothing_and_is_deleted_later() {
    let (w, host) = world(6).await;
    let bytes = data(2_000_000, 1);
    let version = w.put("/f", &bytes).await;
    let account = w.accounts(host)[0];
    w.mirrors()
        .start_drain(account, &Actor::system())
        .await
        .unwrap();
    let held = files_on(&w, 0);
    assert!(held > 0);
    // Out: rebuilt from the others, and the delete waits.
    w.faults[&account].set(Condition::Unavailable, None);
    assert_eq!(step(&w).await, (0, 1));
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    assert!(job.detail.contains("cleanup pending"), "{}", job.detail);
    assert!(w.complete_on(version, host).await);
    assert_eq!(min_indexes(&w, version).await, 5);
    let left = w.mirrors().leaving(account).await.unwrap().unwrap();
    assert_eq!((left.to_move, left.others as usize), (0, held));
    w.faults[&account].clear(Condition::Unavailable);
    let report = w.mirrors().step(now() + RETRY_AFTER_MS).await.unwrap();
    assert_eq!(report.done, 1);
    assert_eq!(files_on(&w, 0), 0);
    assert_eq!(w.read("/f").await, bytes);
}

/// A replacement that cannot be read back replaces nothing.
#[tokio::test]
async fn an_unverified_replacement_leaves_the_old_shard_in_place() {
    let (w, host) = world(6).await;
    let version = w.put("/f", &data(200_000, 1)).await;
    let from = (0..6).find(|&i| files_on(&w, i) > 0).unwrap();
    let account = w.accounts(host)[from];
    w.mirrors()
        .start_drain(account, &Actor::system())
        .await
        .unwrap();
    let spare = (0..6).find(|&i| files_on(&w, i) == 0).unwrap();
    w.faults[&w.accounts(host)[spare]].set_corrupt_reads(true);
    assert_eq!(step(&w).await, (0, 1), "{:?}", w.job_states().await);
    assert_eq!((files_on(&w, from), files_on(&w, spare)), (1, 0));
    assert!(w.complete_on(version, host).await);
    w.faults[&w.accounts(host)[spare]].set_corrupt_reads(false);
    let report = w.mirrors().step(now() + RETRY_AFTER_MS).await.unwrap();
    assert_eq!(report.done, 1);
    assert_eq!((files_on(&w, from), files_on(&w, spare)), (0, 1));
}

#[tokio::test]
async fn a_drain_can_be_paused_resumed_and_ended() {
    let (w, host) = world(6).await;
    let version = w.put("/f", &data(9_000_000, 1)).await;
    let account = w.accounts(host)[0];
    let system = Actor::system();
    let all = rows_on(&w, host, 0).await;
    let wrong = w.mirrors().set_drain_paused(account, true, &system).await;
    assert!(matches!(wrong, Err(MirrorError::WrongLifecycle { .. })));
    w.mirrors().start_drain(account, &system).await.unwrap();
    // Paused in the middle of a run.
    for a in w.accounts(host) {
        w.faults[a].set_latency(Duration::from_millis(20));
    }
    let pause = async {
        let moved = "SELECT COUNT(*) FROM shard_objects WHERE attempt > 0 AND state = 'stored'";
        while w.sql_i64(moved).await == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        w.mirrors()
            .set_drain_paused(account, true, &system)
            .await
            .unwrap();
    };
    let (report, ()) = tokio::join!(w.mirrors().step(now()), pause);
    assert_eq!(report.unwrap().stopped, 1, "{:?}", w.job_states().await);
    let left = w.mirrors().leaving(account).await.unwrap().unwrap();
    assert!(left.paused && left.to_move > 0);
    assert!(w.complete_on(version, host).await);
    for a in w.accounts(host) {
        w.faults[a].set_latency(Duration::ZERO);
    }
    assert_eq!(step(&w).await, (0, 0), "paused");
    assert_eq!(lifecycle(&w, host, 0).await, Lifecycle::Draining);
    // Resumed: the job that the pause stopped does not stand in the way.
    tokio::time::sleep(Duration::from_millis(5)).await;
    w.mirrors()
        .set_drain_paused(account, false, &system)
        .await
        .unwrap();
    assert_eq!(step(&w).await, (1, 0));
    assert_eq!(rows_on(&w, host, 0).await, 0);
    assert!(all > 0);
    w.mirrors().stop_drain(account, &system).await.unwrap();
    assert_eq!(lifecycle(&w, host, 0).await, Lifecycle::Active);
    assert_eq!(w.mirrors().leaving(account).await.unwrap(), None);
    // What the owner cancels stays cancelled until the drain is resumed.
    let from = w.accounts(host)[1];
    w.mirrors().start_drain(from, &system).await.unwrap();
    w.mirrors().reconcile(now()).await.unwrap();
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    tokio::time::sleep(Duration::from_millis(5)).await;
    w.mirrors().cancel(job.id).await.unwrap();
    assert_eq!(step(&w).await, (0, 0));
    assert!(rows_on(&w, host, 1).await > 0);
}

/// Gate: a lost account's shards are stored elsewhere; when it returns,
/// nothing on it comes back by itself.
#[tokio::test]
async fn a_lost_account_is_replaced_and_resurrects_nothing_when_it_returns() {
    let (w, host) = world(6).await;
    let system = Actor::system();
    let bytes = data(3_000_000, 1);
    let version = w.put("/f", &bytes).await;
    w.put("/gone", &data(2_000_000, 2)).await;
    let account = w.accounts(host)[0];
    let held = files_on(&w, 0);
    let preview = w.mirrors().loss_preview(account).await.unwrap();
    assert_eq!(preview.impact.versions, 2);
    assert_eq!(preview.impact.objects as usize, held);
    assert!(preview.impact.unreadable.is_empty());
    w.mirrors()
        .declare_lost(account, preview.token, &system)
        .await
        .unwrap();
    assert!(w.pool().backends().get(account).is_none());
    let opened = w
        .pool()
        .backends()
        .activate(&registry_of(&w), &PluginSet::builtin(), account)
        .await;
    assert!(opened.is_err(), "only after the owner takes it back");
    assert!(!w.complete_on(version, host).await, "it no longer counts");
    w.t().ns.delete(&p("/gone")).await.unwrap();
    assert_eq!(step(&w).await, (1, 0), "{:?}", w.job_states().await);
    assert!(w.complete_on(version, host).await);
    assert_layout(&w).await;
    assert_eq!(files_on(&w, 0), held, "a lost account is not touched");
    assert_eq!(step(&w).await, (0, 0));

    w.mirrors()
        .account_returned(account, &system)
        .await
        .unwrap();
    let registry = Registry::new(&w.t().store);
    let opened = w
        .pool()
        .backends()
        .activate(&registry, &PluginSet::builtin(), account)
        .await
        .unwrap();
    assert_eq!(opened, Ok(()));
    let counted = "SELECT COUNT(*) FROM shard_objects WHERE account_id = 1 \
                   AND state = 'stored' AND retiring = 0 AND damage IS NULL";
    assert_eq!(w.sql_i64(counted).await, 0);
    assert!(w.t().ns.stat(&p("/gone")).await.is_err());
    assert_eq!(step(&w).await, (0, 0));
    for hour in 0..30 {
        w.mirrors().scrub(now() + hour * 3_600_000).await.unwrap();
    }
    assert_eq!(w.sql_i64(counted).await, 0, "replaced or deleted");
    assert_layout(&w).await;
    assert_eq!(w.read("/f").await, bytes);
}

/// Where nothing replaced them, returned shards count once verified.
#[tokio::test]
async fn returned_shards_count_only_once_they_are_verified() {
    let (w, host) = world(5).await;
    let system = Actor::system();
    let bytes = data(1_500_000, 1);
    let version = w.put("/f", &bytes).await;
    let account = w.accounts(host)[0];
    w.mirrors().set_scrub_days(1).await.unwrap();
    for hour in 0..25 {
        w.mirrors().scrub(now() + hour * 3_600_000).await.unwrap();
    }
    let verified = "SELECT COUNT(*) FROM shard_objects WHERE account_id = 1 \
                    AND verified_at_ms IS NOT NULL";
    assert!(w.sql_i64(verified).await > 0);
    let token = w.mirrors().loss_preview(account).await.unwrap().token;
    w.mirrors()
        .declare_lost(account, token, &system)
        .await
        .unwrap();
    assert_eq!(step(&w).await, (0, 1), "no destination: blocked");
    assert_eq!(min_indexes(&w, version).await, 4);
    assert_eq!(w.read("/f").await, bytes);
    // One object was damaged while it was away.
    let dir = w.roots.path().join("a-0/objects");
    let one = std::fs::read_dir(dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut object = std::fs::read(&one).unwrap();
    object[100] ^= 1;
    std::fs::write(&one, object).unwrap();

    w.mirrors()
        .account_returned(account, &system)
        .await
        .unwrap();
    let registry = Registry::new(&w.t().store);
    let plugins = PluginSet::builtin();
    let opened = w.pool().backends().activate(&registry, &plugins, account);
    assert_eq!(opened.await.unwrap(), Ok(()));
    assert!(!w.complete_on(version, host).await, "not before a check");
    assert_eq!(w.sql_i64(verified).await, 0, "the next to be checked");
    // The open move is obsolete; the repair verifies the copy.
    step(&w).await;
    let (_, repairs) = w.mirrors().scrub(now()).await.unwrap();
    assert_eq!(repairs, 1);
    assert_eq!(step(&w).await, (1, 0), "{:?}", w.job_states().await);
    assert!(w.complete_on(version, host).await);
    assert_eq!(min_indexes(&w, version).await, 5);
    assert_eq!(w.read("/f").await, bytes);
}

#[tokio::test]
async fn the_loss_preview_names_what_becomes_unreadable() {
    let (mut w, host) = world(3).await;
    let system = Actor::system();
    let bytes = data(1000, 1);
    let version = w.put("/s", &bytes).await;
    for i in 0..2 {
        let account = w.accounts(host)[i];
        let seen = w.mirrors().loss_preview(account).await.unwrap();
        assert!(seen.impact.unreadable.is_empty());
        w.mirrors()
            .declare_lost(account, seen.token, &system)
            .await
            .unwrap();
        let again = w.mirrors().declare_lost(account, seen.token, &system).await;
        assert!(matches!(again, Err(MirrorError::WrongLifecycle { .. })));
    }
    let last = w.accounts(host)[2];
    let seen = w.mirrors().loss_preview(last).await.unwrap();
    assert_eq!(seen.impact.unreadable, [version]);
    // Another file since: the preview no longer names all that is lost.
    let stale = seen.token;
    let first = w.accounts(host)[0];
    w.mirrors().account_returned(first, &system).await.unwrap();
    assert_eq!(
        w.mirrors()
            .loss_preview(last)
            .await
            .unwrap()
            .impact
            .unreadable,
        [version]
    );
    let registry = Registry::new(&w.t().store);
    registry.set_account_enabled(first, false).await.unwrap();
    w.sql_i64("UPDATE shard_objects SET damage = NULL WHERE account_id = 1 RETURNING 1")
        .await;
    let changed = w.mirrors().declare_lost(last, stale, &system).await;
    assert!(matches!(changed, Err(MirrorError::PreviewChanged)));
    let token = w.mirrors().loss_preview(last).await.unwrap().token;
    w.mirrors()
        .declare_lost(last, token, &system)
        .await
        .unwrap();

    // Lost accounts stay closed over a restart, and nothing is made up.
    w.closed = w.accounts(host).to_vec();
    w.restart().await;
    let mut out = Vec::new();
    let failed = w.pool().read(version, 0..1000, &mut out).await;
    assert!(matches!(failed, Err(PoolError::NotEnoughShards { .. })));
    assert!(
        w.t().ns.stat(&p("/s")).await.is_ok(),
        "the file stays listed"
    );
    w.mirrors().account_returned(last, &system).await.unwrap();
    let plugins = PluginSet::builtin();
    let set = cloude_pool::storage::pool::BackendSet::open(&registry_of(&w), &plugins)
        .await
        .unwrap();
    let states: Vec<bool> = w
        .accounts(host)
        .iter()
        .map(|&a| set.get(a).is_some())
        .collect();
    assert_eq!(states, [true, false, true], "a lost account is not opened");
    let registry = registry_of(&w);
    let opened = w.pool().backends().activate(&registry, &plugins, last);
    assert_eq!(opened.await.unwrap(), Ok(()));
    assert_eq!(w.read("/s").await, bytes, "read, and verified, at once");
}

fn registry_of(w: &World) -> Registry {
    Registry::new(&w.t().store)
}

#[tokio::test]
async fn an_outage_drains_and_declares_nothing_and_a_revoked_session_neither() {
    let (w, host) = world(6).await;
    w.put("/f", &data(2_000_000, 1)).await;
    w.set_down(host, true);
    assert_eq!(step(&w).await, (0, 0));
    assert_eq!(w.sql_i64("SELECT COUNT(*) FROM account_leaving").await, 0);
    w.set_down(host, false);

    let revoked = Actor::fenced(&Revoked);
    let (account, m) = (w.accounts(host)[0], w.mirrors());
    let token = m.loss_preview(account).await.unwrap().token;
    assert!(m.start_drain(account, &revoked).await.is_err());
    assert!(m.declare_lost(account, token, &revoked).await.is_err());
    assert_eq!(lifecycle(&w, host, 0).await, Lifecycle::Active);
    assert!(w.pool().backends().get(account).is_some());
}

struct Revoked;

impl WriteFence for Revoked {
    fn check<'c>(
        &'c self,
        _: &'c mut sqlx::SqliteConnection,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), FenceRejected>> + Send + 'c>> {
        Box::pin(async { Err(FenceRejected::CredentialInvalid) })
    }
}

#[tokio::test]
async fn the_same_shard_on_two_hosts_counts_once_for_a_loss() {
    let mut w = World::new().await;
    let hosts = [w.host("a", 5).await, w.host("b", 5).await];
    for host in hosts {
        w.choose("/", host, Some(MirrorChoice::Include)).await;
    }
    w.open().await;
    let version = w.put("/big", &data(1_200_000, 1)).await;
    // Of stripe 0, `a` keeps shards 0, 1, and 2, and `b` keeps 0.
    w.sql_i64(&format!(
        "UPDATE shard_objects SET damage = 'missing' WHERE stripe = 0 \
         AND shard_index > CASE host_id WHEN {} THEN 2 ELSE 0 END RETURNING 1",
        hosts[0].get()
    ))
    .await;
    let holder = w
        .sql_i64(&format!(
            "SELECT account_id FROM shard_objects WHERE stripe = 0 AND shard_index = 2 \
             AND host_id = {}",
            hosts[0].get()
        ))
        .await;
    let seen = w
        .mirrors()
        .loss_preview(cloude_pool::hosts::AccountId::new(holder))
        .await;
    assert_eq!(seen.unwrap().impact.unreadable, [version]);
}
