//! Owner actions on mirrors (M5-3, ADR 0013 section 4): start mirroring,
//! repair a copy, remove a host. A removal keeps two other complete
//! mirrors of every version, whatever races with it.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::time::Duration;

use cloude_pool::hosts::{Condition, HostId};
use cloude_pool::metadata::{FenceRejected, WriteFence};
use cloude_pool::mirrors::{
    Accepted, JobKind, JobState, MirrorChange, MirrorError, MirrorPreview, RETRY_AFTER_MS,
};
use cloude_pool::namespace::{
    Actor, CommitPrecondition, FileVersionId, MirrorChoice, NamespaceError,
};
use common::mirror::{MIB, World};
use common::{data, p, raw_pool};
use tokio::io::AsyncReadExt;

const NOW: i64 = 1_800_000_000_000;

/// `labels.len()` hosts of five accounts, all root targets.
const INHERIT: MirrorChange = change(None);
const INCLUDE: MirrorChange = change(Some(MirrorChoice::Include));
const EXCLUDE: MirrorChange = change(Some(MirrorChoice::Exclude));

const fn change(choice: Option<MirrorChoice>) -> MirrorChange {
    MirrorChange {
        choice,
        replace_below: false,
    }
}

async fn hosts(labels: &[&str]) -> (World, Vec<HostId>) {
    let mut w = World::new().await;
    let mut ids = Vec::new();
    for label in labels {
        let host = w.host(label, 5).await;
        w.choose("/", host, Some(MirrorChoice::Include)).await;
        ids.push(host);
    }
    w.open().await;
    (w, ids)
}

async fn preview(w: &World, path: &str, host: HostId, change: MirrorChange) -> MirrorPreview {
    w.mirrors().preview(&p(path), host, change).await.unwrap()
}

async fn confirm(w: &World, path: &str, seen: &MirrorPreview) -> Result<Accepted, MirrorError> {
    w.mirrors()
        .confirm(
            &p(path),
            seen.host,
            seen.change,
            seen.token,
            &Actor::system(),
        )
        .await
}

async fn remove(w: &World, path: &str, host: HostId) -> Result<Accepted, MirrorError> {
    let seen = preview(w, path, host, EXCLUDE).await;
    confirm(w, path, &seen).await
}

async fn live_rows(w: &World, version: FileVersionId, host: HostId) -> i64 {
    w.sql_i64(&format!(
        "SELECT COUNT(*) FROM shard_objects WHERE version_id = {} AND host_id = {} \
         AND state <> 'absent'",
        version.get(),
        host.get()
    ))
    .await
}

/// Observed usage of every account equals its stored rows, and nothing is
/// reserved.
async fn assert_accounted(w: &World) {
    assert_eq!(
        w.sql_i64(
            "SELECT COUNT(*) FROM account_capacity c WHERE bytes_used <> \
             (SELECT COALESCE(SUM(object_len), 0) FROM shard_objects s \
              WHERE s.account_id = c.account_id AND state = 'stored')"
        )
        .await,
        0
    );
    assert_eq!(
        w.sql_i64("SELECT COUNT(*) FROM capacity_reservations")
            .await,
        0
    );
}

/// Files of `host`'s stored objects of `version`, by stripe and index.
async fn object_files(w: &World, version: FileVersionId, host: HostId) -> Vec<std::path::PathBuf> {
    let raw = raw_pool(&common::metadata_path(w.t().dir.path())).await;
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT account_id, object_name FROM shard_objects WHERE version_id = ? \
         AND host_id = ? AND state = 'stored' ORDER BY stripe, shard_index",
    )
    .bind(version.get())
    .bind(host.get())
    .fetch_all(&raw)
    .await
    .unwrap();
    raw.close().await;
    let label = &w.hosts.iter().find(|(h, _, _)| *h == host).unwrap().1;
    rows.into_iter()
        .map(|(account, name)| {
            let at = w
                .accounts(host)
                .iter()
                .position(|a| a.get() == account)
                .unwrap();
            w.roots.path().join(format!("{label}-{at}/objects/{name}"))
        })
        .collect()
}

#[tokio::test]
async fn starting_previews_the_backfill_and_keeps_exceptions() {
    let mut w = World::new().await;
    let a = w.host("A", 5).await;
    let b = w.host("B", 5).await;
    w.choose("/", a, Some(MirrorChoice::Include)).await;
    w.open().await;
    w.t().ns.create_dir(&p("/d")).await.unwrap();
    let old = w.put("/d/f", &data(MIB, 1)).await;
    let new = w.put("/d/f", &data(1000, 2)).await;
    let kept_out = w.put("/d/x", &data(1000, 3)).await;
    let outside = w.put("/g", &data(1000, 4)).await;
    w.choose("/d/x", b, Some(MirrorChoice::Exclude)).await;

    let seen = preview(&w, "/d", b, INCLUDE).await;
    assert_eq!((seen.versions, seen.exceptions), (2, 1));
    assert_eq!((seen.accounts_needed, seen.accounts_usable), (5, 5));
    assert!(seen.free_bytes > seen.object_bytes && seen.object_bytes > MIB);
    assert_eq!(seen.targets, [a, b].into());
    // Previewing changes nothing.
    assert!(w.mirrors().step(NOW).await.unwrap().is_empty());

    // A policy change in between: preview again.
    w.choose("/g", b, Some(MirrorChoice::Exclude)).await;
    assert!(matches!(
        confirm(&w, "/d", &seen).await,
        Err(MirrorError::PreviewChanged)
    ));
    let seen = preview(&w, "/d", b, INCLUDE).await;
    let accepted = confirm(&w, "/d", &seen).await.unwrap();
    assert_eq!(accepted.generation, seen.generation + 1);
    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 2);
    assert!(w.complete_on(old, b).await && w.complete_on(new, b).await);
    assert_eq!(live_rows(&w, kept_out, b).await, 0);
    assert_eq!(live_rows(&w, outside, b).await, 0);
    assert_eq!(
        w.sql_i64(&format!(
            "SELECT SUM(object_len) FROM shard_objects WHERE host_id = {}",
            b.get()
        ))
        .await as u64,
        seen.object_bytes
    );
    assert_accounted(&w).await;
}

#[tokio::test]
async fn a_partial_copy_gains_only_the_shards_it_lacks() {
    let (w, ids) = hosts(&["A", "B"]).await;
    let b = ids[1];
    // One put to B fails for good while the file is written.
    w.faults[&w.accounts(b)[0]].set(Condition::QuotaFull, None);
    let version = w.put("/f", &data(MIB, 1)).await;
    let before = live_rows(&w, version, b).await;
    assert!(before > 0 && !w.complete_on(version, b).await);
    w.faults[&w.accounts(b)[0]].clear(Condition::QuotaFull);

    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 1);
    assert!(w.complete_on(version, b).await);
    // The write's shards stayed; the job added the rest.
    let from_write = format!(
        "SELECT COUNT(*) FROM shard_objects WHERE host_id = {} AND state = 'stored' \
         AND attempt = 0",
        b.get()
    );
    assert_eq!(w.sql_i64(&from_write).await, before);
    assert_eq!(w.objects_on(b) as i64, live_rows(&w, version, b).await);
    assert_accounted(&w).await;
}

#[tokio::test]
async fn a_repair_replaces_only_missing_and_invalid_shards() {
    let (w, ids) = hosts(&["A", "B"]).await;
    let (a, b) = (ids[0], ids[1]);
    let content = data(MIB, 1);
    let version = w.put("/f", &content).await;
    let files = object_files(&w, version, b).await;
    std::fs::remove_file(&files[0]).unwrap();
    let mut bytes = std::fs::read(&files[7]).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    std::fs::write(&files[7], &bytes).unwrap();
    // On record the copy is complete: no scan finds the damage.
    assert!(w.mirrors().step(NOW).await.unwrap().is_empty());

    let asked = w.mirrors().repair(&p("/"), b, &Actor::system()).await;
    assert_eq!(asked.unwrap(), 1);
    // Asking again finds the same job.
    let again = w.mirrors().repair(&p("/f"), b, &Actor::system()).await;
    assert_eq!(again.unwrap(), 1);
    assert_eq!(w.mirrors().jobs(10).await.unwrap().len(), 1);
    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 1);
    assert_eq!(
        w.sql_i64("SELECT COUNT(*) FROM shard_objects WHERE attempt > 0")
            .await,
        2
    );
    assert!(w.complete_on(version, b).await);
    w.set_down(a, true);
    assert_eq!(w.read("/f").await, content);
    w.set_down(a, false);
    assert_eq!(object_files(&w, version, b).await.len(), files.len());
    for (mine, other) in object_files(&w, version, b)
        .await
        .iter()
        .zip(object_files(&w, version, a).await)
    {
        assert_eq!(std::fs::read(mine).unwrap(), std::fs::read(other).unwrap());
    }
    assert_accounted(&w).await;
}

#[tokio::test]
async fn a_repair_takes_an_outage_for_neither_loss_nor_damage() {
    let (w, ids) = hosts(&["A", "B"]).await;
    let (a, b) = (ids[0], ids[1]);
    let version = w.put("/f", &data(1000, 1)).await;
    let rows = live_rows(&w, version, b).await;
    w.set_down(b, true);
    w.mirrors()
        .repair(&p("/f"), b, &Actor::system())
        .await
        .unwrap();
    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 1);
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    assert!(job.detail.contains("could not be checked"), "{job:?}");
    assert_eq!(live_rows(&w, version, b).await, rows);
    w.set_down(b, false);
    assert!(w.complete_on(version, b).await);

    // An invalid shard that cannot be rebuilt now is kept.
    let file = object_files(&w, version, b).await.remove(0);
    std::fs::write(&file, vec![0; std::fs::read(&file).unwrap().len()]).unwrap();
    for other in object_files(&w, version, b).await.iter().skip(1) {
        std::fs::remove_file(other).unwrap();
    }
    w.set_down(a, true);
    w.mirrors()
        .repair(&p("/f"), b, &Actor::system())
        .await
        .unwrap();
    let report = w.mirrors().step(NOW + RETRY_AFTER_MS).await.unwrap();
    assert_eq!(report.blocked, 1);
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    assert!(job.detail.contains("cannot be rebuilt now"), "{job:?}");
    assert!(file.exists());
    w.set_down(a, false);
    let later = NOW + 2 * RETRY_AFTER_MS;
    assert_eq!(w.mirrors().step(later).await.unwrap().done, 1);
    assert!(w.complete_on(version, b).await);
}

#[tokio::test]
async fn removing_a_host_deletes_its_copies_and_nothing_brings_them_back() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let a = ids[0];
    w.t().ns.create_dir(&p("/d")).await.unwrap();
    let old = w.put("/d/f", &data(MIB, 1)).await;
    let content = data(2000, 2);
    let new = w.put("/d/f", &content).await;
    let exception = w.put("/d/keep", &data(1000, 3)).await;
    let outside = w.put("/g", &data(1000, 4)).await;
    w.choose("/d/keep", a, Some(MirrorChoice::Include)).await;

    let seen = preview(&w, "/d", a, EXCLUDE).await;
    // The overwritten version is retained, so it is in scope too.
    assert_eq!((seen.versions, seen.exceptions), (2, 1));
    assert_eq!((seen.unsafe_versions, seen.min_complete_mirrors), (0, 2));
    let accepted = confirm(&w, "/d", &seen).await.unwrap();
    assert_eq!(accepted.jobs, 2);
    assert_eq!(live_rows(&w, new, a).await, 3, "accepted, not yet deleted");
    let report = w.mirrors().step(NOW).await.unwrap();
    assert_eq!((report.done, report.queued), (2, 0), "{report:?}");

    assert_eq!(live_rows(&w, old, a).await, 0);
    assert_eq!(live_rows(&w, new, a).await, 0);
    assert!(w.complete_on(exception, a).await && w.complete_on(outside, a).await);
    assert_eq!(w.objects_on(a), 6, "the two files that stay");
    assert_eq!(w.read("/d/f").await, content);
    assert_accounted(&w).await;
    assert!(w.mirrors().step(NOW + 1).await.unwrap().is_empty());

    // New versions and children follow the exclusion.
    let later = w.put("/d/f", &data(1000, 5)).await;
    assert_eq!(live_rows(&w, later, a).await, 0);

    // Starting again is the owner's decision, and copies anew.
    let seen = preview(&w, "/d", a, INHERIT).await;
    confirm(&w, "/d", &seen).await.unwrap();
    assert_eq!(w.mirrors().step(NOW + 2).await.unwrap().done, 3);
    assert!(w.complete_on(new, a).await);
    let own = w.t().ns.mirror_choices(&p("/d")).await.unwrap();
    assert!(own.is_empty(), "it inherits again: {own:?}");
    assert_accounted(&w).await;
}

#[tokio::test]
async fn removing_a_needed_mirror_is_refused_and_changes_nothing() {
    let (w, ids) = hosts(&["A", "B"]).await;
    let version = w.put("/f", &data(1000, 1)).await;
    let seen = preview(&w, "/f", ids[0], EXCLUDE).await;
    assert_eq!(seen.unsafe_versions, 1);
    assert_eq!(seen.first_unsafe, [(version, 1)]);
    assert!(matches!(
        confirm(&w, "/f", &seen).await,
        Err(MirrorError::TooFewMirrors {
            versions: 1,
            floor: 2
        })
    ));
    assert_eq!(w.t().ns.mirror_generation().await.unwrap(), seen.generation);
    assert!(w.mirrors().step(NOW).await.unwrap().is_empty());
    assert!(w.complete_on(version, ids[0]).await);

    // An entry without files still needs somewhere to write.
    let mut w = World::new().await;
    let only = w.host("A", 5).await;
    w.choose("/", only, Some(MirrorChoice::Include)).await;
    w.open().await;
    assert!(matches!(
        remove(&w, "/", only).await,
        Err(MirrorError::Namespace(NamespaceError::NoMirrorTarget(_)))
    ));
}

#[tokio::test]
async fn a_partial_or_retiring_or_untrusted_copy_is_no_surviving_mirror() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let (a, b) = (ids[0], ids[1]);
    let version = w.put("/f", &data(1000, 1)).await;
    let keeps = async || {
        let seen = preview(&w, "/f", a, EXCLUDE).await;
        2 - seen.first_unsafe.first().map_or(0, |(_, n)| 2 - n)
    };
    assert_eq!(keeps().await, 2);
    // B is to be repaired: until that is done it is not relied on.
    w.mirrors()
        .repair(&p("/f"), b, &Actor::system())
        .await
        .unwrap();
    assert_eq!(keeps().await, 1);
    w.mirrors().step(NOW).await.unwrap();
    assert_eq!(keeps().await, 2);

    let raw = raw_pool(&common::metadata_path(w.t().dir.path())).await;
    let run = async |sql: String| {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&raw)
            .await
            .map(|_| ())
    };
    let account = w
        .sql_i64(&format!(
            "SELECT MIN(account_id) FROM shard_objects WHERE version_id = {} AND host_id = {}",
            version.get(),
            b.get()
        ))
        .await;
    let lifecycle =
        |state: &str| format!("UPDATE accounts SET lifecycle = '{state}' WHERE id = {account}");
    run(lifecycle("disabled")).await.unwrap();
    assert_eq!(
        keeps().await,
        1,
        "one of B's shards is on a disabled account"
    );
    run(lifecycle("active")).await.unwrap();

    // The mark needs a running repair or removal, and never goes back.
    let mark = |to: i64| {
        format!(
            "UPDATE shard_objects SET retiring = {to} WHERE host_id = {} AND shard_index = 0",
            b.get()
        )
    };
    assert!(run(mark(1)).await.is_err());
    let job = |kind: &str| {
        format!("UPDATE mirror_jobs SET state = 'running', kind = '{kind}', attempt = 9")
    };
    run(job("copy")).await.unwrap();
    assert!(run(mark(1)).await.is_err(), "a copy retires nothing");
    run(job("remove")).await.unwrap();
    run(mark(1)).await.unwrap();
    assert!(run(mark(0)).await.is_err());
    // A removal adds no shards.
    let insert = format!(
        "INSERT INTO shard_objects (version_id, host_id, stripe, shard_index, account_id, \
         object_name, object_len, state, attempt) VALUES ({}, {}, 1, 0, {account}, 'x', 10, \
         'planned', 9)",
        version.get(),
        b.get()
    );
    assert!(run(insert.clone()).await.is_err());
    // What is being retired is not there to repair the copy from.
    let seen = w.mirrors().repair_preview(&p("/f"), b).await.unwrap();
    assert_eq!(seen.missing_objects, 1);
    run(job("copy")).await.unwrap();
    run(insert).await.unwrap();
    raw.close().await;
    assert_eq!(keeps().await, 1, "a shard being retired does not count");
}

#[tokio::test]
async fn of_two_competing_removals_only_one_is_accepted() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let version = w.put("/f", &data(MIB, 1)).await;
    let first = preview(&w, "/f", ids[0], EXCLUDE).await;
    let second = preview(&w, "/f", ids[1], EXCLUDE).await;
    assert_eq!((first.unsafe_versions, second.unsafe_versions), (0, 0));
    let (one, two) = tokio::join!(confirm(&w, "/f", &first), confirm(&w, "/f", &second));
    let results = [one, two];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(
        results
            .iter()
            .any(|r| matches!(r, Err(MirrorError::PreviewChanged)))
    );
    // Asked anew, the other sees that it would go below the floor, before
    // and after the first removal has run.
    let other = if results[0].is_ok() { ids[1] } else { ids[0] };
    for _ in 0..2 {
        assert!(matches!(
            remove(&w, "/f", other).await,
            Err(MirrorError::TooFewMirrors { .. })
        ));
        w.mirrors().step(NOW).await.unwrap();
    }
    assert!(w.complete_on(version, other).await && w.complete_on(version, ids[2]).await);
}

#[tokio::test]
async fn an_outage_of_a_survivor_stops_a_removal_midway() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let (a, b) = (ids[0], ids[1]);
    let content = data(3 * MIB, 1);
    let version = w.put("/f", &content).await;
    let all = w.objects_on(a);
    remove(&w, "/f", a).await.unwrap();
    for account in w.accounts(a) {
        w.faults[account].set_latency(Duration::from_millis(30));
    }
    let outage = async {
        while w.objects_on(a) == all {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        w.set_down(b, true);
    };
    let (report, ()) = tokio::join!(w.mirrors().step(NOW), outage);
    assert_eq!(report.unwrap().blocked, 1);
    let left = w.objects_on(a);
    assert!(left > 0 && left < all, "{left} of {all}");
    let (_, detail) = w.job_states().await.remove(0);
    assert!(detail.contains("1 other complete mirrors"), "{detail}");
    assert_eq!(w.read("/f").await, content);

    // Nothing more while the outage lasts; then it finishes.
    let report = w.mirrors().step(NOW + RETRY_AFTER_MS).await.unwrap();
    assert_eq!(report.blocked, 1);
    assert_eq!(w.objects_on(a), left);
    w.set_down(b, false);
    let report = w.mirrors().step(NOW + 2 * RETRY_AFTER_MS).await.unwrap();
    assert_eq!(report.done, 1, "{report:?}");
    assert_eq!(w.objects_on(a), 0);
    assert!(w.complete_on(version, b).await);
    assert_accounted(&w).await;
}

#[tokio::test]
async fn a_survivor_that_lost_an_object_stops_a_removal_before_any_delete() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let version = w.put("/f", &data(MIB, 1)).await;
    // The last stripe's, so that a check per stripe alone would be late.
    let file = object_files(&w, version, ids[2]).await.pop().unwrap();
    std::fs::remove_file(file).unwrap();
    let all = w.objects_on(ids[0]);
    remove(&w, "/f", ids[0]).await.unwrap();
    assert_eq!(w.mirrors().step(NOW).await.unwrap().blocked, 1);
    assert_eq!(w.objects_on(ids[0]), all);
}

#[tokio::test]
async fn cleanup_on_an_offline_account_stays_pending_until_it_returns() {
    let (mut w, ids) = hosts(&["A", "B", "C"]).await;
    let a = ids[0];
    let version = w.put("/f", &data(MIB, 1)).await;
    remove(&w, "/f", a).await.unwrap();
    let offline = w.accounts(a)[1];
    w.faults[&offline].set(Condition::AuthExpired, None);
    assert_eq!(w.mirrors().step(NOW).await.unwrap().blocked, 1);
    let (_, detail) = w.job_states().await.remove(0);
    assert!(detail.starts_with("excluded; cleanup pending"), "{detail}");
    let left = w.objects_on(a) as i64;
    assert!(left > 0);
    assert_eq!(live_rows(&w, version, a).await, left);

    // It survives a restart, and finishes once the account is back.
    w.restart().await;
    let later = NOW + RETRY_AFTER_MS;
    assert_eq!(w.mirrors().step(later).await.unwrap().done, 1);
    assert_eq!(w.objects_on(a), 0);
    assert_eq!(live_rows(&w, version, a).await, 0);
}

#[tokio::test]
async fn a_change_between_preview_and_confirm_needs_a_new_preview() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let a = ids[0];
    w.t().ns.create_dir(&p("/d")).await.unwrap();
    w.put("/d/f", &data(1000, 1)).await;

    let seen = preview(&w, "/d", a, EXCLUDE).await;
    w.put("/d/new", &data(1000, 2)).await;
    assert!(matches!(
        confirm(&w, "/d", &seen).await,
        Err(MirrorError::PreviewChanged)
    ));
    // Another directory under the same name.
    let seen = preview(&w, "/d", a, EXCLUDE).await;
    w.t().ns.delete(&p("/d")).await.unwrap();
    w.t().ns.create_dir(&p("/d")).await.unwrap();
    assert!(matches!(
        confirm(&w, "/d", &seen).await,
        Err(MirrorError::PreviewChanged)
    ));
    // The same with nothing in it: only the node differs.
    let seen = preview(&w, "/d", a, EXCLUDE).await;
    assert_eq!(seen.versions, 0);
    w.t().ns.delete(&p("/d")).await.unwrap();
    w.t().ns.create_dir(&p("/d")).await.unwrap();
    assert!(matches!(
        confirm(&w, "/d", &seen).await,
        Err(MirrorError::PreviewChanged)
    ));
    // A preview of one action does not confirm the other.
    let seen = preview(&w, "/d", a, EXCLUDE).await;
    let wrong = MirrorPreview {
        change: INCLUDE,
        ..seen
    };
    assert!(matches!(
        confirm(&w, "/d", &wrong).await,
        Err(MirrorError::PreviewChanged)
    ));
    assert!(w.mirrors().jobs(10).await.unwrap().is_empty());
}

#[tokio::test]
async fn targeting_the_host_again_stops_its_removal_and_refills_the_copy() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let a = ids[0];
    let version = w.put("/f", &data(3 * MIB, 1)).await;
    let all = w.objects_on(a);
    remove(&w, "/f", a).await.unwrap();
    for account in w.accounts(a) {
        w.faults[account].set_latency(Duration::from_millis(30));
    }
    let undo = async {
        while w.objects_on(a) == all {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        w.choose("/f", a, None).await;
    };
    let (report, ()) = tokio::join!(w.mirrors().step(NOW), undo);
    assert_eq!(report.unwrap().stopped, 1);
    let left = w.objects_on(a);
    assert!(left > 0 && left < all, "{left} of {all}");
    for account in w.accounts(a) {
        w.faults[account].set_latency(Duration::ZERO);
    }
    let report = w.mirrors().step(NOW + 1).await.unwrap();
    assert_eq!((report.queued, report.done), (1, 1), "{report:?}");
    assert!(w.complete_on(version, a).await);
    assert_eq!(w.objects_on(a), all);
    // What had not been deleted was kept, not copied again.
    let kept = format!(
        "SELECT COUNT(*) FROM shard_objects WHERE host_id = {} AND state = 'stored' \
         AND attempt = 0",
        a.get()
    );
    assert_eq!(w.sql_i64(&kept).await, left as i64);
    assert_accounted(&w).await;
}

#[tokio::test]
async fn a_shard_whose_delete_failed_never_counts_as_a_copy_again() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let a = ids[0];
    let version = w.put("/f", &data(1000, 1)).await;
    let rows = live_rows(&w, version, a).await;
    remove(&w, "/f", a).await.unwrap();
    // Every delete fails; one may still take effect later.
    w.set_down(a, true);
    assert_eq!(w.mirrors().step(NOW).await.unwrap().blocked, 1);
    assert_eq!(live_rows(&w, version, a).await, rows);
    assert!(!w.complete_on(version, a).await);
    w.set_down(a, false);

    // Targeted again: the blocked removal ends, and the copy is made anew.
    w.choose("/f", a, None).await;
    let report = w.mirrors().step(NOW + 1).await.unwrap();
    assert_eq!(
        (report.obsolete, report.queued, report.done),
        (1, 1, 1),
        "{report:?}"
    );
    assert!(w.complete_on(version, a).await);
    let kept = format!(
        "SELECT COUNT(*) FROM shard_objects WHERE host_id = {} AND state = 'stored' \
         AND attempt = 0",
        a.get()
    );
    assert_eq!(w.sql_i64(&kept).await, 0);
    assert_accounted(&w).await;
}

#[tokio::test]
async fn a_cancelled_removal_keeps_the_copy_until_it_is_retried() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let a = ids[0];
    let version = w.put("/f", &data(1000, 1)).await;
    remove(&w, "/f", a).await.unwrap();
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    assert_eq!((job.kind, job.state), (JobKind::Remove, JobState::Queued));
    w.mirrors().cancel(job.id).await.unwrap();
    assert!(w.mirrors().step(NOW).await.unwrap().is_empty());
    assert!(w.complete_on(version, a).await);
    w.mirrors().retry(job.id).await.unwrap();
    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 1);
    assert_eq!(w.objects_on(a), 0);
}

#[tokio::test]
async fn a_copy_committed_after_the_confirmation_stays_until_removed_again() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let a = ids[0];
    w.put("/f", &data(1000, 1)).await;
    // This write chose its hosts before the removal.
    let body = data(1000, 2);
    let staged = w
        .pool()
        .write(&ids, body.len() as u64, &mut &body[..])
        .await
        .unwrap();
    remove(&w, "/f", a).await.unwrap();
    w.pool()
        .commit(staged.version, &p("/f"), CommitPrecondition::Any)
        .await
        .unwrap();
    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 1);
    assert!(w.complete_on(staged.version, a).await);
    // The owner sees and removes it like any other excluded copy.
    let seen = preview(&w, "/f", a, EXCLUDE).await;
    assert_eq!(seen.versions, 1);
    confirm(&w, "/f", &seen).await.unwrap();
    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 1);
    assert_eq!(w.objects_on(a), 0);
}

#[tokio::test]
async fn a_removal_waits_for_a_read_that_knows_only_the_removed_copy() {
    let mut w = World::new().await;
    let a = w.host("A", 5).await;
    let b = w.host("B", 5).await;
    let c = w.host("C", 5).await;
    w.choose("/", a, Some(MirrorChoice::Include)).await;
    w.open().await;
    let content = data(6 * MIB, 1);
    w.put("/f", &content).await;

    // The read has looked up its sources, all on A, and waits for its sink.
    let (mut sink, mut client) = tokio::io::duplex(1024);
    let pool = w.pool.clone().unwrap();
    let len = content.len() as u64;
    let read =
        tokio::spawn(async move { pool.read_path(&p("/f"), 0..len, &mut sink).await.unwrap() });
    let mut first = [0u8; 1];
    client.read_exact(&mut first).await.unwrap();

    w.choose("/", b, Some(MirrorChoice::Include)).await;
    w.choose("/", c, Some(MirrorChoice::Include)).await;
    assert_eq!(w.mirrors().step(NOW).await.unwrap().done, 2);
    let all = w.objects_on(a);
    remove(&w, "/f", a).await.unwrap();
    let finish = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(w.objects_on(a), all, "nothing deleted under the read");
        let mut rest = first.to_vec();
        client.read_to_end(&mut rest).await.unwrap();
        rest
    };
    let (report, got) = tokio::join!(w.mirrors().step(NOW), finish);
    assert!(got == content);
    assert_eq!(read.await.unwrap(), len);
    assert_eq!(report.unwrap().done, 1);
    assert_eq!(w.objects_on(a), 0);
}

struct Revoked;

impl WriteFence for Revoked {
    fn check<'c>(
        &'c self,
        _conn: &'c mut sqlx::SqliteConnection,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), FenceRejected>> + Send + 'c>> {
        Box::pin(async { Err(FenceRejected::CredentialInvalid) })
    }
}

#[tokio::test]
async fn a_revoked_session_changes_no_mirror() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    w.put("/f", &data(1000, 1)).await;
    let actor = Actor::fenced(&Revoked);
    let seen = preview(&w, "/f", ids[0], EXCLUDE).await;
    let confirmed = w
        .mirrors()
        .confirm(&p("/f"), ids[0], seen.change, seen.token, &actor)
        .await;
    assert!(matches!(
        confirmed,
        Err(MirrorError::Namespace(NamespaceError::Fenced(_)))
    ));
    assert!(w.mirrors().repair(&p("/f"), ids[0], &actor).await.is_err());
    assert!(w.mirrors().jobs(10).await.unwrap().is_empty());
    assert_eq!(w.t().ns.mirror_generation().await.unwrap(), seen.generation);
}

#[tokio::test]
async fn a_removal_ends_a_running_copy_but_a_repair_leaves_a_running_removal() {
    let (w, ids) = hosts(&["A", "B", "C"]).await;
    let a = ids[0];
    w.put("/f", &data(1000, 1)).await;
    let running = "UPDATE mirror_jobs SET state = 'running', attempt = attempt + 1 \
                   WHERE state = 'queued' RETURNING 1";
    let of = async |kind: &str, state: &str| {
        w.sql_i64(&format!(
            "SELECT COUNT(*) FROM mirror_jobs WHERE kind = '{kind}' AND state = '{state}'"
        ))
        .await
    };
    let repair = async || {
        w.mirrors()
            .repair(&p("/f"), a, &Actor::system())
            .await
            .unwrap()
    };
    assert_eq!(repair().await, 1);
    w.sql_i64(running).await;
    remove(&w, "/f", a).await.unwrap();
    assert_eq!(of("repair", "cancelled").await, 1);
    assert_eq!(of("remove", "queued").await, 1);

    w.sql_i64(running).await;
    w.choose("/f", a, Some(MirrorChoice::Include)).await;
    assert_eq!(repair().await, 0);
    assert_eq!(of("remove", "running").await, 1);
}
