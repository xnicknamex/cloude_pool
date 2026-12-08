//! Login and the owner's minimal management pages: device credentials and
//! browser sessions. The full admin UI is M4. Handlers behind
//! [`guard::owner`](super::guard::owner) receive an [`OwnerSession`]; CSRF
//! and Origin were already checked for every POST.

use axum::Extension;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use zeroize::Zeroizing;

use super::guard::{OwnerSession, same_origin};
use super::html::{button, csrf_field, escape, page};
use super::limit::{ClientAddr, Limited};
use super::{AppState, clear_cookie, internal_error, plain, see_other, session_cookie_header};
use crate::auth::{AuthError, Capability, DeviceId, Password, Principal, SessionId};
use crate::clock::utc_text;

const DAY_MS: i64 = 86_400_000;
/// Longest device expiry offered: ten years.
const MAX_EXPIRY_DAYS: i64 = 3650;

fn login_form(error: Option<&str>) -> String {
    let error = error
        .map(|e| format!("<p role=\"alert\"><strong>{}</strong></p>", escape(e)))
        .unwrap_or_default();
    format!(
        "<h1>cloude_pool</h1>{error}\
         <form method=\"post\" action=\"/login\">\
         <p><label>Username <input name=\"username\" autocomplete=\"username\" required></label></p>\
         <p><label>Password <input name=\"password\" type=\"password\" \
         autocomplete=\"current-password\" required></label></p>\
         <p><button type=\"submit\">Sign in</button></p></form>"
    )
}

/// Public. Shows nothing about the pool.
pub(super) async fn login_page() -> Response {
    page(StatusCode::OK, "Sign in", &login_form(None))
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
            return page(
                StatusCode::UNAUTHORIZED,
                "Sign in",
                &login_form(Some("Invalid username or password.")),
            );
        }
        Err(AuthError::Busy) => {
            attempt.not_checked();
            let mut response = page(
                StatusCode::SERVICE_UNAVAILABLE,
                "Sign in",
                &login_form(Some("The server is busy. Try again in a moment.")),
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
    let mut response = page(
        StatusCode::TOO_MANY_REQUESTS,
        "Sign in",
        &login_form(Some(&format!(
            "Too many sign-in attempts. Try again in {seconds} seconds."
        ))),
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

fn message_page(status: StatusCode, title: &str, message: &str) -> Response {
    page(
        status,
        title,
        &format!(
            "<h1>{}</h1><p>{}</p><p><a href=\"/admin/\">Back</a></p>",
            escape(title),
            escape(message)
        ),
    )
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
    let csrf = session.token.csrf_token();
    let owner = owner.map(|o| o.username).unwrap_or_default();
    let idle_ms = i64::try_from(state.auth.policy().session_idle.as_millis()).unwrap_or(i64::MAX);
    let mine = own_session(&session);

    let mut body = format!(
        "<h1>cloude_pool</h1><p>Signed in as <strong>{}</strong>.</p>{}\
         <p>The full administration interface arrives in a later milestone.</p>",
        escape(&owner),
        button("/logout", "Sign out", &csrf)
    );

    body.push_str(
        "<h2>Mount devices</h2><table><thead><tr><th>Id</th><th>Label</th>\
         <th>Access</th><th>Created</th><th>Expires</th><th>Last used</th>\
         <th>Status</th><th></th></tr></thead><tbody>",
    );
    for device in &devices {
        let status = match (&device.revoked, device.expires_at_ms) {
            (Some((at, reason)), _) => format!("revoked {} ({reason})", utc_text(*at)),
            (None, Some(at)) if at <= now => "expired".to_owned(),
            (None, _) => "active".to_owned(),
        };
        let action = if status == "active" {
            button(
                &format!("/admin/devices/{}/revoke", device.id.get()),
                "Revoke",
                &csrf,
            )
        } else {
            String::new()
        };
        body.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>\
             <td>{}</td><td>{action}</td></tr>",
            device.id.get(),
            escape(&device.label),
            capability_text(device.capability),
            utc_text(device.created_at_ms),
            device
                .expires_at_ms
                .map(utc_text)
                .unwrap_or_else(|| "never".into()),
            device
                .last_used_at_ms
                .map(utc_text)
                .unwrap_or_else(|| "never".into()),
            escape(&status),
        ));
    }
    body.push_str("</tbody></table>");
    body.push_str(&format!(
        "<h3>New device credential</h3>\
         <form method=\"post\" action=\"/admin/devices\">{}\
         <p><label>Label <input name=\"label\" maxlength=\"64\" required></label></p>\
         <p><label><input type=\"radio\" name=\"capability\" value=\"read-only\" checked> Read-only</label> \
         <label><input type=\"radio\" name=\"capability\" value=\"read-write\"> Read-write</label></p>\
         <p><label>Expires after <input name=\"expires_days\" inputmode=\"numeric\" size=\"5\"> days \
         (empty: never)</label></p>\
         <p><button type=\"submit\">Create</button></p></form>{}",
        csrf_field(&csrf),
        button("/admin/devices/revoke-all", "Revoke all devices", &csrf)
    ));

    body.push_str(
        "<h2>Browser sessions</h2><table><thead><tr><th>Id</th><th>Signed in</th>\
         <th>Last seen</th><th>Ends at the latest</th><th>Status</th><th></th></tr>\
         </thead><tbody>",
    );
    for info in &sessions {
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
        let action = if status.starts_with("active") {
            button(
                &format!("/admin/sessions/{}/revoke", info.id.get()),
                "End",
                &csrf,
            )
        } else {
            String::new()
        };
        body.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{action}</td></tr>",
            info.id.get(),
            utc_text(info.created_at_ms),
            utc_text(info.last_seen_at_ms),
            utc_text(info.absolute_expiry_ms),
            escape(&status),
        ));
    }
    body.push_str("</tbody></table>");
    body.push_str(&button(
        "/admin/sessions/revoke-others",
        "End all other sessions",
        &csrf,
    ));
    page(StatusCode::OK, "Administration", &body)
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
    page(
        StatusCode::OK,
        "Device created",
        &format!(
            "<h1>Device credential created</h1>\
             <p>Device <strong>{}</strong> ({}). Use these with a WebDAV client. \
             The app password is shown <strong>only now</strong>; it cannot be \
             retrieved later.</p>\
             <p>Username: <code>{}</code></p><p>App password: <code>{}</code></p>\
             <p><a href=\"/admin/\">Done</a></p>",
            escape(&created.device.label),
            capability_text(created.device.capability),
            escape(&owner),
            escape(&password),
        ),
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
