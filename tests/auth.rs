//! Owner login, sessions, device credentials, password reset, the commit
//! fence, restore revocation, and secret-free debug output. Time is a fake
//! wall clock; no network is involved.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use cloude_pool::auth::{
    Auth, AuthError, AuthPolicy, Capability, Grant, NewSession, Password, Principal, SessionToken,
};
use cloude_pool::backup::{BackupOptions, Backups, open_local_backup_dir, restore};
use cloude_pool::clock::{FakeClock, WallClock};
use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::keys::Keyring;
use cloude_pool::metadata::{FenceRejected, MetadataStore};
use cloude_pool::namespace::{CommitPrecondition, FileVersionId};
use cloude_pool::state::StateLock;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolError, PoolKeys, PoolOptions};
use common::{TestPool, p, raw_pool};

const START_MS: u64 = 1_800_000_000_000;
const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const USER: &str = "owner";
const PASSWORD: &str = "correct horse battery staple";

fn clock() -> Arc<FakeClock> {
    Arc::new(FakeClock::new(START_MS))
}

fn auth_with(store: &MetadataStore, clock: &Arc<FakeClock>, policy: AuthPolicy) -> Auth {
    Auth::new(store, Arc::clone(clock) as Arc<dyn WallClock>, policy).unwrap()
}

async fn with_owner(store: &MetadataStore, clock: &Arc<FakeClock>) -> Auth {
    let auth = auth_with(store, clock, AuthPolicy::default());
    auth.create_owner(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    auth
}

async fn login(auth: &Auth) -> NewSession {
    auth.login(USER, &Password::attempt(PASSWORD))
        .await
        .unwrap()
}

async fn valid(auth: &Auth, token: &SessionToken) -> bool {
    match auth.session(token).await {
        Ok(_) => true,
        Err(AuthError::InvalidCredentials) => false,
        Err(e) => panic!("unexpected error: {e}"),
    }
}

fn invalid<T: std::fmt::Debug>(result: Result<T, AuthError>) {
    assert!(
        matches!(result, Err(AuthError::InvalidCredentials)),
        "{result:?}"
    );
}

// ---------------------------------------------------------------- owner

#[tokio::test]
async fn the_owner_is_created_once_and_logs_in_with_generic_failures() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = auth_with(&t.store, &clock, AuthPolicy::default());
    assert!(auth.owner().await.unwrap().is_none());
    invalid(auth.login(USER, &Password::attempt(PASSWORD)).await);
    assert!(matches!(
        auth.reset_password(&Password::new(PASSWORD).unwrap()).await,
        Err(AuthError::NotInitialized)
    ));
    for bad in ["", "a:b", " owner"] {
        assert!(matches!(
            auth.create_owner(bad, &Password::new(PASSWORD).unwrap())
                .await,
            Err(AuthError::InvalidUsername(_))
        ));
    }
    auth.create_owner(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    assert!(matches!(
        auth.create_owner("other", &Password::new(PASSWORD).unwrap())
            .await,
        Err(AuthError::AlreadyInitialized)
    ));
    let owner = auth.owner().await.unwrap().unwrap();
    assert_eq!(owner.username, USER);
    assert_eq!(owner.created_at_ms, START_MS as i64);

    invalid(
        auth.login(USER, &Password::attempt("wrong password!!"))
            .await,
    );
    invalid(auth.login("Owner", &Password::attempt(PASSWORD)).await);
    invalid(auth.login(USER, &Password::attempt("")).await);
    let session = login(&auth).await;
    let grant = auth.session(&session.token).await.unwrap();
    assert_eq!(grant.principal(), Principal::Owner(session.id));
    assert!(grant.can_administer() && grant.can_write());

    // The stored hash is Argon2id; the password itself appears nowhere.
    let pool = raw_pool(&common::metadata_path(t.dir.path())).await;
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM owner")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
    assert!(!hash.contains(PASSWORD));
    let token_hash: Vec<u8> = sqlx::query_scalar("SELECT token_hash FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_ne!(
        cloude_pool_hex(&token_hash),
        session.token.to_text().as_str()
    );
    pool.close().await;

    // Sessions survive a daemon restart.
    let t = t.restart().await;
    let auth = auth_with(&t.store, &clock, AuthPolicy::default());
    assert!(valid(&auth, &session.token).await);
}

fn cloude_pool_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test]
async fn usernames_compare_after_unicode_normalization() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = auth_with(&t.store, &clock, AuthPolicy::default());
    // Precomposed é at creation, decomposed at login.
    auth.create_owner("andr\u{e9}", &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    auth.login("andre\u{301}", &Password::attempt(PASSWORD))
        .await
        .unwrap();
}

// ---------------------------------------------------------------- sessions

#[tokio::test]
async fn sessions_end_when_idle_or_at_their_absolute_lifetime() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;

    // Idle: seven days without use.
    let idle = login(&auth).await;
    clock.advance(7 * DAY - Duration::from_millis(1));
    assert!(valid(&auth, &idle.token).await);
    let quiet = login(&auth).await;
    clock.advance(7 * DAY);
    assert!(!valid(&auth, &quiet.token).await);

    // Use keeps a session alive, but never past thirty days.
    let used = login(&auth).await;
    for _ in 0..4 {
        clock.advance(6 * DAY);
        assert!(valid(&auth, &used.token).await);
    }
    clock.advance(6 * DAY - Duration::from_millis(1));
    assert!(valid(&auth, &used.token).await);
    clock.advance(Duration::from_millis(1));
    assert!(!valid(&auth, &used.token).await);
    assert_eq!(used.absolute_expiry_ms, clock_ms(&clock));
}

fn clock_ms(clock: &FakeClock) -> i64 {
    clock.unix_ms().unwrap()
}

#[tokio::test]
async fn last_use_is_recorded_at_most_once_per_interval() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    let session = login(&auth).await;
    clock.advance(MINUTE - Duration::from_millis(1));
    assert!(valid(&auth, &session.token).await);
    let seen = |auth: Auth| async move { auth.sessions().await.unwrap()[0].last_seen_at_ms };
    assert_eq!(seen(auth.clone()).await, START_MS as i64);
    clock.advance(Duration::from_millis(1));
    assert!(valid(&auth, &session.token).await);
    assert_eq!(seen(auth.clone()).await, START_MS as i64 + 60_000);
}

#[tokio::test]
async fn logout_and_revocation_end_sessions() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    let a = login(&auth).await;
    let b = login(&auth).await;
    let c = login(&auth).await;
    auth.logout(&a.token).await.unwrap();
    auth.logout(&a.token).await.unwrap();
    assert!(!valid(&auth, &a.token).await);
    assert!(valid(&auth, &b.token).await);

    auth.revoke_session(b.id).await.unwrap();
    auth.revoke_session(b.id).await.unwrap();
    assert!(!valid(&auth, &b.token).await);
    assert!(matches!(
        auth.revoke_session(cloude_pool::auth::SessionId::new(999))
            .await,
        Err(AuthError::SessionNotFound(_))
    ));

    let d = login(&auth).await;
    assert_eq!(auth.revoke_other_sessions(Some(d.id)).await.unwrap(), 1);
    assert!(!valid(&auth, &c.token).await);
    assert!(valid(&auth, &d.token).await);
    let reasons: Vec<Option<String>> = auth
        .sessions()
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.revoked.map(|r| r.1))
        .collect();
    assert_eq!(
        reasons,
        [
            Some("logout".into()),
            Some("revoked".into()),
            Some("revoked".into()),
            None
        ]
    );

    // A token that never existed, or is malformed, is just invalid.
    let stranger = SessionToken::parse(&"ab".repeat(32)).unwrap();
    assert!(!valid(&auth, &stranger).await);
    assert!(SessionToken::parse("not hex").is_none());
}

#[tokio::test]
async fn sessions_beyond_the_limit_end_least_recently_used_first() {
    let t = TestPool::new().await;
    let clock = clock();
    with_owner(&t.store, &clock).await;
    let auth = auth_with(
        &t.store,
        &clock,
        AuthPolicy {
            max_sessions: 2,
            ..AuthPolicy::default()
        },
    );
    let first = login(&auth).await;
    clock.advance(2 * MINUTE);
    let second = login(&auth).await;
    clock.advance(2 * MINUTE);
    // Using the first makes the second the least recently used.
    assert!(valid(&auth, &first.token).await);
    clock.advance(2 * MINUTE);
    let third = login(&auth).await;
    assert!(valid(&auth, &first.token).await);
    assert!(!valid(&auth, &second.token).await);
    assert!(valid(&auth, &third.token).await);
    let limited = auth
        .sessions()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == second.id)
        .unwrap();
    assert_eq!(limited.revoked.unwrap().1, "limit");
}

#[tokio::test]
async fn dead_session_rows_are_pruned_at_login() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    for _ in 0..5 {
        let s = login(&auth).await;
        auth.logout(&s.token).await.unwrap();
    }
    assert_eq!(auth.sessions().await.unwrap().len(), 5);
    clock.advance(7 * DAY + MINUTE);
    login(&auth).await;
    assert_eq!(auth.sessions().await.unwrap().len(), 1);
}

#[tokio::test]
async fn csrf_tokens_belong_to_one_session() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    let a = login(&auth).await;
    let b = login(&auth).await;
    let csrf = a.token.csrf_token();
    let cookie = SessionToken::parse(&a.token.to_text()).unwrap();
    assert!(cookie.verify_csrf(&csrf));
    assert!(!b.token.verify_csrf(&csrf));
}

// ---------------------------------------------------------------- devices

#[tokio::test]
async fn device_credentials_authenticate_mounts_only() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    let rw = auth
        .create_device(" laptop ", Capability::ReadWrite, None)
        .await
        .unwrap();
    let ro = auth
        .create_device("phone", Capability::ReadOnly, None)
        .await
        .unwrap();
    assert_eq!(rw.device.label, "laptop");
    assert_ne!(rw.device.id, ro.device.id);
    let rw_text = rw.password.to_text();
    let grant = auth.device(USER, &rw_text).await.unwrap();
    assert_eq!(grant.principal(), Principal::Device(rw.device.id));
    assert!(grant.can_write());
    assert!(!grant.can_administer(), "devices never administer");
    let grant = auth.device(USER, &ro.password.to_text()).await.unwrap();
    assert!(!grant.can_write() && !grant.can_administer());
    // Last use is recorded again once the interval has passed.
    clock.advance(MINUTE);
    auth.device(USER, &ro.password.to_text()).await.unwrap();
    let phone = |devices: Vec<cloude_pool::auth::DeviceInfo>| {
        devices.into_iter().find(|d| d.id == ro.device.id).unwrap()
    };
    assert_eq!(
        phone(auth.devices().await.unwrap()).last_used_at_ms,
        Some(START_MS as i64 + 60_000)
    );

    invalid(auth.device("someone", &rw_text).await);
    invalid(auth.device(USER, PASSWORD).await);
    invalid(auth.device(USER, "").await);
    let mut tampered = rw_text.to_string();
    let last = tampered.pop().unwrap();
    tampered.push(if last == '0' { '1' } else { '0' });
    invalid(auth.device(USER, &tampered).await);
    // The owner password is not a device credential, nor the reverse.
    invalid(auth.login(USER, &Password::attempt(&rw_text)).await);

    auth.revoke_device(ro.device.id).await.unwrap();
    invalid(auth.device(USER, &ro.password.to_text()).await);
    assert!(auth.device(USER, &rw_text).await.is_ok());
    assert!(matches!(
        auth.revoke_device(cloude_pool::auth::DeviceId::new(999))
            .await,
        Err(AuthError::DeviceNotFound(_))
    ));
    assert_eq!(auth.revoke_all_devices().await.unwrap(), 1);
    invalid(auth.device(USER, &rw_text).await);

    let listed = auth.devices().await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|d| d.revoked.is_some()));
    assert_eq!(listed[0].last_used_at_ms, Some(START_MS as i64 + 60_000));
}

#[tokio::test]
async fn device_credentials_expire_and_are_bounded() {
    let t = TestPool::new().await;
    let clock = clock();
    with_owner(&t.store, &clock).await;
    let auth = auth_with(
        &t.store,
        &clock,
        AuthPolicy {
            max_devices: 2,
            ..AuthPolicy::default()
        },
    );
    let now = clock_ms(&clock);
    assert!(matches!(
        auth.create_device("past", Capability::ReadOnly, Some(now))
            .await,
        Err(AuthError::InvalidExpiry)
    ));
    for bad in ["", "  ", "tab\there"] {
        assert!(matches!(
            auth.create_device(bad, Capability::ReadOnly, None).await,
            Err(AuthError::InvalidLabel(_))
        ));
    }
    let short = auth
        .create_device("short", Capability::ReadWrite, Some(now + 1_000))
        .await
        .unwrap();
    let long = auth
        .create_device("long", Capability::ReadWrite, None)
        .await
        .unwrap();
    assert!(matches!(
        auth.create_device("third", Capability::ReadOnly, None)
            .await,
        Err(AuthError::TooManyDevices(2))
    ));
    assert!(auth.device(USER, &short.password.to_text()).await.is_ok());
    clock.advance(Duration::from_secs(1));
    invalid(auth.device(USER, &short.password.to_text()).await);
    // The expired credential no longer counts against the limit.
    auth.create_device("third", Capability::ReadOnly, None)
        .await
        .unwrap();
    auth.revoke_device(long.device.id).await.unwrap();
    // Ids are never reused, even after revocation.
    let fourth = auth
        .create_device("fourth", Capability::ReadOnly, None)
        .await
        .unwrap();
    assert_eq!(fourth.device.id.get(), 4);
}

#[tokio::test]
async fn a_password_reset_ends_every_session_and_device() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    let s1 = login(&auth).await;
    let s2 = login(&auth).await;
    let device = auth
        .create_device("laptop", Capability::ReadWrite, None)
        .await
        .unwrap();
    let report = auth
        .reset_password(&Password::new("a completely new passphrase").unwrap())
        .await
        .unwrap();
    assert_eq!((report.sessions_revoked, report.devices_revoked), (2, 1));
    assert!(!valid(&auth, &s1.token).await);
    assert!(!valid(&auth, &s2.token).await);
    invalid(auth.device(USER, &device.password.to_text()).await);
    invalid(auth.login(USER, &Password::attempt(PASSWORD)).await);
    auth.login(USER, &Password::attempt("a completely new passphrase"))
        .await
        .unwrap();
}

// ---------------------------------------------------------------- the commit fence

async fn staged(pool: &Pool) -> FileVersionId {
    pool.write(&[], 0, &mut &b""[..]).await.unwrap().version
}

#[tokio::test]
async fn commits_are_fenced_by_the_credential_inside_the_transaction() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    let keys = PoolKeys::new(
        cloude_pool::storage::format::KeyId::new(1),
        cloude_pool::storage::format::DataKey::from_bytes([1; 32]),
    );
    let (pool, _) = Pool::open(&t.store, keys, BackendSet::new(), PoolOptions::default())
        .await
        .unwrap();
    let rw = auth
        .create_device("laptop", Capability::ReadWrite, None)
        .await
        .unwrap();
    let ro = auth
        .create_device("phone", Capability::ReadOnly, None)
        .await
        .unwrap();
    let rw_grant = auth.device(USER, &rw.password.to_text()).await.unwrap();
    let ro_grant = auth.device(USER, &ro.password.to_text()).await.unwrap();

    let first = staged(&pool).await;
    pool.commit_fenced(first, &p("/f"), CommitPrecondition::Any, &rw_grant)
        .await
        .unwrap();

    let refused = staged(&pool).await;
    let result = pool
        .commit_fenced(refused, &p("/f"), CommitPrecondition::Any, &ro_grant)
        .await;
    assert!(
        matches!(result, Err(PoolError::Fenced(FenceRejected::ReadOnly))),
        "{result:?}"
    );

    // Revoked after the upload was authenticated, before its commit.
    let late = staged(&pool).await;
    auth.revoke_device(rw.device.id).await.unwrap();
    let result = pool
        .commit_fenced(late, &p("/f"), CommitPrecondition::Any, &rw_grant)
        .await;
    assert!(
        matches!(
            result,
            Err(PoolError::Fenced(FenceRejected::CredentialInvalid))
        ),
        "{result:?}"
    );
    assert!(!auth.still_valid(&rw_grant).await.unwrap());
    let node = t.ns.stat(&p("/f")).await.unwrap();
    assert_eq!(node.current_version, Some(first), "previous version kept");

    // An owner session fences the same way, including expiry.
    let session = login(&auth).await;
    let owner: Grant = auth.session(&session.token).await.unwrap();
    pool.commit_fenced(late, &p("/f"), CommitPrecondition::Any, &owner)
        .await
        .unwrap();
    // Logged out between the upload and its commit.
    let other = login(&auth).await;
    let other_grant = auth.session(&other.token).await.unwrap();
    let after_logout = staged(&pool).await;
    auth.logout(&other.token).await.unwrap();
    let result = pool
        .commit_fenced(
            after_logout,
            &p("/h"),
            CommitPrecondition::Any,
            &other_grant,
        )
        .await;
    assert!(matches!(
        result,
        Err(PoolError::Fenced(FenceRejected::CredentialInvalid))
    ));
    assert!(t.ns.stat(&p("/h")).await.is_err());

    let expired = staged(&pool).await;
    clock.advance(7 * DAY);
    let result = pool
        .commit_fenced(expired, &p("/g"), CommitPrecondition::Any, &owner)
        .await;
    assert!(matches!(
        result,
        Err(PoolError::Fenced(FenceRejected::CredentialInvalid))
    ));
    assert!(t.ns.stat(&p("/g")).await.is_err());
}

// ---------------------------------------------------------------- restore

#[tokio::test]
async fn a_restored_database_revokes_every_session_and_device() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    let session = login(&auth).await;
    let device = auth
        .create_device("laptop", Capability::ReadWrite, None)
        .await
        .unwrap();
    let (keys, recovery) = Keyring::new(&t.store).initialize().await.unwrap();
    let backups_dir = tempfile::tempdir().unwrap();
    let (backups, _) = Backups::open(&t.store, keys, BackendSet::new(), BackupOptions::default())
        .await
        .unwrap();
    backups
        .set_local_dir(Some(backups_dir.path()))
        .await
        .unwrap();
    backups.backup_now().await.unwrap();

    let target = tempfile::tempdir().unwrap();
    let lock = StateLock::acquire(&Config::new(target.path()).unwrap()).unwrap();
    let source = open_local_backup_dir(backups_dir.path()).await.unwrap();
    let (restored, _) = restore(lock, ReadConnections::default(), &recovery, &[source])
        .await
        .unwrap();
    let after = auth_with(&restored, &clock, AuthPolicy::default());
    assert!(!valid(&after, &session.token).await);
    invalid(after.device(USER, &device.password.to_text()).await);
    assert!(
        after
            .sessions()
            .await
            .unwrap()
            .iter()
            .all(|s| s.revoked.as_ref().is_some_and(|r| r.1 == "restore"))
    );
    assert_eq!(
        after.devices().await.unwrap()[0]
            .revoked
            .as_ref()
            .unwrap()
            .1,
        "restore"
    );
    // The owner logs in again with the same password and re-enrolls devices.
    let fresh = login(&after).await;
    assert!(valid(&after, &fresh.token).await);
    after
        .create_device("laptop again", Capability::ReadWrite, None)
        .await
        .unwrap();
    // The original pool is unaffected.
    assert!(valid(&auth, &session.token).await);
}

// ---------------------------------------------------------------- invariants

#[tokio::test]
async fn the_database_keeps_revocation_final_and_devices_permanent() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    let session = login(&auth).await;
    let device = auth
        .create_device("laptop", Capability::ReadOnly, None)
        .await
        .unwrap();
    auth.logout(&session.token).await.unwrap();
    auth.revoke_device(device.device.id).await.unwrap();
    let pool = raw_pool(&common::metadata_path(t.dir.path())).await;
    for sql in [
        "UPDATE sessions SET revoked_at_ms = NULL, revoked_reason = NULL",
        "UPDATE devices SET revoked_at_ms = NULL, revoked_reason = NULL",
        "UPDATE devices SET capability = 'read-write'",
        "UPDATE sessions SET absolute_expiry_ms = absolute_expiry_ms + 1",
        "DELETE FROM devices",
        "DELETE FROM owner",
    ] {
        let result = sqlx::query(sql).execute(&pool).await;
        assert!(result.is_err(), "{sql} was allowed");
    }
    pool.close().await;
    invalid(auth.device(USER, &device.password.to_text()).await);
}

#[tokio::test]
async fn debug_output_never_contains_secrets() {
    let t = TestPool::new().await;
    let clock = clock();
    let auth = with_owner(&t.store, &clock).await;
    let session = login(&auth).await;
    let device = auth
        .create_device("laptop", Capability::ReadWrite, None)
        .await
        .unwrap();
    let grant = auth.session(&session.token).await.unwrap();
    let token = session.token.to_text().to_string();
    let app = device.password.to_text().to_string();
    let secret_part = &app[app.rfind('-').unwrap() + 1..];
    let printed = format!(
        "{session:?} {device:?} {grant:?} {auth:?} {:?}",
        Password::attempt(PASSWORD)
    );
    assert!(!printed.contains(&token));
    assert!(!printed.contains(secret_part));
    assert!(!printed.contains(PASSWORD));
    assert!(!printed.contains(&session.token.csrf_token()));
}

#[test]
fn invalid_policies_are_refused() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let t = TestPool::new().await;
        let clock = clock();
        for policy in [
            AuthPolicy {
                session_idle: Duration::ZERO,
                ..AuthPolicy::default()
            },
            AuthPolicy {
                session_idle: 31 * DAY,
                ..AuthPolicy::default()
            },
            AuthPolicy {
                max_sessions: 0,
                ..AuthPolicy::default()
            },
            AuthPolicy {
                concurrent_hashes: 0,
                ..AuthPolicy::default()
            },
        ] {
            assert!(matches!(
                Auth::new(&t.store, Arc::clone(&clock) as Arc<dyn WallClock>, policy),
                Err(AuthError::InvalidPolicy(_))
            ));
        }
    });
}

// ---------------------------------------------------------------- binary

fn run_bin(args: &[&std::ffi::OsStr], stdin: &str) -> std::process::Output {
    use std::io::Write;
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_cloude_pool"))
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(stdin.as_bytes()).unwrap();
    drop(input);
    child.wait_with_output().unwrap()
}

#[tokio::test]
async fn the_binary_creates_the_owner_and_resets_the_password() {
    let state = tempfile::tempdir().unwrap();
    let s = state.path().as_os_str();
    let init: [&std::ffi::OsStr; 5] = [
        "init-owner".as_ref(),
        "--state-dir".as_ref(),
        s,
        "--username".as_ref(),
        USER.as_ref(),
    ];
    let reset: [&std::ffi::OsStr; 3] = ["reset-password".as_ref(), "--state-dir".as_ref(), s];

    let out = run_bin(&reset, &format!("{PASSWORD}\n{PASSWORD}\n"));
    assert!(!out.status.success(), "reset without an owner");
    let out = run_bin(&init, &format!("{PASSWORD}\nsomething else entirely\n"));
    assert!(!out.status.success(), "mismatched repeat accepted");
    let out = run_bin(&init, "short\nshort\n");
    assert!(!out.status.success(), "short password accepted");
    let out = run_bin(&init, &format!("{PASSWORD}\r\n{PASSWORD}\r\n"));
    assert!(out.status.success(), "{out:?}");
    let out = run_bin(&init, &format!("{PASSWORD}\n{PASSWORD}\n"));
    assert!(!out.status.success(), "second owner created");
    for stream in [&out.stdout, &out.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(PASSWORD));
    }

    let clock = clock();
    let session = {
        let (store, _) = common::open_at(state.path()).await;
        let auth = auth_with(&store, &clock, AuthPolicy::default());
        let session = login(&auth).await;
        store.close().await;
        session
    };
    let new = "another long passphrase";
    let out = run_bin(&reset, &format!("{new}\n{new}\n"));
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("ended 1 sessions"));
    let (store, _) = common::open_at(state.path()).await;
    let auth = auth_with(&store, &clock, AuthPolicy::default());
    assert!(!valid(&auth, &session.token).await);
    invalid(auth.login(USER, &Password::attempt(PASSWORD)).await);
    auth.login(USER, &Password::attempt(new)).await.unwrap();
}
