//! Reclaiming the objects of deleted files and orphans (M6-6, ADR 0014
//! section 7).

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::path::PathBuf;
use std::time::Duration;

use cloude_pool::hosts::{Condition, HostId, ObjectName};
use cloude_pool::mirrors::MirrorError;
use cloude_pool::namespace::{Actor, MirrorChoice};
use cloude_pool::storage::pool::ReclaimReport;
use common::mirror::World;
use common::{data, metadata_path, p, raw_pool};

const HOUR: i64 = 3600 * 1000;
const DAY: i64 = 24 * HOUR;

fn now() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    since.as_millis() as i64
}

async fn world() -> (World, HostId) {
    let mut w = World::new().await;
    let host = w.host("a", 5).await;
    w.choose("/", host, Some(MirrorChoice::Include)).await;
    w.open().await;
    (w, host)
}

async fn reclaim(w: &World, at: i64) -> ReclaimReport {
    w.mirrors().reclaim(at).await.unwrap()
}

fn files(w: &World, i: usize) -> Vec<PathBuf> {
    let dir = w.roots.path().join(format!("a-{i}/objects"));
    let entries = std::fs::read_dir(dir).unwrap();
    entries.map(|e| e.unwrap().path()).collect()
}

async fn run(w: &World, sql: &str) {
    let raw = raw_pool(&metadata_path(w.t().dir.path())).await;
    sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(&raw)
        .await
        .unwrap();
    raw.close().await;
}

/// Gate: nothing goes before the grace period.
#[tokio::test]
async fn a_deleted_file_keeps_its_objects_for_the_grace_period() {
    let (w, host) = world().await;
    let kept = data(1_500_000, 1);
    w.put("/kept", &kept).await;
    let live = w.objects_on(host);
    w.t().ns.create_dir(&p("/d")).await.unwrap();
    w.put("/d/f", &data(1_000_000, 2)).await;
    w.put("/d/f", &data(1_500_000, 3)).await;
    let all = w.objects_on(host);
    w.t().ns.delete(&p("/d")).await.unwrap();
    let t = now();
    for at in [t, t + DAY, t + 7 * DAY - HOUR] {
        assert_eq!(reclaim(&w, at).await, ReclaimReport::default());
    }
    assert_eq!(w.objects_on(host), all);
    let done = reclaim(&w, t + 7 * DAY + 1000).await;
    assert_eq!(done.deleted as usize, all - live, "both versions");
    assert_eq!((done.pending, w.objects_on(host)), (0, live));
    assert_eq!(w.read("/kept").await, kept);
    let wrong = "SELECT COUNT(*) FROM account_capacity c WHERE objects_used <> \
        (SELECT COUNT(*) FROM shard_objects s WHERE s.account_id = c.account_id \
         AND s.state = 'stored')";
    assert_eq!(w.sql_i64(wrong).await, 0);
    assert_eq!(reclaim(&w, t + 30 * DAY).await, ReclaimReport::default());

    // The period is a setting.
    for bad in [0, 366] {
        let refused = w.mirrors().set_grace_days(bad).await;
        assert!(matches!(refused, Err(MirrorError::InvalidGraceDays)));
    }
    assert_eq!(w.mirrors().grace_days().await.unwrap(), 7);
    w.mirrors().set_grace_days(1).await.unwrap();
    w.t().ns.delete(&p("/kept")).await.unwrap();
    assert_eq!(reclaim(&w, now() + DAY - HOUR).await.deleted, 0);
    assert_eq!(reclaim(&w, now() + DAY + 1000).await.deleted as usize, live);
    assert_eq!(w.objects_on(host), 0);
}

/// Gate: nor while a reader holds it.
#[tokio::test]
async fn a_read_of_a_deleted_file_ends_before_its_objects_go() {
    let (w, host) = world().await;
    let bytes = data(9_000_000, 1);
    w.put("/f", &bytes).await;
    let all = w.objects_on(host);
    let pool = w.pool.clone().unwrap();
    let (mut sink, mut source) = tokio::io::duplex(1024);
    let read = tokio::spawn(async move {
        pool.read_path(&p("/f"), 0..9_000_000, &mut sink)
            .await
            .unwrap();
    });
    // Reading has begun, and waits for its reader.
    let mut got = vec![0; 1024];
    tokio::io::AsyncReadExt::read_exact(&mut source, &mut got)
        .await
        .unwrap();
    w.t().ns.delete(&p("/f")).await.unwrap();
    let late = now() + 8 * DAY;
    let waiting = reclaim(&w, late).await;
    assert_eq!((waiting.deleted, waiting.pending as usize), (0, all));
    assert_eq!(w.objects_on(host), all);
    tokio::io::AsyncReadExt::read_to_end(&mut source, &mut got)
        .await
        .unwrap();
    read.await.unwrap();
    assert!(got == bytes);
    // The next step starts over.
    reclaim(&w, late + HOUR).await;
    reclaim(&w, late + 2 * HOUR).await;
    assert_eq!(w.objects_on(host), 0);
}

/// Gate: a crash in the middle resumes.
#[tokio::test]
async fn a_stop_during_the_deletes_resumes_after_a_restart() {
    let (mut w, host) = world().await;
    for i in 0..4 {
        w.put(&format!("/{i}"), &data(3_000_000, i)).await;
    }
    w.put("/kept", &data(1000, 9)).await;
    for i in 0..4 {
        w.t().ns.delete(&p(&format!("/{i}"))).await.unwrap();
    }
    let late = now() + 8 * DAY;
    let mut stops = 0;
    for round in 0..50u64 {
        for a in w.accounts(host) {
            w.faults[a].set_latency(Duration::from_millis(20));
        }
        let limit = Duration::from_millis(30 + 5 * round);
        let ended = tokio::time::timeout(limit, w.mirrors().reclaim(late)).await;
        w.restart().await;
        if ended.is_ok() {
            break;
        }
        stops += 1;
    }
    assert!(stops > 1, "{stops}");
    while reclaim(&w, late).await.deleted > 0 {}
    let live = w.sql_i64("SELECT COUNT(*) FROM shard_objects WHERE state <> 'absent'");
    assert_eq!((live.await, w.objects_on(host)), (3, 3), "only /kept");
    assert_eq!(w.read("/kept").await, data(1000, 9));
}

/// Objects on an account that is out stay queued and hold up nothing.
#[tokio::test]
async fn objects_on_an_account_that_is_out_wait_for_it() {
    let (w, host) = world().await;
    for i in 0..3 {
        w.put(&format!("/{i}"), &data(1_500_000, i)).await;
        w.t().ns.delete(&p(&format!("/{i}"))).await.unwrap();
    }
    let out = w.accounts(host)[0];
    let theirs = files(&w, 0).len();
    let all = w.objects_on(host);
    w.faults[&out].set(Condition::Unavailable, None);
    let late = now() + 8 * DAY;
    let done = reclaim(&w, late).await;
    assert_eq!(
        (done.deleted as usize, done.pending as usize),
        (all - theirs, theirs)
    );
    assert_eq!(files(&w, 0).len(), theirs);
    let queued = "SELECT COUNT(*) FROM shard_objects WHERE retiring = 1 AND state = 'stored'";
    assert_eq!(
        w.sql_i64(queued).await as usize,
        theirs,
        "never taken for gone"
    );
    w.faults[&out].clear(Condition::Unavailable);
    reclaim(&w, late + HOUR).await;
    reclaim(&w, late + 2 * HOUR).await;
    assert_eq!(w.objects_on(host), 0);
}

/// Gate: only this pool's own objects go, only orphans, and only after
/// their own grace period.
#[tokio::test]
async fn only_owned_orphans_are_swept() {
    let (w, host) = world().await;
    let bytes = data(1_500_000, 1);
    w.put("/f", &bytes).await;
    let live = w.objects_on(host);
    let mine = files(&w, 0)[0]
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let dir = w.roots.path().join("a-0/objects");
    // Same pool, no row; another pool; not quite a name; someone's file.
    let orphan = mine.replace("-v1-", "-v999-");
    let pool_id = &mine[3..35];
    let unrelated = [
        orphan.replace(pool_id, &"ab".repeat(16)),
        format!("{orphan}.bak"),
        "holiday.jpg".to_owned(),
    ];
    assert_ne!(orphan, mine);
    for name in unrelated.iter().chain([&orphan]) {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
    // Each step searches one account.
    let t = now();
    let mut found = 0;
    for i in 0..5 {
        found += reclaim(&w, t + i).await.orphans_found;
    }
    assert_eq!(found, 1);
    assert_eq!(reclaim(&w, t + 7 * DAY - HOUR).await.orphans_deleted, 0);
    assert!(dir.join(&orphan).exists());

    // A partial listing proves nothing, and neither does an outage.
    let account = w.accounts(host)[0];
    w.faults[&account].set(Condition::Unavailable, None);
    let away = reclaim(&w, t + 7 * DAY + HOUR - 1).await;
    assert_eq!(away.orphans_deleted, 0);
    let recorded = "SELECT COUNT(*) FROM orphan_objects";
    assert_eq!(w.sql_i64(recorded).await, 1, "tried again later");
    w.faults[&account].clear(Condition::Unavailable);
    w.faults[&account].hide(&ObjectName::new(mine.clone()).unwrap());
    let mut deleted = 0;
    for i in 0..10 {
        deleted += reclaim(&w, t + 7 * DAY + HOUR + i).await.orphans_deleted;
    }
    assert_eq!(deleted, 1);
    w.faults[&account].unhide(&ObjectName::new(mine).unwrap());
    assert!(!dir.join(&orphan).exists());
    for name in &unrelated {
        assert!(dir.join(name).exists(), "{name}");
        std::fs::remove_file(dir.join(name)).unwrap();
    }
    assert_eq!(w.objects_on(host), live);
    assert_eq!(w.sql_i64("SELECT COUNT(*) FROM orphan_objects").await, 0);
    assert_eq!(w.read("/f").await, bytes);
}

/// An object that a row names again is no orphan, however long ago it was
/// found.
#[tokio::test]
async fn an_orphan_that_got_a_row_is_kept() {
    let (w, host) = world().await;
    w.put("/f", &data(1_500_000, 1)).await;
    let live = w.objects_on(host);
    run(
        &w,
        "INSERT INTO orphan_objects SELECT account_id, object_name, 0 FROM shard_objects",
    )
    .await;
    assert_eq!(reclaim(&w, now()).await.orphans_deleted, 0);
    assert_eq!(w.objects_on(host), live);
    assert_eq!(w.sql_i64("SELECT COUNT(*) FROM orphan_objects").await, 0);
}

/// Gate: after a restore nothing is deleted without the owner's word.
#[tokio::test]
async fn a_restore_holds_every_deletion_until_the_owner_allows_it() {
    let (mut w, host) = world().await;
    w.put("/f", &data(1_500_000, 1)).await;
    w.t().ns.delete(&p("/f")).await.unwrap();
    // A write that was running when the backup was made.
    let bytes = data(100_000, 2);
    w.pool()
        .write(&[host], bytes.len() as u64, &mut &bytes[..])
        .await
        .unwrap();
    let all = w.objects_on(host);
    run(
        &w,
        "INSERT INTO restores (restored_at_ms, checkpoint_seq, highest_seen_seq) VALUES (1, 1, 1)",
    )
    .await;
    w.restart().await;
    assert!(w.mirrors().reclamation_held().await.unwrap());
    let orphan = {
        let mut all = files(&w, 0).into_iter();
        let one = all.find(|f| f.to_str().unwrap().contains("-v1-")).unwrap();
        let name = one
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .replace("-v1-", "-v99-");
        one.with_file_name(name)
    };
    std::fs::write(&orphan, b"x").unwrap();
    let late = now() + 100 * DAY;
    for i in 0..6 {
        let held = reclaim(&w, late + i * DAY).await;
        assert!(held.held);
        assert_eq!(
            held,
            ReclaimReport {
                held: true,
                ..Default::default()
            }
        );
    }
    let left = w.pool().cleanup_abandoned().await.unwrap();
    assert_eq!((left.removed, left.remaining), (0, 3));
    assert_eq!(w.objects_on(host), all + 1);
    assert_eq!(w.sql_i64("SELECT COUNT(*) FROM orphan_objects").await, 0);

    w.mirrors()
        .allow_reclamation(&Actor::system())
        .await
        .unwrap();
    assert!(!w.mirrors().reclamation_held().await.unwrap());
    assert_eq!(w.pool().cleanup_abandoned().await.unwrap().removed, 3);
    let first = reclaim(&w, late + 10 * DAY).await;
    assert!(first.deleted > 0 && first.orphans_deleted == 0, "{first:?}");
    assert!(orphan.exists(), "its grace starts now");
    // The next restore holds it again.
    run(
        &w,
        "INSERT INTO restores (restored_at_ms, checkpoint_seq, highest_seen_seq) VALUES (2, 1, 1)",
    )
    .await;
    assert!(w.mirrors().reclamation_held().await.unwrap());
}

/// Deletes that a drain or a returned account left behind are finished; the
/// shards of a live file are never touched.
#[tokio::test]
async fn unfinished_deletes_are_completed_and_live_shards_stay() {
    let mut w = World::new().await;
    let host = w.host("a", 6).await;
    w.choose("/", host, Some(MirrorChoice::Include)).await;
    w.open().await;
    let bytes = data(3_000_000, 1);
    let version = w.put("/f", &bytes).await;
    let from = w.accounts(host)[0];
    let system = Actor::system();
    w.mirrors().start_drain(from, &system).await.unwrap();
    w.faults[&from].set(Condition::Unavailable, None);
    w.mirrors().step(now()).await.unwrap();
    let old = files(&w, 0).len();
    assert!(old > 0);
    // Ended before the old objects could be deleted.
    w.mirrors().stop_drain(from, &system).await.unwrap();
    w.faults[&from].clear(Condition::Unavailable);
    w.mirrors().step(now()).await.unwrap();
    assert_eq!(files(&w, 0).len(), old);
    assert_eq!(reclaim(&w, now()).await.deleted as usize, old);
    assert_eq!(files(&w, 0).len(), 0);
    assert!(w.complete_on(version, host).await);
    assert_eq!(w.read("/f").await, bytes);
    // The database refuses to retire a live file's shard without a job.
    let raw = raw_pool(&metadata_path(w.t().dir.path())).await;
    let refused = sqlx::query("UPDATE shard_objects SET retiring = 1 WHERE state = 'stored'")
        .execute(&raw)
        .await;
    assert!(refused.is_err());
    raw.close().await;
}

/// A copy stopped by a crash whose job never runs again, because the host is
/// no target any more, leaves neither objects nor reserved space behind.
#[tokio::test]
async fn an_upload_no_job_goes_on_with_is_cleaned_up() {
    let mut w = World::new().await;
    let a = w.host("a", 5).await;
    let b = w.host("b", 5).await;
    w.choose("/", a, Some(MirrorChoice::Include)).await;
    w.open().await;
    let bytes = data(4_000_000, 1);
    w.put("/f", &bytes).await;
    w.choose("/", b, Some(MirrorChoice::Include)).await;
    for account in w.accounts(b) {
        w.faults[account].set_latency(Duration::from_millis(100));
    }
    let started = async {
        while w.objects_on(b) < 5 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        biased;
        () = started => {}
        report = w.mirrors().step(now()) => panic!("still running: {report:?}"),
    }
    w.restart().await;
    let planned = "SELECT COUNT(*) FROM shard_objects WHERE state = 'planned'";
    let reserved = "SELECT COUNT(*) FROM capacity_reservations";
    assert!(w.sql_i64(planned).await > 0 && w.sql_i64(reserved).await > 0);
    // Its job is still to come, and does this itself.
    assert_eq!(reclaim(&w, now()).await.deleted, 0);

    w.choose("/", b, None).await;
    assert_eq!(w.mirrors().step(now()).await.unwrap().obsolete, 1);
    let out = w.accounts(b)[0];
    w.faults[&out].set(Condition::Unavailable, None);
    reclaim(&w, now()).await;
    let elsewhere = format!("{planned} AND account_id <> {}", out.get());
    assert_eq!(w.sql_i64(&elsewhere).await, 0);
    w.faults[&out].clear(Condition::Unavailable);
    // Each step goes on after the last copy, then starts over.
    reclaim(&w, now()).await;
    reclaim(&w, now()).await;
    let left = (w.sql_i64(planned).await, w.sql_i64(reserved).await);
    assert_eq!(left, (0, 0));
    let stored = format!(
        "SELECT COUNT(*) FROM shard_objects WHERE host_id = {} AND state = 'stored'",
        b.get()
    );
    assert_eq!(w.objects_on(b) as i64, w.sql_i64(&stored).await);
    assert_eq!(w.read("/f").await, bytes);
}
