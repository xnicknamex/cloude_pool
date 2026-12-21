//! The backup page and scheduled backups through the router (M4-4, issue
//! #8). Runs are driven step by step through the daemon's handle, with
//! explicit times; destinations are local folders and a local account.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cloude_pool::auth::{Auth, AuthPolicy, Password};
use cloude_pool::backup::{BackupHandle, BackupOptions, Backups, Destination, RunOutcome, Trigger};
use cloude_pool::clock::{Clock, FakeClock, WallClock};
use cloude_pool::hosts::{LocalDiskConfig, Registry};
use cloude_pool::http::{AccountAdmin, LoginLimiter, LoginLimits, SESSION_COOKIE, router};
use cloude_pool::keys::Keyring;
use cloude_pool::plugins::PluginSet;
use cloude_pool::storage::pool::BackendSet;
use common::TestPool;
use tower::ServiceExt;

const START_MS: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;
const USER: &str = "owner";
const PASSWORD: &str = "correct horse battery staple";
const HOST: &str = "pool.test:8443";
const ORIGIN: &str = "https://pool.test:8443";

struct Server {
    _t: TestPool,
    _roots: tempfile::TempDir,
    router: Router,
    handle: Option<BackupHandle>,
    cookie: String,
    csrf: String,
    /// The local account's id.
    account: String,
}

struct Reply {
    status: StatusCode,
    text: String,
}

impl Server {
    /// One host with one local account. Without `keys`, as before
    /// `init-keys`: no backup service.
    async fn start(keys: bool) -> Self {
        let t = TestPool::new().await;
        let roots = tempfile::tempdir().unwrap();
        let registry = Registry::new(&t.store);
        let host = registry.create_host("h", "local").await.unwrap();
        let account = registry
            .add_localdisk_account(host.id, "a", LocalDiskConfig::new(roots.path()))
            .await
            .unwrap();
        let clock = Arc::new(FakeClock::new(START_MS as u64));
        let wall = Arc::clone(&clock) as Arc<dyn WallClock>;
        let auth = Auth::new(&t.store, Arc::clone(&wall), AuthPolicy::default()).unwrap();
        let password = Password::new(PASSWORD).unwrap();
        auth.create_owner(USER, &password).await.unwrap();
        let handle = if keys {
            let (keys, _) = Keyring::new(&t.store).initialize().await.unwrap();
            let set = BackendSet::open(&registry, &PluginSet::builtin())
                .await
                .unwrap();
            let (backups, _) = Backups::open(&t.store, keys, set, BackupOptions::default())
                .await
                .unwrap();
            Some(BackupHandle::new(backups))
        } else {
            None
        };
        let limiter = LoginLimiter::new(LoginLimits::default(), clock as Arc<dyn Clock>);
        let accounts = AccountAdmin::new(&t.store, PluginSet::builtin());
        let router = router(auth.clone(), wall, limiter, accounts, None, handle.clone());
        let session = auth.login(USER, &password).await.unwrap();
        Self {
            _t: t,
            _roots: roots,
            router,
            handle,
            cookie: format!("{SESSION_COOKIE}={}", *session.token.to_text()),
            csrf: session.token.csrf_token(),
            account: account.id.get().to_string(),
        }
    }

    fn handle(&self) -> &BackupHandle {
        self.handle.as_ref().unwrap()
    }

    async fn send(&self, request: Request<Body>) -> Reply {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        Reply {
            status,
            text: String::from_utf8(body.to_vec()).unwrap(),
        }
    }

    async fn page(&self) -> String {
        let reply = self
            .send(
                Request::get("/admin/backups")
                    .header(header::HOST, HOST)
                    .header(header::COOKIE, &self.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
        reply.text
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Reply {
        let mut fields = fields.to_vec();
        fields.push(("csrf", &self.csrf));
        self.send(
            Request::post(path)
                .header(header::HOST, HOST)
                .header(header::COOKIE, &self.cookie)
                .header(header::ORIGIN, ORIGIN)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(&fields).unwrap()))
                .unwrap(),
        )
        .await
    }

    async fn save(&self, fields: &[(&str, &str)]) -> Reply {
        self.post("/admin/backups/settings", fields).await
    }
}

/// Gate: settings changed in the page are what the next checkpoint uses.
#[tokio::test]
async fn settings_changed_in_the_page_are_what_the_next_checkpoint_uses() {
    let server = Server::start(true).await;
    let page = server.page().await;
    for expected in [
        "none: no checkpoint is complete yet",
        "off: no folder and no accounts are chosen",
        r#"<option value="1440" selected>daily</option>"#,
        r#"name="keep_last" value="7""#,
        "No backup has run yet.",
    ] {
        assert!(page.contains(expected), "{expected}: {page}");
    }
    let off = server.post("/admin/backups/run", &[]).await;
    assert_eq!(off.status, StatusCode::CONFLICT, "{}", off.text);

    // A folder: the next checkpoint goes there.
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().canonicalize().unwrap();
    let dir = dir.to_str().unwrap();
    let saved = server
        .save(&[("local_dir", dir), ("keep_last", "2"), ("schedule", "60")])
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.text);
    let page = server.page().await;
    assert!(
        page.contains(&format!(r#"name="local_dir" value="{dir}""#)),
        "{page}"
    );
    assert!(page.contains(r#"<option value="60" selected>every hour</option>"#));
    let asked = server.post("/admin/backups/run", &[]).await;
    assert_eq!(asked.status, StatusCode::SEE_OTHER, "{}", asked.text);
    assert!(
        server
            .page()
            .await
            .contains("A backup is running or about to start")
    );
    let run = server.handle().step(START_MS).await.unwrap().unwrap();
    assert_eq!(
        (run.trigger, run.outcome),
        (Trigger::Manual, RunOutcome::Complete)
    );
    let page = server.page().await;
    assert!(!page.contains("A backup is running"), "{page}");
    assert!(page.contains("checkpoint 1, "), "{page}");
    assert!(page.contains(&format!("folder {dir}: stored")), "{page}");
    assert!(page.contains("<td>manual</td><td>complete</td>"), "{page}");

    // The account instead of the folder: the next checkpoint follows.
    let account = server.account.clone();
    let saved = server
        .save(&[
            ("local_dir", ""),
            ("account", &account),
            ("keep_last", "2"),
            ("schedule", ""),
        ])
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.text);
    server.handle().request();
    server
        .handle()
        .step(START_MS + MINUTE)
        .await
        .unwrap()
        .unwrap();
    let checkpoints = server.handle().backups().checkpoints(10).await.unwrap();
    assert_eq!(checkpoints[0].seq, 2);
    let copies = &checkpoints[0].copies;
    assert_eq!(copies.len(), 1);
    assert!(matches!(copies[0].destination, Destination::Account(_)));
    let page = server.page().await;
    assert!(page.contains("account a on h: stored"), "{page}");
    assert!(
        page.contains(r#"<option value="" selected>off</option>"#),
        "{page}"
    );
    let checked = format!(r#"value="{account}" checked> account a on h"#);
    assert!(page.contains(&checked), "{page}");

    // Keep two: the third checkpoint retires the first.
    server.handle().request();
    server
        .handle()
        .step(START_MS + 2 * MINUTE)
        .await
        .unwrap()
        .unwrap();
    let states: Vec<_> = server
        .handle()
        .backups()
        .checkpoints(10)
        .await
        .unwrap()
        .into_iter()
        .map(|c| (c.seq, c.state))
        .collect();
    assert_eq!(
        states,
        [
            (3, "complete".into()),
            (2, "complete".into()),
            (1, "retired".into())
        ]
    );

    // A refused save changes nothing, not even the valid fields.
    for (fields, status) in [
        (
            vec![("local_dir", "relative"), ("keep_last", "3")],
            StatusCode::BAD_REQUEST,
        ),
        (vec![("keep_last", "0")], StatusCode::BAD_REQUEST),
        (
            vec![("keep_last", "3"), ("schedule", "5")],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![("keep_last", "3"), ("account", "99")],
            StatusCode::CONFLICT,
        ),
        (vec![("keep_last", "x")], StatusCode::BAD_REQUEST),
    ] {
        let reply = server.save(&fields).await;
        assert_eq!(reply.status, status, "{fields:?}: {}", reply.text);
    }
    let settings = server.handle().backups().settings().await.unwrap();
    assert_eq!(settings.keep_last, 2);
    assert_eq!(settings.accounts.len(), 1);
}

/// Gate: a scheduled run that cannot reach a destination is reported, not
/// silent: in the run record, on the page, and in the checkpoint's copies.
#[tokio::test]
async fn a_scheduled_run_that_cannot_reach_a_destination_is_reported() {
    let server = Server::start(true).await;
    let handle = server.handle();
    let folder = tempfile::tempdir().unwrap();
    let dir = folder.path().canonicalize().unwrap();
    let dir = dir.to_str().unwrap().to_owned();
    let account = server.account.clone();
    let fields = [
        ("local_dir", dir.as_str()),
        ("account", &account),
        ("keep_last", "7"),
        ("schedule", "60"),
    ];
    assert_eq!(server.save(&fields).await.status, StatusCode::SEE_OTHER);

    // Due at once, then not before the interval has passed.
    let run = handle.step(START_MS).await.unwrap().unwrap();
    assert_eq!(
        (run.trigger, run.outcome),
        (Trigger::Scheduled, RunOutcome::Complete)
    );
    assert_eq!(handle.step(START_MS + 59 * MINUTE).await.unwrap(), None);

    // The folder is gone: the account still gets the checkpoint.
    drop(folder);
    let run = handle.step(START_MS + 60 * MINUTE).await.unwrap().unwrap();
    assert_eq!(
        (run.trigger, run.outcome),
        (Trigger::Scheduled, RunOutcome::Partial)
    );
    assert!(
        run.detail.starts_with(&format!("folder {dir}: ")),
        "{}",
        run.detail
    );
    let page = server.page().await;
    assert!(
        page.contains(
            r#"<td>scheduled</td><td class="warn">partial</td><td class="num">2</td><td>folder "#
        ),
        "{page}"
    );
    assert!(
        page.contains(&format!(
            r#"<span class="warn">folder {dir}: absent</span>"#
        )) || page.contains(&format!(
            r#"<span class="warn">folder {dir}: planned</span>"#
        )),
        "{page}"
    );

    // Only the missing folder: nothing is stored, and it says so.
    let other = tempfile::tempdir().unwrap();
    let other_dir = other.path().canonicalize().unwrap();
    let other_dir = other_dir.to_str().unwrap().to_owned();
    let fields = [
        ("local_dir", other_dir.as_str()),
        ("keep_last", "7"),
        ("schedule", "60"),
    ];
    assert_eq!(server.save(&fields).await.status, StatusCode::SEE_OTHER);
    drop(other);
    let run = handle.step(START_MS + 120 * MINUTE).await.unwrap().unwrap();
    assert_eq!(run.outcome, RunOutcome::Failed);
    let page = server.page().await;
    assert!(page.contains(r#"<td class="warn">failed</td>"#), "{page}");
    assert!(
        page.contains("checkpoint 2, "),
        "the recovery point stays: {page}"
    );

    // No schedule: never due.
    let fields = [("local_dir", ""), ("account", &account), ("keep_last", "7")];
    assert_eq!(server.save(&fields).await.status, StatusCode::SEE_OTHER);
    assert_eq!(
        handle.step(START_MS + 100_000 * MINUTE).await.unwrap(),
        None
    );
}

/// Before `init-keys` there is no backup service to configure.
#[tokio::test]
async fn without_a_data_key_the_page_says_so() {
    let server = Server::start(false).await;
    let reply = server
        .send(
            Request::get("/admin/backups")
                .header(header::HOST, HOST)
                .header(header::COOKIE, &server.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
    assert!(reply.text.contains("init-keys"));
    let run = server.post("/admin/backups/run", &[]).await;
    assert_eq!(run.status, StatusCode::NOT_IMPLEMENTED);
}

/// The run record keeps the newest 100 runs only.
#[tokio::test]
async fn the_run_record_is_bounded() {
    let server = Server::start(true).await;
    let missing = tempfile::tempdir().unwrap();
    let dir = missing.path().canonicalize().unwrap();
    let fields = [("local_dir", dir.to_str().unwrap()), ("keep_last", "1")];
    assert_eq!(server.save(&fields).await.status, StatusCode::SEE_OTHER);
    // Failed runs are cheap: the folder is gone.
    drop(missing);
    for i in 0..103 {
        server.handle().request();
        let run = server.handle().step(START_MS + i).await.unwrap().unwrap();
        assert_eq!(run.outcome, RunOutcome::Failed);
    }
    let runs = server.handle().backups().runs(1000).await.unwrap();
    assert_eq!(runs.len(), 100);
    assert_eq!(runs[0].started_at_ms, START_MS + 102);
    assert_eq!(runs[99].started_at_ms, START_MS + 3);
}
