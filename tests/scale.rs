//! How long the operations that walk the whole metadata take at the size to
//! design for (M7-3, issue #41): 100,000 files and 1 TB, on three hosts of 5,
//! 8, and 13 accounts. The shards exist only on record. While each runs,
//! another task keeps making small changes; the longest one shows how long
//! uploads and mounts would wait. Release builds only mean something:
//! `cargo test --release --test scale -- --ignored --nocapture`

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cloude_pool::hosts::HostId;
use cloude_pool::mirrors::MirrorChange;
use cloude_pool::namespace::{Actor, FileVersionId, MirrorChoice, MoveMode};
use cloude_pool::storage::format::{KeyId, PoolId, Profile, VersionIdentity, VersionSalt};
use common::mirror::World;
use common::{metadata_path, p, raw_pool};

const DIRS: i64 = 1000;
const GB: u64 = 1_000_000_000;

fn now() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    since.as_millis() as i64
}

/// 90 of 100 files are small, one is 100 GB, and the others fill up 1 TB.
fn size_of(i: u64, files: u64) -> u64 {
    if i == 5 {
        100 * GB
    } else if i % 10 == 5 {
        1 + 9 * files * 1_000_000 / (files / 10)
    } else {
        1000 + (i * 7919) % 500_000
    }
}

/// `files` files, spread over [`DIRS`] folders in 10 parents, complete on
/// every host. Returns the bytes and the shards on record.
async fn fill(w: &World, files: u64) -> (u64, u64) {
    let raw = raw_pool(&metadata_path(w.t().dir.path())).await;
    let pool_id: Vec<u8> = sqlx::query_scalar("SELECT pool_id FROM pool_identity")
        .fetch_one(&raw)
        .await
        .unwrap();
    let pool_id = PoolId::from_bytes(pool_id.try_into().unwrap());
    let mut tx = raw.begin().await.unwrap();
    // Checked and indexed at the end, row by row takes minutes.
    let aside: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL \
         AND (type = 'trigger' OR (type = 'index' AND tbl_name = 'shard_objects'))",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    for (kind, name, _) in &aside {
        let drop = sqlx::AssertSqlSafe(format!("DROP {kind} {name}"));
        sqlx::query(drop).execute(&mut *tx).await.unwrap();
    }
    let mut dirs = Vec::new();
    for d in 0..DIRS + 10 {
        let parent = if d < 10 { 1 } else { dirs[d as usize % 10] };
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO nodes (parent_id, name, name_key, kind, created_at_ms, modified_at_ms) \
             VALUES (?1, ?2, ?2, 'directory', 0, 0) RETURNING id",
        )
        .bind(parent)
        .bind(format!("d{d}"))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        dirs.push(id);
    }
    let (mut bytes, mut shards) = (0, 0);
    for i in 0..files {
        let size = size_of(i, files);
        let version: i64 = sqlx::query_scalar(
            "INSERT INTO file_versions (state, size_bytes, created_at_ms) \
             VALUES ('staged', ?, 0) RETURNING id",
        )
        .bind(size as i64)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let profile = Profile::for_plaintext_len(size).unwrap();
        let salt = [i as u8; 32];
        let identity = VersionIdentity::new(
            pool_id,
            KeyId::new(1),
            version as u64,
            VersionSalt::from_bytes(salt),
            size,
            profile,
            profile.default_frames_per_stripe(),
        )
        .unwrap();
        sqlx::query("INSERT INTO version_content VALUES (?, 1, ?, ?, ?, ?, ?)")
            .bind(version)
            .bind(salt.as_slice())
            .bind(i64::from(profile.data_shards()))
            .bind(i64::from(profile.parity_shards()))
            .bind(i64::from(identity.frames_per_stripe()))
            .bind(identity.stripe_count() as i64)
            .execute(&mut *tx)
            .await
            .unwrap();
        let width = u64::from(profile.data_shards() + profile.parity_shards());
        let mut rows = Vec::new();
        for (host, _, accounts) in &w.hosts {
            for stripe in 0..identity.stripe_count() {
                let len = identity.object_len(stripe).unwrap();
                for index in 0..width {
                    let at = (i + stripe * width + index) as usize % accounts.len();
                    let (host, account) = (host.get(), accounts[at].get());
                    rows.push(format!("[{host},{stripe},{index},{account},{len}]"));
                }
            }
        }
        shards += rows.len() as u64;
        sqlx::query(
            "INSERT INTO shard_objects (version_id, host_id, stripe, shard_index, account_id, \
             object_name, object_len, state, mac) \
             SELECT ?1, value ->> 0, value ->> 1, value ->> 2, value ->> 3, \
             ?2 || (value ->> 1) || '-i' || (value ->> 2), value ->> 4, 'stored', zeroblob(32) \
             FROM json_each(?3)",
        )
        .bind(version)
        .bind(format!("cp-{}-v{version}-00000000-s", pool_id.to_hex()))
        .bind(format!("[{}]", rows.join(",")))
        .execute(&mut *tx)
        .await
        .unwrap();
        let node: i64 = sqlx::query_scalar(
            "INSERT INTO nodes (parent_id, name, name_key, kind, current_version_id, \
             created_at_ms, modified_at_ms) VALUES (?1, ?2, ?2, 'file', ?3, 0, 0) RETURNING id",
        )
        .bind(dirs[10 + i as usize % DIRS as usize])
        .bind(format!("f{i}"))
        .bind(version)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE file_versions SET state = 'committed', node_id = ?, committed_at_ms = 0 \
             WHERE id = ?",
        )
        .bind(node)
        .bind(version)
        .execute(&mut *tx)
        .await
        .unwrap();
        bytes += size;
    }
    sqlx::query(
        "UPDATE account_capacity SET bytes_limit = 1000000000000000, objects_limit = 100000000, \
         bytes_used = (SELECT COALESCE(SUM(object_len), 0) FROM shard_objects s \
                       WHERE s.account_id = account_capacity.account_id), \
         objects_used = (SELECT COUNT(*) FROM shard_objects s \
                         WHERE s.account_id = account_capacity.account_id)",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    for (_, _, sql) in aside {
        let again = sqlx::AssertSqlSafe(sql);
        sqlx::query(again).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    raw.close().await;
    (bytes, shards)
}

/// Runs `work` beside small changes, and prints how long it took and how
/// long the slowest of them waited.
async fn timed<T>(w: &World, what: &str, work: impl Future<Output = T>) -> (T, Duration) {
    let (done, slowest) = (AtomicBool::new(false), AtomicU64::new(0));
    let changes = async {
        let (a, b) = (p("/other-a"), p("/other-b"));
        let _ = w.t().ns.create_dir(&a).await;
        let mut there = true;
        while !done.load(Ordering::Relaxed) || !there {
            let (from, to) = if there { (&a, &b) } else { (&b, &a) };
            let start = Instant::now();
            let moved = w.t().ns.move_node(from, to, MoveMode::NoReplace);
            match moved.await {
                Ok(_) => there = !there,
                Err(e) => println!("  a small change failed: {e}"),
            }
            slowest.fetch_max(start.elapsed().as_millis() as u64, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let main = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let start = Instant::now();
        let out = work.await;
        let took = start.elapsed();
        done.store(true, Ordering::Relaxed);
        (out, took)
    };
    let ((out, took), ()) = tokio::join!(main, changes);
    println!(
        "{what:<52} {:>8.0} ms, others waited at most {:>6} ms",
        took.as_secs_f64() * 1000.0,
        slowest.load(Ordering::Relaxed)
    );
    (out, took)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement; use a release build"]
async fn whole_pool_operations_at_the_designed_size() {
    let files: u64 = std::env::var("CLOUDE_POOL_SCALE").map_or(100_000, |n| n.parse().unwrap());
    let mut w = World::new().await;
    let mut hosts: Vec<HostId> = Vec::new();
    for (label, accounts) in [("a", 5), ("b", 8), ("c", 13)] {
        let host = w.host(label, accounts).await;
        w.choose("/", host, Some(MirrorChoice::Include)).await;
        hosts.push(host);
    }
    w.open().await;
    let start = Instant::now();
    let (bytes, shards) = fill(&w, files).await;
    let db = std::fs::metadata(metadata_path(w.t().dir.path())).unwrap();
    println!(
        "{files} files, {} GB, {shards} shards; metadata {} MB, filled in {:.0?}",
        bytes / GB,
        db.len() / 1_000_000,
        start.elapsed()
    );
    let start = Instant::now();
    w.restart().await;
    println!("restart: {:.0?}", start.elapsed());

    let system = Actor::system();
    let m = w.mirrors.clone().unwrap();
    let (t0, hour) = (now(), 3_600_000);
    let (idle, _) = timed(&w, "worker pass with nothing to do", m.step(t0)).await;
    assert!(idle.unwrap().is_empty());
    timed(&w, "reclaim step with nothing to do", m.reclaim(t0))
        .await
        .0
        .unwrap();
    timed(&w, "incident update", m.update_incidents(t0))
        .await
        .0
        .unwrap();

    let list = async {
        let page = w.t().ns.list_dir(&p("/d0/d10"), None, 100).await.unwrap();
        for node in &page.entries {
            let version = node.current_version.unwrap();
            w.pool().host_copies(version).await.unwrap();
        }
        page.entries.len()
    };
    let (n, _) = timed(&w, "folder page of 100 files with copies", list).await;
    assert_eq!(n as u64, (files / DIRS as u64).min(100));
    let large = FileVersionId::new(6);
    let placement = timed(&w, "placement of a 100 GB file", w.pool().placement(large))
        .await
        .0;
    println!("  {} stripes", placement.unwrap().unwrap().stripes);
    let mut sink = Vec::new();
    let node = w.t().ns.file_version(large).await.unwrap();
    let at = node.size_bytes / 2;
    let read = w.pool().read(large, at..at + 1, &mut sink);
    timed(&w, "finding one byte in the middle of it", read)
        .await
        .0
        .unwrap_err();
    timed(&w, "status page: job counts", m.job_counts())
        .await
        .0
        .unwrap();
    timed(&w, "folder totals of the root", m.below(&p("/")))
        .await
        .0
        .unwrap();

    let change = |choice| MirrorChange {
        choice: Some(choice),
        replace_below: false,
    };
    let root = p("/d0");
    let out = change(MirrorChoice::Exclude);
    let seen = timed(
        &w,
        "preview: remove a host from 10,000 files",
        m.preview(&root, hosts[2], out),
    );
    let seen = seen.await.0.unwrap();
    println!("  {} versions, {} objects", seen.versions, seen.objects);
    let done = m.confirm(&root, hosts[2], out, seen.token, &system);
    timed(&w, "confirm it", done).await.0.unwrap();
    let back = change(MirrorChoice::Include);
    let seen = m.preview(&root, hosts[2], back).await.unwrap();
    m.confirm(&root, hosts[2], back, seen.token, &system)
        .await
        .unwrap();
    let all = p("/");
    let seen = timed(
        &w,
        "preview: remove a host from every file",
        m.preview(&all, hosts[2], out),
    );
    let seen = seen.await.0.unwrap();
    let done = m.confirm(&all, hosts[2], out, seen.token, &system);
    timed(&w, "confirm it", done).await.0.unwrap();
    let seen = m.preview(&all, hosts[2], back).await.unwrap();
    let done = m.confirm(&all, hosts[2], back, seen.token, &system);
    timed(&w, "take it back", done).await.0.unwrap();
    timed(
        &w,
        "worker pass that cancels those jobs",
        m.reconcile(t0 + hour),
    )
    .await
    .0
    .unwrap();

    let account = w.accounts(hosts[2])[0];
    timed(
        &w,
        "preview: drain one of 13 accounts",
        m.drain_preview(account),
    )
    .await
    .0
    .unwrap();
    timed(&w, "start the drain", m.start_drain(account, &system))
        .await
        .0
        .unwrap();
    timed(
        &w,
        "worker pass that queues its moves",
        m.reconcile(t0 + 2 * hour),
    )
    .await
    .0
    .unwrap();
    timed(&w, "progress of the drain", m.leaving(account))
        .await
        .0
        .unwrap();
    m.stop_drain(account, &system).await.unwrap();
    let seen = timed(
        &w,
        "preview: lose one of 13 accounts",
        m.loss_preview(account),
    )
    .await
    .0;
    let lost = m.declare_lost(account, seen.unwrap().token, &system);
    timed(&w, "declare it lost", lost).await.0.unwrap();

    timed(
        &w,
        "delete a folder of 10,000 files",
        w.t().ns.delete(&p("/d1")),
    )
    .await
    .0
    .unwrap();
    // Last: it finds that the objects do not exist.
    timed(&w, "verification step (objects are not there)", m.scrub(t0))
        .await
        .0
        .unwrap();
    let start = Instant::now();
    w.closed.push(account);
    w.restart().await;
    println!("restart: {:.0?}", start.elapsed());
}
