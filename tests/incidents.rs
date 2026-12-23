//! Incidents and the audit log (M6-7, ADR 0014 section 8): one incident for
//! a whole-host outage, an alert that does nothing by itself, and a log
//! without credentials.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use cloude_pool::audit::AuditLog;
use cloude_pool::auth::{Auth, AuthPolicy, Capability, Password};
use cloude_pool::clock::{FakeClock, WallClock};
use cloude_pool::hosts::{Condition, HostId, Registry};
use cloude_pool::mirrors::{Incident, MirrorChange, MirrorError};
use cloude_pool::namespace::{Actor, MirrorChoice};
use common::mirror::World;
use common::{data, p, raw_pool};

const START: u64 = 1_800_000_000_000;
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);

async fn world(accounts: &[(&str, usize)]) -> (World, Vec<HostId>, Arc<FakeClock>) {
    let clock = Arc::new(FakeClock::new(START));
    let mut w = World::new().await;
    w.clock = Some(Arc::clone(&clock));
    let mut ids = Vec::new();
    for (label, n) in accounts {
        let host = w.host(label, *n).await;
        w.choose("/", host, Some(MirrorChoice::Include)).await;
        ids.push(host);
    }
    w.open().await;
    (w, ids, clock)
}

fn now(clock: &FakeClock) -> i64 {
    clock.unix_ms().unwrap()
}

/// Asks the account until it counts as out.
async fn fail(w: &World, host: HostId, i: usize) {
    let account = w.accounts(host)[i];
    w.faults[&account].set(Condition::Unavailable, None);
    for _ in 0..5 {
        let _ = w.health().check(account).await;
    }
    assert!(!w.health().readable(account));
}

async fn recover(w: &World, host: HostId, i: usize) {
    let account = w.accounts(host)[i];
    w.faults[&account].clear(Condition::Unavailable);
    w.health().check(account).await.unwrap().unwrap();
}

/// Updates, and returns (new alerts, the open incidents).
async fn update(w: &World, clock: &FakeClock) -> (Vec<Incident>, Vec<Incident>) {
    let alerts = w.mirrors().update_incidents(now(clock)).await.unwrap();
    (alerts, w.mirrors().incidents(0).await.unwrap())
}

fn scopes(incidents: &[Incident]) -> Vec<(String, Option<String>)> {
    incidents
        .iter()
        .map(|i| {
            let account = i.account.as_ref().map(|(_, label)| label.clone());
            (i.host_label.clone(), account)
        })
        .collect()
}

fn account(host: &str, label: &str) -> (String, Option<String>) {
    (host.to_owned(), Some(label.to_owned()))
}

#[tokio::test]
async fn a_whole_host_outage_is_one_incident() {
    let (w, ids, clock) = world(&[("a", 5), ("b", 5)]).await;
    for i in 0..4 {
        w.put(&format!("/f{i}"), &data(1_500_000, i)).await;
    }
    assert_eq!(update(&w, &clock).await, (vec![], vec![]));

    // The accounts go out one after the other.
    fail(&w, ids[0], 0).await;
    let (_, open) = update(&w, &clock).await;
    assert_eq!(scopes(&open), [account("a", "a0")]);
    clock.advance(MINUTE);
    for i in 1..5 {
        fail(&w, ids[0], i).await;
    }
    for _ in 0..3 {
        let (alerts, open) = update(&w, &clock).await;
        assert!(alerts.is_empty());
        assert_eq!(scopes(&open), [("a".to_owned(), None)]);
        assert_eq!(open[0].problem, "all 5 accounts: does not answer");
        assert_eq!(open[0].first_at_ms, now(&clock), "since all are out");
        let next = open[0].next_try_at_ms.unwrap();
        assert!(next > now(&clock) - 60_000 && next < now(&clock) + 3_600_000);
    }
    let rows = "SELECT COUNT(*) FROM incidents";
    assert_eq!(
        w.sql_i64(rows).await,
        1,
        "the first account's is part of it"
    );

    // They come back one after the other: still the same outage.
    let began = now(&clock);
    clock.advance(MINUTE);
    let ended = now(&clock);
    for i in 0..4 {
        recover(&w, ids[0], i).await;
        assert!(update(&w, &clock).await.1.is_empty());
        clock.advance(MINUTE);
    }
    let all = w.mirrors().incidents(10).await.unwrap();
    assert_eq!(scopes(&all), [("a".to_owned(), None)]);
    assert_eq!(all[0].ended_at_ms, Some(ended));
    assert_eq!(all[0].next_try_at_ms, None);
    // An account that breaks now has an incident at once.
    fail(&w, ids[0], 1).await;
    assert_eq!(scopes(&update(&w, &clock).await.1), [account("a", "a1")]);
    recover(&w, ids[0], 1).await;
    // The one that stays out gets its own in the end.
    clock.advance(MINUTE * 15);
    let (_, open) = update(&w, &clock).await;
    assert_eq!(scopes(&open), [account("a", "a4")]);
    assert_eq!(open[0].first_at_ms, began);
}

/// Gate: a long outage alerts once and does nothing else.
#[tokio::test]
async fn a_long_outage_alerts_once_and_changes_nothing() {
    let (mut w, ids, clock) = world(&[("a", 6), ("b", 5)]).await;
    w.put("/f", &data(1_500_000, 1)).await;
    fail(&w, ids[0], 0).await;
    let began = now(&clock);
    assert!(update(&w, &clock).await.0.is_empty());
    clock.advance(HOUR * 24 - MINUTE);
    assert!(update(&w, &clock).await.0.is_empty(), "not yet 24 hours");
    // A restart forgets neither the outage nor its start.
    w.restart().await;
    let first = w.accounts(ids[0])[0];
    w.faults[&first].set(Condition::Unavailable, None);
    clock.advance(MINUTE);
    let (alerts, open) = update(&w, &clock).await;
    assert_eq!(scopes(&alerts), [account("a", "a0")]);
    assert_eq!(alerts, open);
    assert_eq!((open[0].since_ms, open[0].occurrences), (began, 1));
    clock.advance(HOUR * 24 * 30);
    let (alerts, open) = update(&w, &clock).await;
    assert!(alerts.is_empty() && open[0].alerted, "once");

    // No job, no loss, no drain, for any length of time.
    w.mirrors().step(now(&clock)).await.unwrap();
    w.mirrors().scrub(now(&clock)).await.unwrap();
    w.mirrors().step(now(&clock)).await.unwrap();
    for sql in [
        "SELECT COUNT(*) FROM mirror_jobs",
        "SELECT COUNT(*) FROM account_leaving",
        "SELECT COUNT(*) FROM accounts WHERE lifecycle <> 'active'",
        "SELECT COUNT(*) FROM shard_objects WHERE damage IS NOT NULL OR retiring = 1",
    ] {
        assert_eq!(w.sql_i64(sql).await, 0, "{sql}");
    }

    // The rest of the host follows: its outage is new, the alert stays.
    for i in 1..6 {
        fail(&w, ids[0], i).await;
    }
    let (alerts, open) = update(&w, &clock).await;
    assert!(alerts.is_empty());
    assert_eq!(scopes(&open), [account("a", "a0"), ("a".to_owned(), None)]);
}

#[tokio::test]
async fn an_account_that_comes_and_goes_keeps_one_incident() {
    let (w, ids, clock) = world(&[("a", 5)]).await;
    let first = now(&clock);
    for round in 1..=3 {
        fail(&w, ids[0], 2).await;
        let (_, open) = update(&w, &clock).await;
        assert_eq!((open.len(), open[0].occurrences), (1, round));
        assert_eq!(open[0].first_at_ms, first);
        assert_eq!(open[0].since_ms, now(&clock));
        clock.advance(MINUTE * 10);
        recover(&w, ids[0], 2).await;
        assert!(update(&w, &clock).await.1.is_empty());
        clock.advance(MINUTE * 10);
    }
    // Unseen between two updates: still another outage.
    fail(&w, ids[0], 2).await;
    update(&w, &clock).await;
    clock.advance(MINUTE);
    recover(&w, ids[0], 2).await;
    fail(&w, ids[0], 2).await;
    let (_, open) = update(&w, &clock).await;
    assert_eq!((open.len(), open[0].occurrences), (1, 5));
    recover(&w, ids[0], 2).await;
    update(&w, &clock).await;

    // Much later it is a new one, and the old one is dropped after 90 days.
    clock.advance(HOUR * 2);
    fail(&w, ids[0], 2).await;
    let (_, open) = update(&w, &clock).await;
    assert_eq!((open.len(), open[0].occurrences), (1, 1));
    assert_eq!(w.mirrors().incidents(10).await.unwrap().len(), 2);
    clock.advance(HOUR * 24 * 91);
    update(&w, &clock).await;
    assert_eq!(w.mirrors().incidents(10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_account_that_does_not_open_or_leaves_is_handled() {
    let (w, ids, clock) = world(&[("a", 6), ("b", 1)]).await;
    // The only account of a host is named, not the host.
    fail(&w, ids[1], 0).await;
    assert_eq!(scopes(&update(&w, &clock).await.1), [account("b", "a0")]);
    recover(&w, ids[1], 0).await;
    fail(&w, ids[0], 0).await;
    assert_eq!(update(&w, &clock).await.1.len(), 1);
    let (m, lost) = (w.mirrors(), w.accounts(ids[0])[0]);
    let token = m.loss_preview(lost).await.unwrap().token;
    m.declare_lost(lost, token, &Actor::system()).await.unwrap();
    assert!(
        update(&w, &clock).await.1.is_empty(),
        "the owner's decision ends it"
    );
    // Taken back, but not opened yet: known only to this run.
    m.account_returned(lost, &Actor::system()).await.unwrap();
    let (_, open) = update(&w, &clock).await;
    let began = now(&clock);
    clock.advance(MINUTE);
    assert_eq!(update(&w, &clock).await.1, open, "it goes on");
    assert_eq!((open[0].since_ms, open[0].occurrences), (began, 2));
    assert!(open[0].problem.starts_with("not opened: "), "{open:?}");
    assert!(matches!(
        m.set_alert_hours(0).await,
        Err(MirrorError::InvalidAlertHours)
    ));
    m.set_alert_hours(2).await.unwrap();
    assert_eq!(m.alert_hours().await.unwrap(), 2);
    fail(&w, ids[0], 1).await;
    clock.advance(HOUR * 2);
    let alerts = update(&w, &clock).await.0;
    assert_eq!(
        scopes(&alerts),
        [account("a", "a0"), account("a", "a1")],
        "the new limit counts"
    );
}

async fn log(w: &World) -> Vec<(String, String)> {
    let mut entries = AuditLog::new(&w.t().store)
        .entries(None, 1000)
        .await
        .unwrap();
    entries.reverse();
    entries.into_iter().map(|e| (e.action, e.subject)).collect()
}

/// Gate: the owner's actions are recorded, and no credential with them.
#[tokio::test]
async fn owner_actions_are_recorded_without_credentials() {
    let (w, ids, clock) = world(&[("a", 6), ("b", 5)]).await;
    let wall = Arc::clone(&clock) as Arc<dyn WallClock>;
    let auth = Auth::new(&w.t().store, wall, AuthPolicy::default()).unwrap();
    let before = log(&w).await.len();
    let secret = "correct horse battery staple";
    auth.create_owner("owner", &Password::new(secret).unwrap())
        .await
        .unwrap();
    let session = auth
        .login("owner", &Password::new(secret).unwrap())
        .await
        .unwrap();
    assert!(
        auth.login("owner", &Password::attempt("wrong password here"))
            .await
            .is_err()
    );
    let device = auth
        .create_device("laptop", Capability::ReadOnly, None)
        .await
        .unwrap();
    auth.revoke_device(device.device.id).await.unwrap();
    auth.revoke_device(device.device.id).await.unwrap();
    auth.logout(&session.token).await.unwrap();
    let other = "another long password";
    auth.reset_password(&Password::new(other).unwrap())
        .await
        .unwrap();

    let (m, system) = (w.mirrors(), Actor::system());
    w.put("/dir", &data(1000, 1)).await;
    let change = MirrorChange {
        choice: Some(MirrorChoice::Include),
        replace_below: false,
    };
    let token = m.preview(&p("/dir"), ids[1], change).await.unwrap().token;
    m.confirm(&p("/dir"), ids[1], change, token, &system)
        .await
        .unwrap();
    m.repair(&p("/"), ids[0], &system).await.unwrap();
    let account = w.accounts(ids[0])[0];
    m.start_drain(account, &system).await.unwrap();
    m.set_drain_paused(account, true, &system).await.unwrap();
    m.set_drain_paused(account, false, &system).await.unwrap();
    m.stop_drain(account, &system).await.unwrap();
    let token = m.loss_preview(account).await.unwrap().token;
    m.declare_lost(account, token, &system).await.unwrap();
    m.account_returned(account, &system).await.unwrap();
    let registry = Registry::new(&w.t().store);
    registry.set_account_enabled(account, false).await.unwrap();
    m.set_grace_days(8).await.unwrap();
    m.set_grace_days(8).await.unwrap();

    let entries = log(&w).await;
    let got: Vec<(&str, &str)> = entries[before..]
        .iter()
        .map(|(a, s)| (a.as_str(), s.as_str()))
        .collect();
    let settings = "verification 30 days, deletion after 8 days, outage alert after 24 hours";
    assert_eq!(
        got,
        [
            ("owner created", "owner"),
            ("signed in", "session 1"),
            ("device added", "device 1, laptop (read-only)"),
            ("device revoked", "device 1, laptop (revoked)"),
            ("session ended", "session 1 (logout)"),
            ("password reset", "owner"),
            ("mirror policy changed", "/dir on b: include"),
            ("repair confirmed", "/ on a: 1 versions"),
            ("drain started", "a / a0"),
            ("drain paused", "a / a0"),
            ("drain resumed", "a / a0"),
            ("drain ended", "a / a0"),
            ("account declared lost", "a / a0"),
            ("lost account taken back", "a / a0"),
            ("account disabled", "a / a0"),
            ("upkeep settings changed", settings),
        ]
    );
    assert_eq!(entries[0], ("host added".into(), "a".into()));
    assert_eq!(
        entries[1],
        ("account added".into(), "a / a0 (localdisk)".into())
    );
    let text = format!("{entries:?}");
    for private in [
        secret,
        other,
        "wrong password here",
        &session.token.to_text(),
        &device.password.to_text(),
        "argon2",
        w.roots.path().to_str().unwrap(),
    ] {
        assert!(!text.contains(private), "{private}");
    }
}

#[tokio::test]
async fn the_audit_log_is_bounded_and_its_entries_never_change() {
    let (w, _, _) = world(&[("a", 1)]).await;
    let sql = raw_pool(&common::metadata_path(w.t().dir.path())).await;
    assert!(
        sqlx::query("UPDATE audit_log SET subject = 'x'")
            .execute(&sql)
            .await
            .is_err()
    );
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 10050) \
         INSERT INTO audit_log (action, subject) SELECT 'test', i FROM n",
    )
    .execute(&sql)
    .await
    .unwrap();
    assert_eq!(w.sql_i64("SELECT COUNT(*) FROM audit_log").await, 10_000);
    let audit = AuditLog::new(&w.t().store);
    let page = audit.entries(None, 2).await.unwrap();
    assert_eq!(page[0].subject, "10050");
    let older = audit.entries(Some(page[1].id), 1).await.unwrap();
    assert_eq!(older[0].subject, "10048");
}
