//! Host and account administration through the router (M4-3, issue #7):
//! pages built from plugin descriptors, accounts added after `validate`
//! and opened at the next start, lifecycle, availability reasons, and the
//! explicit "check account". No network: accounts are local folders.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cloude_pool::auth::{Auth, AuthPolicy, Password};
use cloude_pool::clock::{Clock, FakeClock, WallClock};
use cloude_pool::hosts::{Lifecycle, Registry};
use cloude_pool::http::dav::{Dav, DavOptions};
use cloude_pool::http::{AccountAdmin, LoginLimiter, LoginLimits, SESSION_COOKIE, router};
use cloude_pool::mirrors::Mirrors;
use cloude_pool::plugins::PluginSet;
use cloude_pool::secrets::SecretVault;
use cloude_pool::storage::format::{DataKey, KeyId};
use cloude_pool::storage::pool::{BackendSet, Pool, PoolKeys, PoolOptions};
use common::TestPool;
use common::plugin::{FORM, IDENTIFIED, QUIET, QUIET_CALLS, TOKEN};
use tower::ServiceExt;

const START_MS: u64 = 1_800_000_000_000;
const USER: &str = "owner";
const PASSWORD: &str = "correct horse battery staple";
const HOST: &str = "pool.test:8443";
const ORIGIN: &str = "https://pool.test:8443";

fn plugins(extra: &[&'static dyn cloude_pool::plugins::BackendPlugin]) -> PluginSet {
    let mut set = PluginSet::builtin();
    for &plugin in extra {
        set.add(plugin);
    }
    set
}

/// The router as `serve` builds it, with a signed-in owner. Without `key`,
/// no account is opened, as before `init-keys`.
struct Server {
    router: Router,
    cookie: String,
    csrf: String,
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    text: String,
}

impl Server {
    async fn start(t: &TestPool, plugins: PluginSet, key: bool) -> Self {
        let clock = Arc::new(FakeClock::new(START_MS));
        let wall = Arc::clone(&clock) as Arc<dyn WallClock>;
        let auth = Auth::new(&t.store, Arc::clone(&wall), AuthPolicy::default()).unwrap();
        let password = Password::new(PASSWORD).unwrap();
        if auth.owner().await.unwrap().is_none() {
            auth.create_owner(USER, &password).await.unwrap();
        }
        let mut accounts = AccountAdmin::new(&t.store, plugins.clone());
        let dav = if key {
            let keys = PoolKeys::new(KeyId::new(1), DataKey::from_bytes([7; 32]));
            let vault = Arc::new(SecretVault::open(&t.store, &keys).await.unwrap());
            accounts = accounts.with_secrets(Arc::clone(&vault));
            let registry = Registry::new(&t.store).with_secrets(vault);
            let set = BackendSet::open(&registry, &plugins).await.unwrap();
            let (pool, _) = Pool::open_with_clock(
                &t.store,
                keys,
                set,
                PoolOptions::default(),
                Arc::clone(&wall),
            )
            .await
            .unwrap();
            let dav = Dav::new(&t.store, pool, Arc::clone(&wall), DavOptions::default());
            let mirrors = Mirrors::open(&t.store, dav.shared_pool()).await.unwrap();
            Some((dav, Arc::new(mirrors)))
        } else {
            None
        };
        let limiter = LoginLimiter::new(LoginLimits::default(), clock as Arc<dyn Clock>);
        let router = router(auth.clone(), wall, limiter, accounts, dav, None);
        let session = auth.login(USER, &password).await.unwrap();
        Self {
            router,
            cookie: format!("{SESSION_COOKIE}={}", *session.token.to_text()),
            csrf: session.token.csrf_token(),
        }
    }

    async fn send(&self, request: Request<Body>) -> Reply {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let location = response
            .headers()
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap().to_owned());
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        Reply {
            status,
            location,
            text: String::from_utf8(body.to_vec()).unwrap(),
        }
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(
            Request::get(path)
                .header(header::HOST, HOST)
                .header(header::COOKIE, &self.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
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

    /// Creates a host and returns its page's path.
    async fn host(&self, label: &str) -> String {
        let made = self
            .post(
                "/admin/hosts",
                &[("label", label), ("failure_domain", "local")],
            )
            .await;
        assert_eq!(made.status, StatusCode::SEE_OTHER, "{}", made.text);
        made.location.unwrap()
    }
}

/// Gate: a plugin in the build creates no account and is never asked
/// anything (neither `validate` nor `open`) until the owner adds one.
#[tokio::test]
async fn installing_a_plugin_creates_no_account_and_sends_no_traffic() {
    let t = TestPool::new().await;
    let server = Server::start(&t, plugins(&[&QUIET]), true).await;
    let hosts = server.get("/admin/hosts").await;
    assert_eq!(hosts.status, StatusCode::OK);
    assert!(
        hosts.text.contains("<td>test.quiet</td><td>1</td>"),
        "{}",
        hosts.text
    );
    assert!(
        hosts
            .text
            .contains("creates no account and sends no traffic")
    );
    assert!(hosts.text.contains("No hosts yet."));
    let host = server.host("h").await;
    let page = server.get(&host).await.text;
    assert!(page.contains("No accounts yet."), "{page}");
    assert!(page.contains("/add/test.quiet\">Test quiet</a>"), "{page}");
    let form = server.get(&format!("{host}/add/test.quiet")).await;
    assert_eq!(form.status, StatusCode::OK);
    let registry = Registry::new(&t.store);
    let id = registry.hosts().await.unwrap()[0].id;
    assert!(registry.accounts(id).await.unwrap().is_empty());
    assert_eq!(QUIET_CALLS.load(Ordering::SeqCst), 0);
}

/// Gate: a test plugin's fields render from its descriptor and are checked
/// by its own `validate`, with no core code naming it. The account is
/// stored and opened at once.
#[tokio::test]
async fn a_test_plugins_fields_render_and_validate_without_core_changes() {
    let t = TestPool::new().await;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().to_str().unwrap().to_owned();
    let server = Server::start(&t, plugins(&[&FORM]), true).await;
    let host = server.host("h").await;
    let add = format!("{host}/add/test.form");

    let form = server.get(&add).await.text;
    for expected in [
        "<h1>New Test form account</h1>",
        "Every field kind.",
        r#"Folder (required)"#,
        r#"<input name="f.path" value="" required>"#,
        "Where the objects go. Fixed once the account exists.",
        r#"<select name="f.region" required><option value=""></option><option>eu</option><option>us</option></select>"#,
        r#"<input name="f.parts" value="" inputmode="numeric">"#,
        r#"<select name="f.fast"><option value=""></option><option>true</option><option>false</option></select>"#,
        r#"<input name="f.note" value="">"#,
    ] {
        assert!(form.contains(expected), "{expected}: {form}");
    }

    // Every bad value is reported at its field; the values come back.
    let bad = server
        .post(
            &add,
            &[
                ("account_label", "a<1>"),
                ("f.path", "relative"),
                ("f.region", "mars"),
                ("f.parts", "11"),
                ("f.fast", "maybe"),
                ("f.extra", "x"),
            ],
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{}", bad.text);
    for expected in [
        "Folder: must be an absolute path",
        "Region: must be one of eu, us",
        "Parts: must be from 1 to 10",
        "Fast: must be true or false",
        "extra: unknown field",
        r#"<input name="f.path" value="relative" required>"#,
        r#"<input name="f.parts" value="11" inputmode="numeric">"#,
        r#"value="a&#60;1&#62;""#,
    ] {
        assert!(bad.text.contains(expected), "{expected}: {}", bad.text);
    }
    // A valid choice is kept when another field is refused.
    let kept = server
        .post(
            &add,
            &[("account_label", "a"), ("f.path", "x"), ("f.region", "us")],
        )
        .await;
    assert_eq!(kept.status, StatusCode::BAD_REQUEST);
    assert!(
        kept.text
            .contains("<option>eu</option><option selected>us</option>"),
        "{}",
        kept.text
    );
    let fields = [
        ("account_label", "first"),
        ("f.path", path.as_str()),
        ("f.region", "eu"),
        ("f.parts", "3"),
        ("f.fast", "true"),
        ("f.note", ""),
    ];
    let added = server.post(&add, &fields).await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.text);
    assert_eq!(added.location.as_deref(), Some(host.as_str()));
    let page = server.get(&host).await.text;
    for expected in [
        "<td>first</td><td>test.form 1</td>",
        &format!("<td>eu:{path}</td><td>not needed</td><td class=\"num\">1</td><td>active</td>"),
        "opened in this run",
        "not checked yet",
    ] {
        assert!(page.contains(expected), "{expected}: {page}");
    }
    // One storage, one account; one label per host.
    let mut second = fields;
    second[0] = ("account_label", "second");
    let again = server.post(&add, &second).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.text);
    assert!(
        again.text.contains("already uses this storage"),
        "{}",
        again.text
    );
    let mut us = fields;
    us[2] = ("f.region", "us");
    let same_label = server.post(&add, &us).await;
    assert_eq!(same_label.status, StatusCode::CONFLICT);
    assert!(
        same_label
            .text
            .contains("already has an account with this label")
    );

    // It is opened without a restart, and a check records its capacity.
    assert!(page.contains("/check\""), "{page}");
    let checked = server.post("/admin/accounts/1/check", &[]).await;
    assert_eq!(checked.status, StatusCode::SEE_OTHER, "{}", checked.text);
    let page = server.get(&host).await.text;
    assert!(
        page.contains("0 of 1073741824 bytes, 0 of 1000 objects, largest object 1048576; checked"),
        "{page}"
    );
}

/// Localdisk accounts come from the same form and keep their root checks.
#[tokio::test]
async fn localdisk_accounts_from_the_form_keep_their_root_protection() {
    let t = TestPool::new().await;
    let roots = tempfile::tempdir().unwrap();
    let outer = roots.path().to_str().unwrap().to_owned();
    std::fs::create_dir(roots.path().join("inner")).unwrap();
    let inner = format!("{outer}/inner");
    let server = Server::start(&t, PluginSet::builtin(), true).await;
    let host = server.host("h").await;
    let add = format!("{host}/add/localdisk");
    let form = server.get(&add).await.text;
    assert!(form.contains(r#"name="f.quota_bytes""#), "{form}");
    let added = server
        .post(
            &add,
            &[
                ("account_label", "a"),
                ("f.root", &outer),
                ("f.quota_bytes", "1000"),
            ],
        )
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.text);
    let nested = server
        .post(&add, &[("account_label", "b"), ("f.root", &inner)])
        .await;
    assert_eq!(nested.status, StatusCode::CONFLICT, "{}", nested.text);
    assert!(
        nested.text.contains("overlaps the root of account"),
        "{}",
        nested.text
    );
    let state = t.dir.path().to_str().unwrap();
    let inside = server
        .post(&add, &[("account_label", "c"), ("f.root", state)])
        .await;
    assert_eq!(inside.status, StatusCode::CONFLICT, "{}", inside.text);
    assert!(inside.text.contains("overlaps the state directory"));
    let registry = Registry::new(&t.store);
    let id = registry.hosts().await.unwrap()[0].id;
    let accounts = registry.accounts(id).await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].backend.plugin_id(), "localdisk");
}

/// An account of a plugin missing from this build stays listed with its
/// reason; only its lifecycle can change, and it cannot be checked.
#[tokio::test]
async fn accounts_of_missing_plugins_stay_listed_and_only_lifecycle_changes() {
    let t = TestPool::new().await;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().to_str().unwrap();
    let server = Server::start(&t, plugins(&[&FORM]), true).await;
    let host = server.host("h").await;
    let fields = [("account_label", "a"), ("f.path", path), ("f.region", "eu")];
    let added = server.post(&format!("{host}/add/test.form"), &fields).await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.text);
    drop(server);
    let t = t.restart().await;
    let server = Server::start(&t, PluginSet::builtin(), true).await;
    let page = server.get(&host).await.text;
    for expected in [
        r#"<td class="warn">test.form (not in this build)</td>"#,
        &format!("<td>eu:{path}</td>"),
        r#"unavailable: plugin &#34;test.form&#34; is not in this build"#,
        "/admin/accounts/1/disable",
    ] {
        assert!(page.contains(expected), "{expected}: {page}");
    }
    assert!(!page.contains("/check\""), "{page}");
    assert!(!page.contains("/add/test.form"), "{page}");
    let form = server.get(&format!("{host}/add/test.form")).await;
    assert_eq!(form.status, StatusCode::NOT_FOUND);
    let check = server.post("/admin/accounts/1/check", &[]).await;
    assert_eq!(check.status, StatusCode::CONFLICT, "{}", check.text);

    drop(server);

    // Compiled but disabled for this run: listed with that reason, and no
    // new account of it can be added.
    let t = t.restart().await;
    let mut set = plugins(&[&FORM]);
    set.enable_only(&["localdisk"]).unwrap();
    let server = Server::start(&t, set, true).await;
    let page = server.get(&host).await.text;
    assert!(page.contains("test.form (disabled in this run)"), "{page}");
    assert!(
        page.contains("unavailable: plugin &#34;test.form&#34; is disabled"),
        "{page}"
    );
    assert!(!page.contains("/add/test.form"), "{page}");
    let form = server.get(&format!("{host}/add/test.form")).await;
    assert_eq!(form.status, StatusCode::NOT_FOUND);
    let post = server.post(&format!("{host}/add/test.form"), &fields).await;
    assert_eq!(post.status, StatusCode::NOT_FOUND);

    let disabled = server.post("/admin/accounts/1/disable", &[]).await;
    assert_eq!(disabled.status, StatusCode::SEE_OTHER, "{}", disabled.text);
    let registry = Registry::new(&t.store);
    let account = registry.account(cloude_pool::hosts::AccountId::new(1));
    assert_eq!(account.await.unwrap().lifecycle, Lifecycle::Disabled);
    let page = server.get(&host).await.text;
    assert!(page.contains("<td>disabled</td>"), "{page}");
    assert!(page.contains("/admin/accounts/1/enable"), "{page}");
    let enabled = server.post("/admin/accounts/1/enable", &[]).await;
    assert_eq!(enabled.status, StatusCode::SEE_OTHER);
    let unknown = server.post("/admin/accounts/1/remove", &[]).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
}

/// An account whose plugin needs a provider account gets no data until a
/// check confirms one.
#[tokio::test]
async fn a_check_confirms_the_provider_account() {
    let t = TestPool::new().await;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().to_str().unwrap();
    let server = Server::start(&t, plugins(&[&IDENTIFIED]), true).await;
    let host = server.host("h").await;
    let fields = [("account_label", "a"), ("f.root", path)];
    let added = server
        .post(&format!("{host}/add/test.identified"), &fields)
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.text);
    drop(server);

    // Opened, but the provider reports no account: refused, still unconfirmed.
    let t = t.restart().await;
    let server = Server::start(&t, plugins(&[&IDENTIFIED]), true).await;
    let page = server.get(&host).await.text;
    assert!(page.contains("<td>not confirmed</td>"), "{page}");
    assert!(page.contains("no data until its provider account is confirmed"));
    let refused = server.post("/admin/accounts/1/check", &[]).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text);
    assert!(refused.text.contains("reports no provider account"));
    drop(server);

    std::fs::write(folder.path().join("provider-account"), "user@example").unwrap();
    let t = t.restart().await;
    let server = Server::start(&t, plugins(&[&IDENTIFIED]), true).await;
    let checked = server.post("/admin/accounts/1/check", &[]).await;
    assert_eq!(checked.status, StatusCode::SEE_OTHER, "{}", checked.text);
    let page = server.get(&host).await.text;
    assert!(page.contains("<td>user@example</td>"), "{page}");
    assert!(page.contains("opened in this run"), "{page}");
}

/// Before `init-keys` nothing is opened: accounts can be added, not checked.
#[tokio::test]
async fn without_a_data_key_accounts_are_added_but_not_opened() {
    let t = TestPool::new().await;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().to_str().unwrap();
    let server = Server::start(&t, PluginSet::builtin(), false).await;
    let host = server.host("h").await;
    let added = server
        .post(
            &format!("{host}/add/localdisk"),
            &[("account_label", "a"), ("f.root", path)],
        )
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.text);
    let page = server.get(&host).await.text;
    assert!(page.contains("No data key yet"), "{page}");
    assert!(page.contains("not opened: no data key yet"), "{page}");
    let check = server.post("/admin/accounts/1/check", &[]).await;
    assert_eq!(check.status, StatusCode::CONFLICT);
    let bad_host = server.get("/admin/hosts/99").await;
    assert_eq!(bad_host.status, StatusCode::NOT_FOUND);
    let duplicate = server
        .post(
            "/admin/hosts",
            &[("label", "H"), ("failure_domain", "local")],
        )
        .await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT, "{}", duplicate.text);
}

/// Settings of a running account change through its page; its location and
/// label are not offered, and refused settings change nothing.
#[tokio::test]
async fn settings_change_without_a_restart() {
    let t = TestPool::new().await;
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().to_str().unwrap().to_owned();
    let server = Server::start(&t, PluginSet::builtin(), true).await;
    let host = server.host("h").await;
    let added = server
        .post(
            &format!("{host}/add/localdisk"),
            &[
                ("account_label", "a"),
                ("f.root", &root),
                ("f.quota_bytes", "1000"),
            ],
        )
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.text);
    let href = "/admin/accounts/1/settings";
    assert!(server.get(&host).await.text.contains(href));
    let form = server.get(href).await.text;
    assert!(
        form.contains(r#"name="f.quota_bytes" value="1000""#),
        "{form}"
    );
    assert!(!form.contains("f.root") && !form.contains("account_label"));

    for (field, value) in [("f.quota_bytes", "many"), ("f.root", "/elsewhere")] {
        let bad = server.post(href, &[(field, value)]).await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{field}");
    }
    let saved = server.post(href, &[("f.quota_bytes", "5000")]).await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.text);
    let checked = server.post("/admin/accounts/1/check", &[]).await;
    assert_eq!(checked.status, StatusCode::SEE_OTHER, "{}", checked.text);
    let page = server.get(&host).await.text;
    assert!(page.contains("0 of 5000 bytes"), "{page}");
    let none = server.get("/admin/accounts/9/settings").await;
    assert_eq!(none.status, StatusCode::NOT_FOUND);
}

/// Gate of M6-3: a credential goes in through its own page, is tried before
/// it is stored, and never comes back out.
#[tokio::test]
async fn logging_in_again_stores_only_a_working_credential_of_the_same_account() {
    let t = TestPool::new().await;
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().to_str().unwrap().to_owned();
    let valid = |tokens: &str| std::fs::write(folder.path().join("valid"), tokens).unwrap();
    valid("alice:one\nbob:one");
    let server = Server::start(&t, plugins(&[&TOKEN]), true).await;
    let host = server.host("h").await;
    let add = format!("{host}/add/test.token");
    let form = server.get(&add).await.text;
    let input = r#"<input type="password" autocomplete="off" name="f.token" required>"#;
    assert!(form.contains(input), "{form}");
    // A refused form does not give the secret back.
    let bad = server
        .post(
            &add,
            &[
                ("account_label", ""),
                ("f.root", &root),
                ("f.token", "alice:one"),
            ],
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert!(!bad.text.contains("alice:one"), "{}", bad.text);
    let added = server
        .post(
            &add,
            &[
                ("account_label", "a"),
                ("f.root", &root),
                ("f.token", "alice:one"),
            ],
        )
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.text);
    let checked = server.post("/admin/accounts/1/check", &[]).await;
    assert_eq!(checked.status, StatusCode::SEE_OTHER, "{}", checked.text);

    let login = "/admin/accounts/1/login";
    let page = server.get(&host).await.text;
    assert!(
        page.contains(login) && page.contains("<td>alice</td>"),
        "{page}"
    );
    valid("alice:two\nbob:one");
    for (token, why) in [
        ("bob:one", "another provider account"),
        ("alice:old", "authentication expired"),
        ("", "Token: required"),
    ] {
        let refused = server.post(login, &[("f.token", token)]).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{token}");
        assert!(refused.text.contains(why), "{token}: {}", refused.text);
        assert!(token.is_empty() || !refused.text.contains(token));
    }
    // Still the old one, which the provider no longer takes.
    let checked = server.post("/admin/accounts/1/check", &[]).await;
    assert_eq!(checked.status, StatusCode::BAD_GATEWAY);
    let saved = server.post(login, &[("f.token", "alice:two")]).await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.text);
    let checked = server.post("/admin/accounts/1/check", &[]).await;
    assert_eq!(checked.status, StatusCode::SEE_OTHER, "{}", checked.text);
    for path in [host.as_str(), login, "/admin/accounts/1/settings"] {
        let page = server.get(path).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(!page.text.contains("alice:"), "{path}: {}", page.text);
    }
    // The settings page neither shows nor takes it.
    let sneaked = server
        .post("/admin/accounts/1/settings", &[("f.token", "bob:one")])
        .await;
    assert_eq!(sneaked.status, StatusCode::BAD_REQUEST);
}
