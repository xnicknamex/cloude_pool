//! The HTTP application without a network: default-deny routing, login and
//! session cookies, CSRF and Origin checks, device Basic authentication and
//! capabilities on every DAV method, and security headers. Requests go
//! straight into the router; time is a fake wall clock.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use base64::Engine;
use cloude_pool::auth::{Auth, AuthPolicy, Capability, Password, SessionToken};
use cloude_pool::clock::{Clock, FakeClock, WallClock};
use cloude_pool::http::{
    CSRF_HEADER, ClientAddr, LoginLimiter, LoginLimits, SESSION_COOKIE, router,
};
use common::TestPool;
use tower::ServiceExt;

const START_MS: u64 = 1_800_000_000_000;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const USER: &str = "owner";
const PASSWORD: &str = "correct horse battery staple";
const HOST: &str = "pool.test:8443";
const ORIGIN: &str = "https://pool.test:8443";

const DAV_METHODS: [&str; 13] = [
    "GET",
    "HEAD",
    "OPTIONS",
    "PROPFIND",
    "PUT",
    "DELETE",
    "MKCOL",
    "MOVE",
    "COPY",
    "PROPPATCH",
    "LOCK",
    "UNLOCK",
    "POST",
];
const DAV_READS: [&str; 4] = ["GET", "HEAD", "OPTIONS", "PROPFIND"];

struct App {
    _t: TestPool,
    clock: Arc<FakeClock>,
    auth: Auth,
    router: Router,
}

async fn app() -> App {
    app_with(LoginLimits::default()).await
}

async fn app_with(limits: LoginLimits) -> App {
    let t = TestPool::new().await;
    let clock = Arc::new(FakeClock::new(START_MS));
    let wall = Arc::clone(&clock) as Arc<dyn WallClock>;
    let auth = Auth::new(&t.store, Arc::clone(&wall), AuthPolicy::default()).unwrap();
    auth.create_owner(USER, &Password::new(PASSWORD).unwrap())
        .await
        .unwrap();
    let limiter = LoginLimiter::new(limits, Arc::clone(&clock) as Arc<dyn Clock>);
    let router = router(
        auth.clone(),
        wall,
        limiter,
        cloude_pool::http::AccountAdmin::new(&t.store, cloude_pool::plugins::PluginSet::builtin()),
        None,
        None,
    );
    App {
        _t: t,
        clock,
        auth,
        router,
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn location(&self) -> Option<&str> {
        self.headers
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap())
    }

    fn set_cookie(&self) -> Option<&str> {
        self.headers
            .get(header::SET_COOKIE)
            .map(|v| v.to_str().unwrap())
    }
}

fn request(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path)
        .header(header::HOST, HOST)
}

async fn send(app: &App, request: Request<Body>) -> Reply {
    let response = app.router.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let reply = Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    };
    assert_security_headers(&reply);
    reply
}

fn assert_security_headers(reply: &Reply) {
    for (name, value) in [
        ("strict-transport-security", "max-age=31536000"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "same-origin"),
        ("cache-control", "no-store"),
    ] {
        assert_eq!(
            reply.headers.get(name).map(|v| v.to_str().unwrap()),
            Some(value),
            "{name} on a {} response",
            reply.status
        );
    }
    let csp = reply.headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("default-src 'none'"), "{csp}");
    // Styles from this origin only; no script source at all.
    assert!(csp.contains("style-src 'self';"), "{csp}");
    assert!(
        !csp.contains("script-src") && !csp.contains("unsafe"),
        "{csp}"
    );
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    assert!(!reply.headers.contains_key("access-control-allow-origin"));
}

fn form(fields: &[(&str, &str)]) -> Body {
    Body::from(serde_urlencoded::to_string(fields).unwrap())
}

async fn post_login(app: &App, user: &str, password: &str, cookie: Option<&str>) -> Reply {
    let mut builder = request("POST", "/login")
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, format!("{SESSION_COOKIE}={cookie}"));
    }
    send(
        app,
        builder
            .body(form(&[("username", user), ("password", password)]))
            .unwrap(),
    )
    .await
}

/// Logs in through the router; returns the cookie value and its CSRF token.
async fn login(app: &App) -> (String, String) {
    let reply = post_login(app, USER, PASSWORD, None).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let cookie = reply.set_cookie().unwrap();
    let value = cookie
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let csrf = SessionToken::parse(&value).unwrap().csrf_token();
    (value, csrf)
}

fn cookie(value: &str) -> String {
    format!("{SESSION_COOKIE}={value}")
}

/// A POSTed admin form with the session cookie, from our own origin.
async fn admin_post(app: &App, path: &str, session: &str, fields: &[(&str, &str)]) -> Reply {
    send(
        app,
        request("POST", path)
            .header(header::COOKIE, cookie(session))
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form(fields))
            .unwrap(),
    )
    .await
}

fn basic(user: &str, password: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

async fn device(app: &App, capability: Capability) -> String {
    let created = app
        .auth
        .create_device("laptop", capability, None)
        .await
        .unwrap();
    created.password.to_text().to_string()
}

async fn dav(app: &App, method: &str, path: &str, authorization: Option<&str>) -> Reply {
    let mut builder = request(method, path);
    if let Some(value) = authorization {
        builder = builder.header(header::AUTHORIZATION, value);
    }
    send(app, builder.body(Body::empty()).unwrap()).await
}

fn assert_challenge(reply: &Reply, context: &str) {
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{context}");
    let challenge = reply.headers[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(
        challenge.starts_with("Basic realm="),
        "{context}: {challenge}"
    );
    assert!(reply.location().is_none(), "{context}: redirected");
}

// ---------------------------------------------------------------- public

#[tokio::test]
async fn public_routes_reveal_nothing_and_everything_else_is_denied() {
    let app = app().await;
    let page = send(&app, request("GET", "/login").body(Body::empty()).unwrap()).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("action=\"/login\""));
    assert!(!page.body.contains(USER), "login page names the owner");
    assert_eq!(
        page.headers[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );

    // The one stylesheet is public (the login page uses it); pages carry no
    // scripts and load nothing from elsewhere.
    assert!(
        page.body
            .contains(r#"<link rel="stylesheet" href="/static/admin.css">"#)
    );
    assert!(!page.body.contains("<script") && !page.body.contains("style="));
    let css = send(
        &app,
        request("GET", "/static/admin.css")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(css.status, StatusCode::OK);
    assert_eq!(css.headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
    assert!(!css.body.contains("url(") && !css.body.contains("@import"));
    assert_security_headers(&css);

    let root = send(&app, request("GET", "/").body(Body::empty()).unwrap()).await;
    assert_eq!(root.status, StatusCode::SEE_OTHER);
    assert_eq!(root.location(), Some("/admin/"));

    for path in ["/nope", "/healthz/", "/static/x.css", "/davx", "/adminx"] {
        let reply = send(&app, request("GET", path).body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
    }
    // CORS preflights get nothing that would allow a cross-origin read.
    let preflight = send(
        &app,
        request("OPTIONS", "/admin/")
            .header(header::ORIGIN, "https://evil.test")
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_ne!(preflight.status, StatusCode::OK);
}

#[tokio::test]
async fn owner_routes_require_a_session_before_anything_else() {
    let app = app().await;
    for (method, path) in [
        ("GET", "/admin/"),
        ("GET", "/admin"),
        ("GET", "/admin/devices"), // a POST-only route: still auth first
        ("GET", "/admin/anything"),
        ("GET", "/admin/metrics"),
        ("POST", "/admin/devices"),
        ("POST", "/admin/devices/1/revoke"),
        ("POST", "/admin/sessions/revoke-others"),
        ("POST", "/logout"),
    ] {
        let reply = send(&app, request(method, path).body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{method} {path}");
        assert_eq!(reply.location(), Some("/login"), "{method} {path}");
    }
    for path in ["/api", "/api/", "/api/v1/devices"] {
        let reply = send(&app, request("GET", path).body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
        assert!(reply.location().is_none());
    }
    // A forged or stale cookie is not a session; the browser is told to
    // drop it.
    let forged = "ab".repeat(32);
    let reply = send(
        &app,
        request("GET", "/admin/")
            .header(header::COOKIE, cookie(&forged))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.location(), Some("/login"));
    assert!(reply.set_cookie().unwrap().contains("Max-Age=0"));
    assert!(app.auth.devices().await.unwrap().is_empty());
}

// ---------------------------------------------------------------- login

#[tokio::test]
async fn login_sets_a_strict_cookie_rotates_sessions_and_fails_alike() {
    let app = app().await;
    let wrong_password = post_login(&app, USER, "not the password at all", None).await;
    let wrong_user = post_login(&app, "someone", PASSWORD, None).await;
    let empty = post_login(&app, "", "", None).await;
    for reply in [&wrong_password, &wrong_user, &empty] {
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert!(reply.set_cookie().is_none());
    }
    assert_eq!(wrong_password.body, wrong_user.body);

    let reply = post_login(&app, USER, PASSWORD, None).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location(), Some("/admin/"));
    let set = reply.set_cookie().unwrap();
    for attribute in [
        "Path=/",
        "Secure",
        "HttpOnly",
        "SameSite=Lax",
        "Max-Age=2592000",
    ] {
        assert!(
            set.split("; ").any(|a| a == attribute),
            "{attribute}: {set}"
        );
    }
    assert!(!set.contains("Domain"), "{set}");
    let first = set
        .strip_prefix(&format!("{SESSION_COOKIE}="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let overview = send(
        &app,
        request("GET", "/admin/")
            .header(header::COOKIE, cookie(&first))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(overview.status, StatusCode::OK);
    assert!(overview.body.contains(USER));

    // Logging in again from the same browser replaces the session.
    let again = post_login(&app, USER, PASSWORD, Some(&first)).await;
    assert_eq!(again.status, StatusCode::SEE_OTHER);
    let old = SessionToken::parse(&first).unwrap();
    assert!(app.auth.session(&old).await.is_err());

    // A login form posted from another site is refused before any check.
    let cross = send(
        &app,
        request("POST", "/login")
            .header(header::ORIGIN, "https://evil.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form(&[("username", USER), ("password", PASSWORD)]))
            .unwrap(),
    )
    .await;
    assert_eq!(cross.status, StatusCode::FORBIDDEN);
    assert!(cross.set_cookie().is_none());
    // An oversized login body is refused, not buffered.
    let huge = "x".repeat(64 * 1024);
    let reply = post_login(&app, USER, &huge, None).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn sessions_end_by_logout_idle_time_and_password_reset() {
    let app = app().await;
    let (session, csrf) = login(&app).await;
    let overview = |session: String| {
        let app = &app;
        async move {
            send(
                app,
                request("GET", "/admin/")
                    .header(header::COOKIE, cookie(&session))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
        }
    };
    assert_eq!(overview(session.clone()).await.status, StatusCode::OK);
    let reply = admin_post(&app, "/logout", &session, &[("csrf", &csrf)]).await;
    assert_eq!(reply.location(), Some("/login"));
    assert!(reply.set_cookie().unwrap().contains("Max-Age=0"));
    assert_eq!(overview(session).await.location(), Some("/login"));

    let (session, _) = login(&app).await;
    app.clock.advance(7 * DAY);
    assert_eq!(overview(session).await.location(), Some("/login"));

    let (session, _) = login(&app).await;
    let password = device(&app, Capability::ReadWrite).await;
    app.auth
        .reset_password(&Password::new("a different long password").unwrap())
        .await
        .unwrap();
    assert_eq!(overview(session).await.location(), Some("/login"));
    assert_challenge(
        &dav(&app, "GET", "/dav/", Some(&basic(USER, &password))).await,
        "device after password reset",
    );
}

// ---------------------------------------------------------------- rate limits

/// A login form POST arriving from `from` (as the server would record the
/// connection's peer).
async fn login_from(app: &App, from: &str, user: &str, password: &str) -> Reply {
    let mut request = request("POST", "/login")
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form(&[("username", user), ("password", password)]))
        .unwrap();
    request
        .extensions_mut()
        .insert(ClientAddr(from.parse().unwrap()));
    send(app, request).await
}

fn assert_limited(reply: &Reply, retry_after: &str, context: &str) {
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS, "{context}");
    assert_eq!(reply.headers[header::RETRY_AFTER], retry_after, "{context}");
    assert!(reply.set_cookie().is_none(), "{context}: a session was set");
    assert!(
        reply.body.contains("Too many sign-in attempts"),
        "{context}: {}",
        reply.body
    );
}

#[tokio::test]
async fn login_attempts_are_limited_per_source_and_overall_but_never_for_good() {
    let app = app_with(LoginLimits {
        source_burst: 3,
        source_interval: Duration::from_secs(60),
        global_burst: 5,
        global_interval: Duration::from_secs(10),
        max_sources: 64,
    })
    .await;
    let a = "192.0.2.1:50000";
    // Failures are charged, a wrong username exactly like a wrong password.
    for (user, password) in [
        (USER, "wrong password one"),
        ("nobody", PASSWORD),
        (USER, "wrong password three"),
    ] {
        let reply = login_from(&app, a, user, password).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    }
    // Then refused before the password is checked: the right one gets in no
    // more than a wrong one, and every username gets the same answer.
    for user in [USER, "nobody"] {
        assert_limited(&login_from(&app, a, user, PASSWORD).await, "60", user);
    }
    // Another port of the same address is the same source.
    let reply = login_from(&app, "192.0.2.1:50001", USER, PASSWORD).await;
    assert_limited(&reply, "60", "same address, other port");

    // Other sources are unaffected, and successful logins cost nothing.
    let b = "192.0.2.2:50000";
    for _ in 0..4 {
        let reply = login_from(&app, b, USER, PASSWORD).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    }
    // Failures from all sources together drain the global bucket (3 + 2)...
    for c in ["198.51.100.1:1", "[2001:db8::1]:1"] {
        let reply = login_from(&app, c, USER, "wrong password").await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{c}");
    }
    // ...which then holds back fresh sources and even the successful one,
    for from in ["203.0.113.9:1", b] {
        assert_limited(&login_from(&app, from, USER, PASSWORD).await, "10", from);
    }
    // but never the machine's own operator,
    for local in ["127.0.0.1:2000", "[::1]:2000", "[::ffff:127.0.0.1]:2000"] {
        let reply = login_from(&app, local, USER, PASSWORD).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{local}");
    }
    // and only for a while: one attempt per interval returns.
    app.clock.advance(Duration::from_secs(10));
    let reply = login_from(&app, "203.0.113.9:1", USER, "wrong password").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_limited(
        &login_from(&app, "203.0.113.10:1", USER, PASSWORD).await,
        "10",
        "next",
    );
    // The first source's own bucket refills too: no permanent lockout.
    app.clock.advance(Duration::from_secs(60));
    let reply = login_from(&app, a, USER, PASSWORD).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
}

#[tokio::test]
async fn retry_after_rounds_the_wait_up_to_whole_seconds() {
    let app = app_with(LoginLimits {
        source_burst: 1,
        source_interval: Duration::from_millis(1500),
        ..LoginLimits::default()
    })
    .await;
    let from = "192.0.2.60:1";
    let reply = login_from(&app, from, USER, "wrong password").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_limited(&login_from(&app, from, USER, PASSWORD).await, "2", "1.5 s");
    app.clock.advance(Duration::from_millis(1400));
    assert_limited(&login_from(&app, from, USER, PASSWORD).await, "1", "0.1 s");
    app.clock.advance(Duration::from_millis(100));
    let reply = login_from(&app, from, USER, PASSWORD).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn refused_logins_end_no_session_and_are_checked_after_the_origin() {
    let app = app_with(LoginLimits {
        source_burst: 1,
        source_interval: Duration::from_secs(3600),
        global_burst: 100,
        global_interval: Duration::from_secs(1),
        max_sources: 64,
    })
    .await;
    let from = "192.0.2.50:1";
    let (session, _csrf) = login(&app).await;
    // A cross-origin POST is refused first and charges nothing.
    let mut cross = request("POST", "/login")
        .header(header::ORIGIN, "https://evil.test")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form(&[("username", USER), ("password", "wrong password")]))
        .unwrap();
    cross
        .extensions_mut()
        .insert(ClientAddr(from.parse().unwrap()));
    assert_eq!(send(&app, cross).await.status, StatusCode::FORBIDDEN);
    let reply = login_from(&app, from, USER, "wrong password").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    // A refused login with a session cookie leaves that session alone.
    let mut again = request("POST", "/login")
        .header(header::ORIGIN, ORIGIN)
        .header(header::COOKIE, cookie(&session))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form(&[("username", USER), ("password", PASSWORD)]))
        .unwrap();
    again
        .extensions_mut()
        .insert(ClientAddr(from.parse().unwrap()));
    assert_limited(&send(&app, again).await, "3600", "with a cookie");
    let page = send(
        &app,
        request("GET", "/admin/")
            .header(header::COOKIE, cookie(&session))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
}

// ---------------------------------------------------------------- CSRF

#[tokio::test]
async fn cookie_mutations_need_the_csrf_token_and_our_origin() {
    let app = app().await;
    let (session, csrf) = login(&app).await;
    let (other_session, other_csrf) = login(&app).await;
    let fields = |token: &'static str| {
        [
            ("label", "phone"),
            ("capability", "read-only"),
            ("csrf", token),
        ]
    };
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };

    // No token, a wrong token, and another session's token.
    let no_token = admin_post(
        &app,
        "/admin/devices",
        &session,
        &[("label", "phone"), ("capability", "read-only")],
    )
    .await;
    assert_eq!(no_token.status, StatusCode::FORBIDDEN);
    let wrong = admin_post(
        &app,
        "/admin/devices",
        &session,
        &fields(leak("00".repeat(32))),
    )
    .await;
    assert_eq!(wrong.status, StatusCode::FORBIDDEN);
    let crossed = admin_post(
        &app,
        "/admin/devices",
        &session,
        &fields(leak(other_csrf.clone())),
    )
    .await;
    assert_eq!(crossed.status, StatusCode::FORBIDDEN);
    let duplicated = admin_post(
        &app,
        "/admin/devices",
        &session,
        &[
            ("label", "x"),
            ("capability", "read-only"),
            ("csrf", &csrf),
            ("csrf", &csrf),
        ],
    )
    .await;
    assert_eq!(duplicated.status, StatusCode::FORBIDDEN);

    // The right token from another origin, or flagged cross-site.
    for (name, value) in [
        (header::ORIGIN.as_str(), "https://evil.test"),
        (header::ORIGIN.as_str(), "http://pool.test:8443"),
        (header::ORIGIN.as_str(), "null"),
    ] {
        let reply = send(
            &app,
            request("POST", "/admin/devices")
                .header(header::COOKIE, cookie(&session))
                .header(name, value)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(form(&fields(leak(csrf.clone()))))
                .unwrap(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{name}: {value}");
    }
    let reply = send(
        &app,
        request("POST", "/admin/devices")
            .header(header::COOKIE, cookie(&session))
            .header("sec-fetch-site", "cross-site")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form(&fields(leak(csrf.clone()))))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    // A non-form body without the header carries no token.
    let reply = send(
        &app,
        request("POST", "/admin/devices/revoke-all")
            .header(header::COOKIE, cookie(&session))
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!("{{\"csrf\":\"{csrf}\"}}")))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    // A wrong token in the header is refused even with a correct form field.
    let reply = send(
        &app,
        request("POST", "/admin/devices")
            .header(header::COOKIE, cookie(&session))
            .header(header::ORIGIN, ORIGIN)
            .header(CSRF_HEADER, &other_csrf)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form(&fields(leak(csrf.clone()))))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    // A form-encoded body that is not declared a form carries no token
    // (cross-site pages can send text/plain without a preflight).
    let reply = send(
        &app,
        request("POST", "/admin/devices")
            .header(header::COOKIE, cookie(&session))
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "text/plain")
            .body(form(&fields(leak(csrf.clone()))))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(app.auth.devices().await.unwrap().is_empty());

    // Correct: the form field, or the header.
    let created = admin_post(
        &app,
        "/admin/devices",
        &session,
        &fields(leak(csrf.clone())),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    assert!(created.body.contains("cpd-1-"), "app password shown once");
    let reply = send(
        &app,
        request("POST", "/admin/devices/1/revoke")
            .header(header::COOKIE, cookie(&other_session))
            .header(header::ORIGIN, ORIGIN)
            .header(CSRF_HEADER, &other_csrf)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert!(app.auth.devices().await.unwrap()[0].revoked.is_some());

    // The overview never shows an app password again.
    let overview = send(
        &app,
        request("GET", "/admin/")
            .header(header::COOKIE, cookie(&session))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(!overview.body.contains("cpd-"));
    assert!(overview.body.contains("revoked"));
}

#[tokio::test]
async fn admin_forms_manage_devices_and_sessions_and_escape_labels() {
    let app = app().await;
    let (session, csrf) = login(&app).await;
    let (other, _) = login(&app).await;
    let label = "<script>alert('x')</script> & \"quotes\"";
    let reply = admin_post(
        &app,
        "/admin/devices",
        &session,
        &[
            ("label", label),
            ("capability", "read-write"),
            ("expires_days", "30"),
            ("csrf", &csrf),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.body.contains("<script>"));
    let devices = app.auth.devices().await.unwrap();
    assert_eq!(devices[0].capability, Capability::ReadWrite);
    assert_eq!(
        devices[0].expires_at_ms,
        Some(START_MS as i64 + 30 * 86_400_000)
    );

    for (fields, status) in [
        (
            vec![("label", "x"), ("capability", "admin")],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![
                ("label", "x"),
                ("capability", "read-only"),
                ("expires_days", "0"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![
                ("label", "x"),
                ("capability", "read-only"),
                ("expires_days", "3651"),
            ],
            StatusCode::BAD_REQUEST,
        ),
        (
            vec![("label", "  "), ("capability", "read-only")],
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let mut fields = fields;
        fields.push(("csrf", &csrf));
        let reply = admin_post(&app, "/admin/devices", &session, &fields).await;
        assert_eq!(reply.status, status, "{fields:?}");
    }
    assert_eq!(app.auth.devices().await.unwrap().len(), 1);

    let overview = send(
        &app,
        request("GET", "/admin/")
            .header(header::COOKIE, cookie(&session))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(overview.status, StatusCode::OK);
    assert!(!overview.body.contains("<script>"));
    assert!(
        overview
            .body
            .contains("&#60;script&#62;alert(&#39;x&#39;)&#60;/script&#62; &#38; &#34;quotes&#34;"),
        "{}",
        overview.body
    );
    assert!(overview.body.contains("active (this browser)"));

    let reply = admin_post(
        &app,
        "/admin/devices/99/revoke",
        &session,
        &[("csrf", &csrf)],
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let reply = admin_post(
        &app,
        "/admin/devices/x/revoke",
        &session,
        &[("csrf", &csrf)],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    // Ending the other sessions keeps this one.
    let reply = admin_post(
        &app,
        "/admin/sessions/revoke-others",
        &session,
        &[("csrf", &csrf)],
    )
    .await;
    assert_eq!(reply.location(), Some("/admin/"));
    let other_token = SessionToken::parse(&other).unwrap();
    assert!(app.auth.session(&other_token).await.is_err());
    let mine = SessionToken::parse(&session).unwrap();
    assert!(app.auth.session(&mine).await.is_ok());

    let reply = admin_post(
        &app,
        "/admin/devices/revoke-all",
        &session,
        &[("csrf", &csrf)],
    )
    .await;
    assert_eq!(reply.location(), Some("/admin/"));
    assert!(app.auth.devices().await.unwrap()[0].revoked.is_some());

    // GET never changes anything.
    let reply = send(
        &app,
        request("GET", "/admin/devices/revoke-all")
            .header(header::COOKIE, cookie(&session))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
}

// ---------------------------------------------------------------- devices

#[tokio::test]
async fn healthz_says_only_that_the_server_answers() {
    let app = app().await;
    let reply = send(
        &app,
        request("GET", "/healthz").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!((reply.status, reply.body.as_str()), (StatusCode::OK, "ok"));
    let reply = send(
        &app,
        request("POST", "/healthz").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
}

/// The path of every route in `src/http/mod.rs`, so that a new one is
/// checked without being listed here.
fn routes() -> Vec<String> {
    let source = include_str!("../src/http/mod.rs");
    let (_, routes) = source.split_once("let public = Router::new()").unwrap();
    let (routes, _) = routes.split_once(".fallback(").unwrap();
    routes
        .split(".route(")
        .skip(1)
        .map(|route| {
            let path = route.split('"').nth(1).unwrap();
            let path = path.replace("{id}", "1").replace("{*rest}", "x/y");
            path.replace("{plugin}", "localdisk")
                .replace("{action}", "stop")
        })
        .collect()
}

/// Every route and method, with every kind of credential there is.
#[tokio::test]
async fn only_an_owner_session_opens_an_administration_route() {
    const PUBLIC: [&str; 4] = ["/", "/healthz", "/login", "/static/admin.css"];
    let app = app().await;
    let (session, csrf) = login(&app).await;
    let (ended, ended_csrf) = login(&app).await;
    let reply = admin_post(&app, "/logout", &ended, &[("csrf", &ended_csrf)]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    let reader = basic(USER, &device(&app, Capability::ReadOnly).await);
    let writer = basic(USER, &device(&app, Capability::ReadWrite).await);
    let stolen = app
        .auth
        .create_device("stolen", Capability::ReadWrite, None)
        .await
        .unwrap();
    app.auth.revoke_device(stolen.device.id).await.unwrap();
    let revoked = basic(USER, &stolen.password.to_text());
    let owner = basic(USER, PASSWORD);

    let routes = routes();
    let owners: Vec<&String> = routes
        .iter()
        .filter(|r| !PUBLIC.contains(&r.as_str()) && !r.starts_with("/dav"))
        .collect();
    assert!(owners.len() > 40, "{routes:?}");
    for path in owners {
        assert!(
            ["/admin", "/api", "/logout"]
                .iter()
                .any(|p| path.starts_with(p)),
            "{path}"
        );
        for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
            // Everything a caller could add is there: only the credential
            // is wrong.
            let with = |credentials: &[(header::HeaderName, &str)]| {
                let mut builder = request(method, path)
                    .header(header::ORIGIN, ORIGIN)
                    .header(CSRF_HEADER, &csrf);
                for (name, value) in credentials {
                    builder = builder.header(name, *value);
                }
                send(&app, builder.body(Body::empty()).unwrap())
            };
            let signed_out = if path.starts_with("/api") {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::SEE_OTHER
            };
            for (what, value) in [("none", ""), ("ended session", &ended)] {
                let cookie = cookie(value);
                let sent = [(header::COOKIE, cookie.as_str())];
                let reply = with(if value.is_empty() { &[] } else { &sent }).await;
                assert_eq!(reply.status, signed_out, "{method} {path}: {what}");
                assert!(reply.location().is_none_or(|l| l == "/login"));
            }
            for authorization in [&reader, &writer, &revoked, &owner] {
                let context = format!("{method} {path}: {authorization}");
                let reply = with(&[(header::AUTHORIZATION, authorization)]).await;
                assert_eq!(reply.status, StatusCode::FORBIDDEN, "{context}");
                // Not even together with a valid session cookie.
                let cookie = cookie(&session);
                let both = [
                    (header::AUTHORIZATION, authorization.as_str()),
                    (header::COOKIE, cookie.as_str()),
                ];
                let reply = with(&both).await;
                assert_eq!(reply.status, StatusCode::FORBIDDEN, "{context} + cookie");
            }
            // The owner's own session changes nothing without its token.
            let reply = send(
                &app,
                request(method, path)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::COOKIE, cookie(&session))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            let safe = ["GET", "HEAD", "OPTIONS"].contains(&method);
            assert_eq!(
                reply.status == StatusCode::FORBIDDEN,
                !safe,
                "{method} {path}: session without a token: {}",
                reply.status
            );
        }
    }
    let devices = app.auth.devices().await.unwrap();
    assert_eq!(devices.iter().filter(|d| d.revoked.is_none()).count(), 2);
}

#[tokio::test]
async fn every_dav_method_requires_valid_credentials() {
    let app = app().await;
    let read_only = device(&app, Capability::ReadOnly).await;
    let mut tampered = read_only.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == '0' { '1' } else { '0' });
    let invalid = [
        None,
        Some(basic(USER, "")),
        Some(basic(USER, PASSWORD)), // the owner password is not a mount password
        Some(basic(USER, &tampered)),
        Some(basic("someone", &read_only)),
        Some(basic(
            USER,
            "cpd-99-0000000000000000000000000000000000000000000000000000000000000000",
        )),
        Some(format!("Bearer {read_only}")),
        Some("Basic !!!".to_owned()),
    ];
    for method in DAV_METHODS {
        for path in ["/dav", "/dav/", "/dav/a/b.txt"] {
            for authorization in &invalid {
                let reply = dav(&app, method, path, authorization.as_deref()).await;
                assert_challenge(&reply, &format!("{method} {path} {authorization:?}"));
                assert!(!reply.body.contains("b.txt"));
            }
        }
    }
}

#[tokio::test]
async fn dav_capabilities_expiry_and_revocation_are_enforced() {
    let app = app().await;
    let read_only = basic(USER, &device(&app, Capability::ReadOnly).await);
    let read_write = basic(USER, &device(&app, Capability::ReadWrite).await);
    for method in DAV_METHODS {
        let reply = dav(&app, method, "/dav/file.txt", Some(&read_only)).await;
        let expected = if DAV_READS.contains(&method) {
            StatusCode::NOT_IMPLEMENTED
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(reply.status, expected, "read-only {method}");
        let reply = dav(&app, method, "/dav/file.txt", Some(&read_write)).await;
        assert_eq!(
            reply.status,
            StatusCode::NOT_IMPLEMENTED,
            "read-write {method}"
        );
    }
    // An unknown method is a mutation.
    let reply = dav(&app, "FROBNICATE", "/dav/", Some(&read_only)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    // A device-authenticated unsafe request from a foreign page is refused.
    let reply = send(
        &app,
        request("PUT", "/dav/x")
            .header(header::AUTHORIZATION, &read_write)
            .header(header::ORIGIN, "https://evil.test")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    // Basic and a cookie together are ambiguous.
    let (session, _) = login(&app).await;
    let reply = send(
        &app,
        request("GET", "/dav/")
            .header(header::AUTHORIZATION, &read_write)
            .header(header::COOKIE, cookie(&session))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    // Expiry and revocation take effect on the next request.
    let expiring = app
        .auth
        .create_device(
            "temp",
            Capability::ReadWrite,
            Some(START_MS as i64 + 60_000),
        )
        .await
        .unwrap();
    let expiring = basic(USER, &expiring.password.to_text());
    assert_eq!(
        dav(&app, "GET", "/dav/", Some(&expiring)).await.status,
        StatusCode::NOT_IMPLEMENTED
    );
    app.clock.advance(Duration::from_secs(60));
    assert_challenge(&dav(&app, "GET", "/dav/", Some(&expiring)).await, "expired");
    app.auth
        .revoke_device(cloude_pool::auth::DeviceId::new(2))
        .await
        .unwrap();
    assert_challenge(
        &dav(&app, "GET", "/dav/", Some(&read_write)).await,
        "revoked",
    );
    assert_eq!(
        dav(&app, "GET", "/dav/", Some(&read_only)).await.status,
        StatusCode::NOT_IMPLEMENTED
    );
}

#[tokio::test]
async fn browser_dav_requests_need_csrf_for_mutations() {
    let app = app().await;
    let (session, csrf) = login(&app).await;
    let (_, other_csrf) = login(&app).await;
    let with_cookie = |method: &str, origin: Option<&str>, token: Option<&str>| {
        let mut builder = request(method, "/dav/x").header(header::COOKIE, cookie(&session));
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        if let Some(token) = token {
            builder = builder.header(CSRF_HEADER, token);
        }
        builder.body(Body::empty()).unwrap()
    };
    let reply = send(&app, with_cookie("GET", None, None)).await;
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
    for method in ["PUT", "DELETE", "MKCOL", "MOVE", "PROPFIND"] {
        let reply = send(&app, with_cookie(method, Some(ORIGIN), None)).await;
        assert_eq!(
            reply.status,
            StatusCode::FORBIDDEN,
            "{method} without token"
        );
        let reply = send(&app, with_cookie(method, Some(ORIGIN), Some(&other_csrf))).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} wrong token");
        let reply = send(
            &app,
            with_cookie(method, Some("https://evil.test"), Some(&csrf)),
        )
        .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{method} cross-origin");
        let reply = send(&app, with_cookie(method, Some(ORIGIN), Some(&csrf))).await;
        assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED, "{method}");
    }
    // Without a valid session a browser gets the same challenge as a mount.
    let reply = send(
        &app,
        request("GET", "/dav/")
            .header(header::COOKIE, cookie(&"cd".repeat(32)))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_challenge(&reply, "stale cookie on /dav");
}
