//! The HTTPS service (M2-2; ADR 0010): TLS, default-deny routing, and the
//! authentication boundaries that later handlers sit behind.
//!
//! | Path | Who | Now |
//! |---|---|---|
//! | `/login` | public, rate-limited ([`limit`]) | login form; no pool metadata |
//! | `/healthz` | public | `ok`: the server answers; nothing about the pool |
//! | `/admin/...`, `/logout` | owner session (+ CSRF/Origin for POST) | devices and sessions |
//! | `/api/...` | owner session | nothing yet (404 after authentication) |
//! | `/dav`, `/dav/...` | device Basic or owner session | WebDAV ([`dav`]); 501 without a data key |
//! | anything else | nobody | 404 |
//!
//! Every response carries the security headers in [`security_headers`].

mod accounts;
mod admin;
mod backups;
pub mod dav;
mod files;
mod guard;
mod html;
mod limit;
mod linger;
mod mirrors;
pub mod server;
mod stall;
pub mod tls;
mod upkeep;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};

use crate::auth::Auth;
use crate::backup::BackupHandle;
use crate::clock::WallClock;
use crate::mirrors::Mirrors;

pub use accounts::AccountAdmin;
pub use guard::CSRF_HEADER;
pub use limit::{ClientAddr, LoginLimiter, LoginLimits};

/// The owner's browser session cookie. The `__Host-` prefix makes browsers
/// require `Secure`, `Path=/`, and no `Domain`, so no other host or path
/// can set or shadow it.
pub const SESSION_COOKIE: &str = "__Host-cp_session";
/// Largest form body (login and admin forms).
const FORM_LIMIT: usize = 16 * 1024;
/// Browser routes answer within this time or fail.
const BROWSER_DEADLINE: Duration = Duration::from_secs(30);

const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; \
     base-uri 'none'";

#[derive(Clone)]
pub(crate) struct AppState {
    auth: Auth,
    clock: Arc<dyn WallClock>,
    limiter: LoginLimiter,
    dav: Option<Arc<dav::Dav>>,
    /// Present exactly when `dav` is.
    mirrors: Option<Arc<Mirrors>>,
    accounts: AccountAdmin,
    backups: Option<BackupHandle>,
    traffic: Arc<Traffic>,
}

/// What the metrics page says about this run of the server.
struct Traffic {
    started: Instant,
    requests: AtomicU64,
    server_errors: AtomicU64,
}

/// The complete application: every route, guard, and response header.
/// Login attempts are charged to `limiter`, by the [`ClientAddr`] the
/// server puts into each request. Without `content` (no data key yet),
/// `/dav` and the pages about files answer 501 after authentication.
pub fn router(
    auth: Auth,
    clock: Arc<dyn WallClock>,
    limiter: LoginLimiter,
    accounts: AccountAdmin,
    content: Option<(dav::Dav, Arc<Mirrors>)>,
    backups: Option<BackupHandle>,
) -> Router {
    let (dav, mirrors) = content.unzip();
    let state = AppState {
        auth,
        clock,
        limiter,
        dav: dav.map(Arc::new),
        mirrors,
        accounts,
        backups,
        traffic: Arc::new(Traffic {
            started: Instant::now(),
            requests: AtomicU64::new(0),
            server_errors: AtomicU64::new(0),
        }),
    };
    let traffic = Arc::clone(&state.traffic);
    let public = Router::new()
        .route("/", get(|| async { see_other("/admin/") }))
        .route("/healthz", get(|| async { plain(StatusCode::OK, "ok") }))
        .route("/login", get(admin::login_page).post(admin::login))
        .route("/static/admin.css", get(html::stylesheet));
    let owner = Router::new()
        .route("/admin", get(|| async { see_other("/admin/") }))
        .route("/admin/", get(admin::overview))
        .route("/admin/devices", post(admin::create_device))
        .route("/admin/devices/revoke-all", post(admin::revoke_all_devices))
        .route("/admin/devices/{id}/revoke", post(admin::revoke_device))
        .route(
            "/admin/sessions/revoke-others",
            post(admin::revoke_other_sessions),
        )
        .route("/admin/sessions/{id}/revoke", post(admin::revoke_session))
        .route("/admin/files", get(files::browse))
        .route("/admin/files/", get(files::browse))
        .route("/admin/files/{*rest}", get(files::browse))
        .route("/admin/files-do/mkdir", post(files::mkdir))
        .route("/admin/files-do/rename", post(files::rename))
        .route("/admin/files-do/move", post(files::move_entry))
        .route("/admin/files-do/delete", post(files::delete))
        .route(
            "/admin/hosts",
            get(accounts::hosts).post(accounts::create_host),
        )
        .route("/admin/hosts/{id}", get(accounts::host))
        .route(
            "/admin/hosts/{id}/add/{plugin}",
            get(accounts::new_account).post(accounts::add_account),
        )
        .route("/admin/accounts/{id}/check", post(accounts::check))
        .route(
            "/admin/accounts/{id}/settings",
            get(accounts::settings).post(accounts::save_settings),
        )
        .route(
            "/admin/accounts/{id}/login",
            get(accounts::login).post(accounts::save_login),
        )
        .route("/admin/mirrors", get(mirrors::jobs))
        .route("/admin/mirrors/preview", get(mirrors::preview))
        .route("/admin/mirrors/confirm", post(mirrors::confirm))
        .route(
            "/admin/mirrors/repair",
            get(mirrors::repair_preview).post(mirrors::repair),
        )
        .route("/admin/mirrors/workers", post(mirrors::set_workers))
        .route(
            "/admin/mirrors/jobs/{id}/{action}",
            post(mirrors::job_action),
        )
        .route("/admin/backups", get(backups::page))
        .route("/admin/backups/settings", post(backups::save))
        .route("/admin/backups/run", post(backups::run))
        .route("/admin/accounts/{id}/{action}", post(accounts::set_enabled))
        .route(
            "/admin/accounts/{id}/drain",
            get(upkeep::drain).post(upkeep::start_drain),
        )
        .route(
            "/admin/accounts/{id}/drain/{action}",
            post(upkeep::change_drain),
        )
        .route(
            "/admin/accounts/{id}/lost",
            get(upkeep::loss).post(upkeep::declare_lost),
        )
        .route("/admin/accounts/{id}/returned", post(upkeep::returned))
        .route("/admin/status", get(upkeep::status))
        .route("/admin/metrics", get(upkeep::metrics))
        .route("/admin/audit", get(upkeep::audit))
        .route(
            "/admin/settings",
            get(upkeep::settings).post(upkeep::save_settings),
        )
        .route(
            "/admin/settings/allow-deletions",
            post(upkeep::allow_deletions),
        )
        .route("/admin/{*rest}", any(not_found))
        .route("/logout", post(admin::logout))
        .route("/api", any(not_found))
        .route("/api/", any(not_found))
        .route("/api/{*rest}", any(not_found))
        // `layer`, not `route_layer`: the guard also runs before 405s.
        .layer(middleware::from_fn_with_state(state.clone(), guard::owner));
    let browser = public
        .merge(owner)
        .layer(DefaultBodyLimit::max(FORM_LIMIT))
        .layer(middleware::from_fn(deadline));
    // No browser deadline and no form limit: bodies stream, and PUT
    // bounds itself by its declared length.
    let dav = Router::new()
        .route("/dav", any(dav_handler))
        .route("/dav/", any(dav_handler))
        .route("/dav/{*rest}", any(dav_handler))
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn_with_state(state.clone(), guard::dav));
    browser
        .merge(dav)
        .fallback(not_found)
        .with_state(state)
        .layer(middleware::map_response(security_headers))
        .layer(middleware::map_response(move |response: Response| {
            traffic.requests.fetch_add(1, Ordering::Relaxed);
            if response.status().is_server_error() {
                traffic.server_errors.fetch_add(1, Ordering::Relaxed);
            }
            std::future::ready(response)
        }))
}

/// Applied to every response, including errors and fallbacks.
async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for (name, value) in [
        ("strict-transport-security", "max-age=31536000"),
        ("content-security-policy", CONTENT_SECURITY_POLICY),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        // Not `no-referrer`: browsers then send `Origin: null` with our own
        // forms, which the origin check refuses.
        ("referrer-policy", "same-origin"),
        ("cache-control", "no-store"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn deadline(request: Request, next: Next) -> Response {
    match tokio::time::timeout(BROWSER_DEADLINE, next.run(request)).await {
        Ok(response) => response,
        // Handlers commit in single transactions; a dropped one has not
        // committed (sqlx rolls it back before reusing the connection).
        Err(_) => plain(StatusCode::SERVICE_UNAVAILABLE, "request timed out"),
    }
}

async fn not_found() -> Response {
    plain(StatusCode::NOT_FOUND, "not found")
}

/// Reached only after [`guard::dav`] authenticated the request and checked
/// its capability.
async fn dav_handler(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::Extension(guard::DavGrant(grant)): axum::Extension<guard::DavGrant>,
    request: Request,
) -> Response {
    match state.dav {
        Some(dav) => dav.handle(grant, request).await,
        None => plain(
            StatusCode::NOT_IMPLEMENTED,
            "WebDAV is not available: no data key; run init-keys",
        ),
    }
}

pub(crate) fn plain(status: StatusCode, message: &'static str) -> Response {
    let mut response = (status, message).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

pub(crate) fn see_other(location: &'static str) -> Response {
    let mut response = StatusCode::SEE_OTHER.into_response();
    response
        .headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static(location));
    response
}

/// Logs an internal failure without request data and answers 500. Auth
/// errors carry no secrets: credentials never enter their messages.
pub(crate) fn internal_error(context: &str, error: &dyn std::fmt::Display) -> Response {
    log_error(context, error);
    plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

/// Logs an error of the HTTP service; `context` says what was being done.
fn log_error(context: &str, error: &dyn std::fmt::Display) {
    crate::log::write(
        crate::log::Level::Error,
        "http",
        &format_args!("{context}: {error}"),
    );
}

fn session_cookie_header(token: &str, max_age_secs: i64) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={token}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}"
    ))
    .ok()
}

pub(crate) fn clear_cookie() -> HeaderValue {
    HeaderValue::from_static(
        "__Host-cp_session=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clearing_cookie_names_the_session_cookie() {
        let value = clear_cookie();
        let text = value.to_str().unwrap_or_default();
        assert!(text.starts_with(&format!("{SESSION_COOKIE}=;")));
    }
}
