//! Login and the owner's minimal management pages: device credentials and
//! browser sessions, rendered from `templates/`. The full admin UI is M4. Handlers behind
//! [`guard::owner`](super::guard::owner) receive an [`OwnerSession`]; CSRF
//! and Origin were already checked for every POST.

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use zeroize::Zeroizing;

use super::guard::{OwnerSession, same_origin};
use super::html::render;
use super::limit::{ClientAddr, Limited};
use super::{AppState, clear_cookie, internal_error, plain, see_other, session_cookie_header};
use crate::auth::{AuthError, Capability, DeviceId, Password, Principal, SessionId};
use crate::clock::utc_text;

const DAY_MS: i64 = 86_400_000;
/// Longest device expiry offered: ten years.
const MAX_EXPIRY_DAYS: i64 = 3650;

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage<'a> {
    title: &'a str,
    error: Option<&'a str>,
}

fn login_form(status: StatusCode, error: Option<&str>) -> Response {
    render(
        status,
        &LoginPage {
            title: "Sign in",
            error,
        },
    )
}

/// Public. Shows nothing about the pool.
pub(super) async fn login_page() -> Response {
    login_form(StatusCode::OK, None)
}

#[derive(serde::Deserialize)]
pub(super) struct LoginForm {
    username: String,
    password: String,
}

/// Public. A successful login always starts a new session (and ends the
/// one the browser presented, if any); failures are all alike. Every
/// attempt is charged to the rate limiter before the password is checked.
pub(super) async fn login(
    State(state): State<AppState>,
    client: Option<Extension<ClientAddr>>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    if !same_origin(&headers) {
        return plain(StatusCode::FORBIDDEN, "cross-origin request refused");
    }
    let attempt = match state
        .limiter
        .attempt(client.map(|Extension(ClientAddr(addr))| addr.ip()))
    {
        Ok(attempt) => attempt,
        Err(limited) => return too_many_attempts(limited),
    };
    let LoginForm { username, password } = form;
    let password = Password::attempt(&Zeroizing::new(password));
    let session = match state.auth.login(&username, &password).await {
        Ok(session) => {
            attempt.succeeded();
            session
        }
        Err(AuthError::InvalidCredentials) => {
            drop(attempt);
            return login_form(
                StatusCode::UNAUTHORIZED,
                Some("Invalid username or password."),
            );
        }
        Err(AuthError::Busy) => {
            attempt.not_checked();
            let mut response = login_form(
                StatusCode::SERVICE_UNAVAILABLE,
                Some("The server is busy. Try again in a moment."),
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
            return response;
        }
        Err(e) => return internal_error("login", &e),
    };
    // Rotation: a session the browser held before this login ends now.
    if let Some(old) = super::guard::session_cookie(&headers).and_then(Result::ok)
        && let Err(e) = state.auth.logout(&old).await
    {
        return internal_error("ending the previous session", &e);
    }
    let now = state.clock.unix_ms().unwrap_or(session.absolute_expiry_ms);
    let max_age = (session.absolute_expiry_ms - now).max(0) / 1000;
    let Some(cookie) = session_cookie_header(&session.token.to_text(), max_age) else {
        return internal_error("session cookie", &"not a header value");
    };
    let mut response = see_other("/admin/");
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    response
}

/// 429 with the wait in whole seconds, rounded up. The same for every
/// username, so it reveals nothing about the credentials.
fn too_many_attempts(limited: Limited) -> Response {
    let mut seconds = limited.retry_after.as_secs();
    if limited.retry_after.subsec_nanos() > 0 || seconds == 0 {
        seconds += 1;
    }
    let mut response = login_form(
        StatusCode::TOO_MANY_REQUESTS,
        Some(&format!(
            "Too many sign-in attempts. Try again in {seconds} seconds."
        )),
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from(seconds));
    response
}

pub(super) async fn logout(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
) -> Response {
    if let Err(e) = state.auth.logout(&session.token).await {
        return internal_error("logout", &e);
    }
    let mut response = see_other("/login");
    response
        .headers_mut()
        .insert(header::SET_COOKIE, clear_cookie());
    response
}

fn own_session(session: &OwnerSession) -> Option<SessionId> {
    match session.grant.principal() {
        Principal::Owner(id) => Some(id),
        Principal::Device(_) => None,
    }
}

fn capability_text(capability: Capability) -> &'static str {
    match capability {
        Capability::ReadOnly => "read-only",
        Capability::ReadWrite => "read-write",
    }
}

#[derive(Template)]
#[template(path = "message.html")]
struct MessagePage<'a> {
    title: &'a str,
    message: &'a str,
}

fn message_page(status: StatusCode, title: &str, message: &str) -> Response {
    render(status, &MessagePage { title, message })
}

#[derive(Template)]
#[template(path = "overview.html")]
struct Overview {
    title: &'static str,
    owner: String,
    csrf: String,
    devices: Vec<DeviceRow>,
    sessions: Vec<SessionRow>,
    /// Open incidents, and how many of them are alerts.
    outages: usize,
    alerts: usize,
}

struct DeviceRow {
    id: i64,
    label: String,
    access: &'static str,
    created: String,
    expires: String,
    last_used: String,
    status: String,
    active: bool,
    revoke: String,
}

struct SessionRow {
    id: i64,
    created: String,
    last_seen: String,
    ends: String,
    status: String,
    active: bool,
    revoke: String,
}

#[derive(Template)]
#[template(path = "device_created.html")]
struct DeviceCreated<'a> {
    title: &'a str,
    label: &'a str,
    capability: &'a str,
    username: &'a str,
    password: &'a str,
}

pub(super) async fn overview(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
) -> Response {
    let (owner, devices, sessions) = match tokio::try_join!(
        state.auth.owner(),
        state.auth.devices(),
        state.auth.sessions()
    ) {
        Ok(all) => all,
        Err(e) => return internal_error("admin overview", &e),
    };
    let Some(now) = state.clock.unix_ms() else {
        return internal_error("admin overview", &"clock unavailable");
    };
    let open = match &state.mirrors {
        Some(mirrors) => match mirrors.incidents(0).await {
            Ok(open) => open,
            Err(e) => return internal_error("admin overview", &e),
        },
        None => Vec::new(),
    };
    let csrf = session.token.csrf_token();
    let owner = owner.map(|o| o.username).unwrap_or_default();
    let idle_ms = i64::try_from(state.auth.policy().session_idle.as_millis()).unwrap_or(i64::MAX);
    let mine = own_session(&session);

    let devices = devices
        .iter()
        .map(|device| {
            let status = match (&device.revoked, device.expires_at_ms) {
                (Some((at, reason)), _) => format!("revoked {} ({reason})", utc_text(*at)),
                (None, Some(at)) if at <= now => "expired".to_owned(),
                (None, _) => "active".to_owned(),
            };
            DeviceRow {
                id: device.id.get(),
                label: device.label.clone(),
                access: capability_text(device.capability),
                created: utc_text(device.created_at_ms),
                expires: device
                    .expires_at_ms
                    .map(utc_text)
                    .unwrap_or_else(|| "never".into()),
                last_used: device
                    .last_used_at_ms
                    .map(utc_text)
                    .unwrap_or_else(|| "never".into()),
                active: status == "active",
                status,
                revoke: format!("/admin/devices/{}/revoke", device.id.get()),
            }
        })
        .collect();
    let sessions = sessions
        .iter()
        .map(|info| {
            let status = match &info.revoked {
                Some((at, reason)) => format!("ended {} ({reason})", utc_text(*at)),
                None if now >= info.absolute_expiry_ms
                    || now >= info.last_seen_at_ms.saturating_add(idle_ms) =>
                {
                    "expired".to_owned()
                }
                None if Some(info.id) == mine => "active (this browser)".to_owned(),
                None => "active".to_owned(),
            };
            SessionRow {
                id: info.id.get(),
                created: utc_text(info.created_at_ms),
                last_seen: utc_text(info.last_seen_at_ms),
                ends: utc_text(info.absolute_expiry_ms),
                active: status.starts_with("active"),
                status,
                revoke: format!("/admin/sessions/{}/revoke", info.id.get()),
            }
        })
        .collect();
    render(
        StatusCode::OK,
        &Overview {
            title: "Administration",
            owner,
            csrf: csrf.to_string(),
            devices,
            sessions,
            outages: open.len(),
            alerts: open.iter().filter(|i| i.alerted).count(),
        },
    )
}

#[derive(serde::Deserialize)]
pub(super) struct NewDeviceForm {
    label: String,
    capability: String,
    #[serde(default)]
    expires_days: String,
}

pub(super) async fn create_device(
    State(state): State<AppState>,
    Form(form): Form<NewDeviceForm>,
) -> Response {
    let invalid = |message: &str| message_page(StatusCode::BAD_REQUEST, "Not created", message);
    let capability = match form.capability.as_str() {
        "read-only" => Capability::ReadOnly,
        "read-write" => Capability::ReadWrite,
        _ => return invalid("Choose read-only or read-write."),
    };
    let expires_at_ms = match form.expires_days.trim() {
        "" => None,
        days => match days.parse::<i64>() {
            Ok(days) if (1..=MAX_EXPIRY_DAYS).contains(&days) => {
                let Some(now) = state.clock.unix_ms() else {
                    return internal_error("device expiry", &"clock unavailable");
                };
                Some(now + days * DAY_MS)
            }
            _ => return invalid("Expiry must be a whole number of days from 1 to 3650."),
        },
    };
    let created = match state
        .auth
        .create_device(&form.label, capability, expires_at_ms)
        .await
    {
        Ok(created) => created,
        Err(e @ (AuthError::InvalidLabel(_) | AuthError::InvalidExpiry)) => {
            return invalid(&e.to_string());
        }
        Err(e @ AuthError::TooManyDevices(_)) => {
            return message_page(StatusCode::CONFLICT, "Not created", &e.to_string());
        }
        Err(e) => return internal_error("create device", &e),
    };
    let owner = match state.auth.owner().await {
        Ok(owner) => owner.map(|o| o.username).unwrap_or_default(),
        Err(e) => return internal_error("create device", &e),
    };
    let password = created.password.to_text();
    render(
        StatusCode::OK,
        &DeviceCreated {
            title: "Device created",
            label: &created.device.label,
            capability: capability_text(created.device.capability),
            username: &owner,
            password: &password,
        },
    )
}

pub(super) async fn revoke_device(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.auth.revoke_device(DeviceId::new(id)).await {
        Ok(()) => see_other("/admin/"),
        Err(e @ AuthError::DeviceNotFound(_)) => {
            message_page(StatusCode::NOT_FOUND, "Not found", &e.to_string())
        }
        Err(e) => internal_error("revoke device", &e),
    }
}

pub(super) async fn revoke_all_devices(State(state): State<AppState>) -> Response {
    match state.auth.revoke_all_devices().await {
        Ok(_) => see_other("/admin/"),
        Err(e) => internal_error("revoke all devices", &e),
    }
}

pub(super) async fn revoke_session(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.auth.revoke_session(SessionId::new(id)).await {
        Ok(()) => see_other("/admin/"),
        Err(e @ AuthError::SessionNotFound(_)) => {
            message_page(StatusCode::NOT_FOUND, "Not found", &e.to_string())
        }
        Err(e) => internal_error("revoke session", &e),
    }
}

pub(super) async fn revoke_other_sessions(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
) -> Response {
    match state
        .auth
        .revoke_other_sessions(own_session(&session))
        .await
    {
        Ok(_) => see_other("/admin/"),
        Err(e) => internal_error("end other sessions", &e),
    }
}
