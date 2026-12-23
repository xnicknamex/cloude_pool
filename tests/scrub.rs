//! Background verification (M6-4, ADR 0014 section 5): damage is found,
//! recorded, and repaired; an outage is no damage; the pace is even.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::path::PathBuf;

use cloude_pool::hosts::{Condition, HostId, Registry};
use cloude_pool::mirrors::{JobKind, JobState, MirrorChange, MirrorError};
use cloude_pool::namespace::{FileVersionId, MirrorChoice};
use cloude_pool::storage::pool::{PoolError, ScrubReport};
use common::mirror::World;
use common::{data, p};

const NOW: i64 = 1_800_000_000_000;
const HOUR: i64 = 3600 * 1000;
const DAY: i64 = 24 * HOUR;

/// Hosts labeled a, b, ... with these many accounts, all targets.
async fn world(accounts: &[usize]) -> (World, Vec<HostId>) {
    let mut w = World::new().await;
    let mut hosts = Vec::new();
    for (label, &n) in ["a", "b", "c", "d"].iter().zip(accounts) {
        let host = w.host(label, n).await;
        w.choose("/", host, Some(MirrorChoice::Include)).await;
        hosts.push(host);
    }
    w.open().await;
    (w, hosts)
}

/// The shard files of account `i` of host `label`, by name.
fn shards(w: &World, label: &str, i: usize) -> Vec<PathBuf> {
    let dir = w.roots.path().join(format!("{label}-{i}/objects"));
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    files
}

fn flip(path: &PathBuf) {
    let mut bytes = std::fs::read(path).unwrap();
    let at = bytes.len() / 2;
    bytes[at] ^= 1;
    std::fs::write(path, bytes).unwrap();
}

/// Shards not verified since `since`.
async fn unverified(w: &World, since: i64) -> i64 {
    w.sql_i64(&format!(
        "SELECT count(*) FROM shard_objects WHERE state = 'stored' \
         AND COALESCE(verified_at_ms, 0) < {since}"
    ))
    .await
}

/// One whole pass from `from`, at the shortest interval, in hourly steps;
/// the sums, and the repairs queued.
async fn sweep(w: &World, from: i64) -> (ScrubReport, u64) {
    w.mirrors().set_scrub_days(1).await.unwrap();
    let (mut sum, mut repairs) = (ScrubReport::default(), 0);
    for hour in 0..20 {
        let (r, queued) = w.mirrors().scrub(from + hour * HOUR).await.unwrap();
        repairs += queued;
        sum.intact += r.intact;
        sum.missing += r.missing;
        sum.invalid += r.invalid;
        sum.unknown += r.unknown;
        if unverified(w, from).await == 0 {
            break;
        }
    }
    (sum, repairs)
}

async fn damaged(w: &World) -> i64 {
    w.sql_i64("SELECT count(*) FROM shard_objects WHERE damage IS NOT NULL AND state = 'stored'")
        .await
}

async fn damaged_on_page(w: &World, version: FileVersionId) -> u64 {
    let placement = w.pool().placement(version).await.unwrap().unwrap();
    placement.accounts.iter().map(|a| a.damaged).sum()
}

/// Gate: a corrupt shard with a healthy mirror is never returned, and is
/// repaired from the verified source.
#[tokio::test]
async fn damage_is_found_never_returned_and_repaired_from_the_healthy_mirror() {
    let (w, hosts) = world(&[5, 5]).await;
    let bytes = data(900_000, 1);
    let version = w.put("/f", &bytes).await;
    let healthy = shards(&w, "a", 0);
    let originals: Vec<Vec<u8>> = healthy.iter().map(|f| std::fs::read(f).unwrap()).collect();
    flip(&healthy[0]);
    std::fs::remove_file(&healthy[1]).unwrap();
    assert_eq!(w.read("/f").await, bytes);

    let (found, repairs) = sweep(&w, NOW).await;
    let total = 2 * w.pool().host_copies(version).await.unwrap()[0].expected;
    assert_eq!(found.unknown, 0);
    assert!(found.intact >= total - 2, "every shard was read: {found:?}");
    for damage in ["missing", "invalid"] {
        let n = w
            .sql_i64(&format!(
                "SELECT count(*) FROM shard_objects WHERE damage = '{damage}'"
            ))
            .await;
        assert_eq!(n, 1, "{damage}");
    }
    assert_eq!(repairs, 1, "one repair for the copy, not one per shard");
    assert_eq!(damaged_on_page(&w, version).await, 2);
    assert!(!w.complete_on(version, hosts[0]).await);
    assert!(w.complete_on(version, hosts[1]).await);

    let jobs = w.mirrors().jobs(10).await.unwrap();
    assert_eq!((jobs[0].kind, jobs[0].host), (JobKind::Repair, hosts[0]));
    let step = w.mirrors().step(NOW + DAY).await.unwrap();
    assert_eq!(
        (step.done, step.blocked),
        (1, 0),
        "{:?}",
        w.job_states().await
    );
    assert_eq!(damaged(&w).await, 0);
    assert!(w.complete_on(version, hosts[0]).await);
    let mut repaired: Vec<Vec<u8>> = Vec::new();
    for i in 0..5 {
        repaired.extend(shards(&w, "a", i).iter().map(|f| std::fs::read(f).unwrap()));
    }
    assert!(originals.iter().all(|o| repaired.contains(o)));
    w.set_down(hosts[1], true);
    assert_eq!(w.read("/f").await, bytes, "from the repaired copy alone");
}

/// Gate: two accounts lost under 3+2 still give exact bytes and are
/// rebuilt; fewer than k indexes fail visibly.
#[tokio::test]
async fn two_lost_accounts_are_rebuilt_and_three_fail_visibly() {
    let (w, hosts) = world(&[5]).await;
    let bytes = data(1_500_000, 2);
    let version = w.put("/f", &bytes).await;
    let wipe = |i: usize| {
        for file in shards(&w, "a", i) {
            std::fs::remove_file(file).unwrap();
        }
    };
    wipe(0);
    wipe(1);
    assert_eq!(w.read("/f").await, bytes);
    let (found, repairs) = sweep(&w, NOW).await;
    assert!(found.missing > 0 && found.invalid == 0 && repairs == 1);
    let step = w.mirrors().step(NOW + DAY).await.unwrap();
    assert_eq!(step.done, 1, "{:?}", w.job_states().await);
    assert!(w.complete_on(version, hosts[0]).await);
    wipe(2);
    wipe(3);
    assert_eq!(w.read("/f").await, bytes, "the rebuilt shards carry it");

    wipe(4);
    let mut out = Vec::new();
    let failed = w.pool().read(version, 0..1_500_000, &mut out).await;
    assert!(
        matches!(failed, Err(PoolError::NotEnoughShards { needed: 3, .. })),
        "{failed:?}"
    );
    assert!(bytes.starts_with(&out), "never filler bytes");
    let (_, repairs) = sweep(&w, NOW + 40 * DAY).await;
    assert_eq!(repairs, 1);
    w.mirrors().step(NOW + 80 * DAY).await.unwrap();
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    assert_eq!(job.state, JobState::Blocked);
    assert!(job.detail.contains("reading the source"), "{}", job.detail);
}

/// Gate: an outage is no evidence of loss and starts no repair.
#[tokio::test]
async fn an_outage_records_no_damage_and_queues_no_repair() {
    let (w, hosts) = world(&[5, 5]).await;
    w.put("/f", &data(900_000, 3)).await;
    flip(&shards(&w, "a", 0)[0]);
    sweep(&w, NOW).await;
    assert_eq!(damaged(&w).await, 1);
    // The repair ran while the damaged shard's account was away.
    w.set_down(hosts[0], true);
    w.mirrors().step(NOW + DAY).await.unwrap();
    let jobs = w.sql_i64("SELECT count(*) FROM mirror_jobs").await;
    // It could not check that shard; the next one waits a day.
    assert_eq!(damaged(&w).await, 1);
    for (hours, expected) in [(1, 0), (23, 0)] {
        let at = NOW + DAY + hours * HOUR;
        assert_eq!(w.mirrors().scrub(at).await.unwrap().1, expected);
    }

    // Every shard is due again, and half of them cannot be reached.
    let later = NOW + 60 * DAY;
    let mut unknown = 0;
    for i in 0..60 {
        let (r, repairs) = w.mirrors().scrub(later + i * 60_000).await.unwrap();
        assert_eq!((r.missing, r.invalid), (0, 0));
        assert!(repairs <= 1);
        unknown += r.unknown;
    }
    let on_host = w
        .sql_i64("SELECT count(*) FROM shard_objects WHERE host_id = 1 AND state = 'stored'")
        .await;
    assert!(unknown > 0);
    assert!(unknown <= on_host as u64, "none is asked twice that soon");
    assert_eq!(damaged(&w).await, 1, "nothing new");
    let after = w.sql_i64("SELECT count(*) FROM mirror_jobs").await;
    assert!(after <= jobs + 1, "{jobs} then {after}");
}

#[tokio::test]
async fn an_account_known_to_be_out_is_left_alone() {
    let (mut w, hosts) = world(&[5, 5]).await;
    w.put("/f", &data(900_000, 4)).await;
    w.clock = Some(std::sync::Arc::new(cloude_pool::clock::FakeClock::new(
        NOW as u64,
    )));
    w.closed = vec![w.accounts(hosts[0])[1]];
    w.restart().await;
    let out = w.accounts(hosts[0])[0];
    w.faults[&out].set(Condition::Blocked, None);
    let backend = w.pool().backends().get(out).unwrap();
    assert!(backend.check().await.is_err());
    // Damage found there earlier waits until it is back.
    w.sql_i64(&format!(
        "UPDATE shard_objects SET damage = 'missing' WHERE account_id = {} RETURNING 1",
        out.get()
    ))
    .await;
    let (found, repairs) = sweep(&w, NOW).await;
    assert_eq!((found.missing, found.invalid, found.unknown), (0, 0, 0));
    assert_eq!(repairs, 0);
    let unread = w
        .sql_i64(
            "SELECT count(DISTINCT account_id) FROM shard_objects WHERE verified_at_ms IS NULL",
        )
        .await;
    assert_eq!(unread, 2, "only the two that are out");
}

/// A shard that is intact after all is only checked again.
#[tokio::test]
async fn a_repair_clears_damage_it_does_not_find() {
    let (w, hosts) = world(&[5]).await;
    let version = w.put("/f", &data(100_000, 9)).await;
    let shard = (0..5).flat_map(|i| shards(&w, "a", i)).next().unwrap();
    flip(&shard);
    sweep(&w, NOW).await;
    assert_eq!(damaged(&w).await, 1);
    flip(&shard);
    let objects = w.objects_on(hosts[0]);
    assert_eq!(w.mirrors().step(NOW + DAY).await.unwrap().done, 1);
    assert_eq!((damaged(&w).await, w.objects_on(hosts[0])), (0, objects));
    assert!(w.complete_on(version, hosts[0]).await);
    assert_eq!(w.sql_i64("SELECT max(attempt) FROM shard_objects").await, 0);
}

/// Without health observation the account is asked; it must not hold up the
/// shards of the others.
#[tokio::test]
async fn a_shard_that_cannot_be_checked_does_not_hold_up_the_others() {
    let (w, hosts) = world(&[5, 5]).await;
    w.put("/f", &data(100_000, 10)).await;
    let out = w.accounts(hosts[0])[0];
    w.faults[&out].set(Condition::Unavailable, None);
    let theirs = w
        .sql_i64(&format!(
            "SELECT count(*) FROM shard_objects WHERE account_id = {}",
            out.get()
        ))
        .await;
    assert!(theirs > 0);
    w.mirrors().set_scrub_days(1).await.unwrap();
    for hour in 0..60 {
        w.mirrors().scrub(NOW + hour * HOUR).await.unwrap();
    }
    assert_eq!(unverified(&w, NOW).await, theirs);
}

#[tokio::test]
async fn a_verified_shard_is_left_alone_until_it_is_due() {
    let (w, _) = world(&[5]).await;
    w.put("/f", &data(100_000, 11)).await;
    sweep(&w, NOW).await;
    w.mirrors().set_scrub_days(30).await.unwrap();
    for hour in 20..400 {
        let (none, _) = w.mirrors().scrub(NOW + hour * HOUR).await.unwrap();
        assert_eq!(none, ScrubReport::default(), "hour {hour}");
    }
}

/// The load is spread over the interval, and a pause causes no burst.
#[tokio::test]
async fn the_pace_is_even_and_a_pause_causes_no_burst() {
    let (w, _) = world(&[5, 5]).await;
    w.put("/f", &data(2_000_000, 5)).await;
    let total = w.sql_i64("SELECT count(*) FROM shard_objects").await as u64;
    let mut read = 0;
    for hour in 0..270 {
        read += w.mirrors().scrub(NOW + hour * HOUR).await.unwrap().0.intact;
    }
    // Half of the pass of 22.5 days.
    let half = total / 2;
    assert!((half - 3..=half + 3).contains(&read), "{read} of {total}");
    let after_pause = NOW + 280 * HOUR + 9 * DAY;
    let (burst, _) = w.mirrors().scrub(after_pause).await.unwrap();
    assert!(burst.intact <= 1, "{burst:?}");
    for hour in 1..300 {
        if unverified(&w, NOW).await == 0 {
            break;
        }
        read += w
            .mirrors()
            .scrub(after_pause + hour * HOUR)
            .await
            .unwrap()
            .0
            .intact;
    }
    assert_eq!(read + burst.intact, total, "each once");

    // Shorter interval, same shards: due again at once.
    for bad in [0, 366] {
        let refused = w.mirrors().set_scrub_days(bad).await;
        assert!(matches!(refused, Err(MirrorError::InvalidScrubDays)));
    }
    assert_eq!(w.mirrors().scrub_days().await.unwrap(), 30);
    w.mirrors().set_scrub_days(1).await.unwrap();
    let (again, _) = w.mirrors().scrub(after_pause + 300 * HOUR).await.unwrap();
    assert!(again.intact > 1, "{again:?}");
}

/// A missing destination leaves the repair visibly blocked, and what the
/// owner cancelled stays cancelled.
#[tokio::test]
async fn a_repair_without_a_destination_is_blocked_and_a_cancelled_one_stays() {
    let (w, hosts) = world(&[5]).await;
    let bytes = data(1_500_000, 6);
    let version = w.put("/f", &bytes).await;
    for file in shards(&w, "a", 0) {
        std::fs::remove_file(file).unwrap();
    }
    Registry::new(&w.t().store)
        .set_account_enabled(w.accounts(hosts[0])[0], false)
        .await
        .unwrap();
    let (found, repairs) = sweep(&w, NOW).await;
    assert_eq!((found.missing > 0, repairs), (true, 1));
    w.mirrors().step(NOW + DAY).await.unwrap();
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    assert_eq!(job.state, JobState::Blocked);
    assert!(job.detail.contains("usable accounts"), "{}", job.detail);
    assert!(!w.complete_on(version, hosts[0]).await);
    assert_eq!(w.read("/f").await, bytes);

    // A second file's repair, cancelled by the owner.
    let (w, _) = world(&[5]).await;
    w.put("/g", &data(100_000, 7)).await;
    flip(&(0..5).flat_map(|i| shards(&w, "a", i)).next().unwrap());
    let (_, repairs) = sweep(&w, NOW).await;
    assert_eq!(repairs, 1);
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    w.mirrors().cancel(job.id).await.unwrap();
    let (_, repairs) = sweep(&w, NOW + 60 * DAY).await;
    assert_eq!(repairs, 0);
    assert_eq!(damaged(&w).await, 1, "still shown");
}

/// A damaged copy is no complete mirror that lets another one go.
#[tokio::test]
async fn a_damaged_copy_does_not_count_for_the_removal_floor() {
    let (w, hosts) = world(&[5, 5, 5]).await;
    w.put("/f", &data(100_000, 8)).await;
    let preview = async || {
        w.mirrors()
            .preview(
                &p("/"),
                hosts[0],
                MirrorChange {
                    choice: Some(MirrorChoice::Exclude),
                    replace_below: false,
                },
            )
            .await
            .unwrap()
            .unsafe_versions
    };
    assert_eq!(preview().await, 0);
    flip(&(0..5).flat_map(|i| shards(&w, "b", i)).next().unwrap());
    let (found, _) = sweep(&w, NOW).await;
    assert!(found.invalid >= 1);
    // Without its repair job, which blocks a removal on its own.
    let job = w.mirrors().jobs(1).await.unwrap().remove(0);
    w.mirrors().cancel(job.id).await.unwrap();
    assert_eq!(preview().await, 1);
}
