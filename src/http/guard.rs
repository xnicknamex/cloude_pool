//! Authentication boundaries, applied as middleware before any handler.
//!
//! - [`owner`] guards `/admin`, `/api`, and `/logout`: an owner session
//!   cookie only. An `Authorization` header is refused (device credentials
//!   never administer). Unsafe methods need a same-origin request and the
//!   session's CSRF token.
//! - [`dav`] guards `/dav`: HTTP Basic with a device app password, or an
//!   owner session cookie (then unsafe methods need Origin and CSRF as
//!   above). Missing or invalid credentials get 401 with a Basic challenge,
//!   never a redirect. Both at once is refused as ambiguous.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine;
use zeroize::Zeroizing;

use super::{AppState, FORM_LIMIT, SESSION_COOKIE, clear_cookie, internal_error, plain};
use crate::auth::{AuthError, Grant, SessionToken};

/// Header carrying the CSRF token for requests that are not HTML forms.
pub const CSRF_HEADER: &str = "x-csrf-token";
const BASIC_CHALLENGE: &str = "Basic realm=\"cloude_pool\", charset=\"UTF-8\"";
/// Longest accepted `Authorization` value: an app password is 4 + 19 + 1 +
/// 64 characters, the username at most 64 characters (256 bytes in UTF-8).
const MAX_AUTHORIZATION: usize = 1024;

/// An authenticated owner browser session, for handlers behind [`owner`].
#[derive(Clone)]
pub(crate) struct OwnerSession {
    pub(crate) grant: Grant,
    pub(crate) token: Arc<SessionToken>,
}

/// The authenticated principal of a `/dav` request.
#[derive(Clone, Debug)]
pub(crate) struct DavGrant(pub(crate) Grant);

/// GET, HEAD, and OPTIONS change nothing and need no CSRF token; every
/// other method, known or not, is treated as a mutation.
pub(crate) fn is_safe(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// DAV methods a read-only device may use. Anything else needs write
/// capability (default deny for unknown methods).
fn is_dav_read(method: &Method) -> bool {
    is_safe(method) || method.as_str() == "PROPFIND"
}

/// Values of our session cookie in the request: `None` if absent, and an
/// error if present more than once or malformed.
pub(crate) fn session_cookie(headers: &HeaderMap) -> Option<Result<SessionToken, ()>> {
    let mut found: Option<Result<SessionToken, ()>> = None;
    for value in headers.get_all(header::COOKIE) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for pair in text.split(';') {
            let Some((name, value)) = pair.trim().split_once('=') else {
                continue;
            };
            if name != SESSION_COOKIE {
                continue;
            }
            found = Some(match found {
                None => SessionToken::parse(value).ok_or(()),
                Some(_) => Err(()),
            });
        }
    }
    found
}

fn strip_default_port(host: &str) -> &str {
    host.strip_suffix(":443").unwrap_or(host)
}

/// Whether a browser request comes from our own origin. With an `Origin`
/// header it must be exactly `https://<Host>`. Without one (older
/// browsers), `Sec-Fetch-Site` must be absent or `same-origin`. Duplicated
/// headers fail.
pub(crate) fn same_origin(headers: &HeaderMap) -> bool {
    let single = |name: &str| {
        let mut values = headers.get_all(name).iter();
        match (values.next(), values.next()) {
            (Some(value), None) => Some(value.to_str().ok()),
            (None, _) => None,
            (Some(_), Some(_)) => Some(None),
        }
    };
    let Some(Some(host)) = single("host") else {
        return false;
    };
    match single("origin") {
        Some(Some(origin)) => origin.strip_prefix("https://").is_some_and(|rest| {
            strip_default_port(rest).eq_ignore_ascii_case(strip_default_port(host))
        }),
        Some(None) => false,
        None => matches!(single("sec-fetch-site"), None | Some(Some("same-origin"))),
    }
}

fn csrf_from_header(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(CSRF_HEADER).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok(),
        _ => None,
    }
}

#[derive(serde::Deserialize)]
struct CsrfField {
    csrf: String,
}

/// Checks the CSRF token of an unsafe owner request: the header, or for an
/// HTML form the `csrf` field (the body is buffered, at most
/// [`FORM_LIMIT`] bytes, and handed on unchanged).
async fn check_csrf(request: Request, token: &SessionToken) -> Result<Request, Response> {
    let refused = || plain(StatusCode::FORBIDDEN, "missing or invalid CSRF token");
    if let Some(presented) = csrf_from_header(request.headers()) {
        return if token.verify_csrf(presented) {
            Ok(request)
        } else {
            Err(refused())
        };
    }
    let is_form = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';').next().is_some_and(|mime| {
                mime.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            })
        });
    if !is_form {
        return Err(refused());
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, FORM_LIMIT).await else {
        return Err(plain(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large",
        ));
    };
    match serde_urlencoded::from_bytes::<CsrfField>(&bytes) {
        Ok(field) if token.verify_csrf(&field.csrf) => {
            Ok(Request::from_parts(parts, Body::from(bytes)))
        }
        _ => Err(refused()),
    }
}

/// Owner-only routes. Unauthenticated page loads go to the login page; API
/// calls and form posts without a session get 401 or a redirect, never data.
pub(crate) async fn owner(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if request.headers().contains_key(header::AUTHORIZATION) {
        return plain(
            StatusCode::FORBIDDEN,
            "device credentials cannot be used for administration",
        );
    }
    let is_api = {
        let path = request.uri().path();
        path == "/api" || path.starts_with("/api/")
    };
    let unauthenticated = |stale: bool| {
        let mut response = if is_api {
            plain(StatusCode::UNAUTHORIZED, "authentication required")
        } else {
            super::see_other("/login")
        };
        if stale {
            response
                .headers_mut()
                .insert(header::SET_COOKIE, clear_cookie());
        }
        response
    };
    let token = match session_cookie(request.headers()) {
        None => return unauthenticated(false),
        Some(Err(())) => return unauthenticated(true),
        Some(Ok(token)) => token,
    };
    let grant = match state.auth.session(&token).await {
        Ok(grant) => grant,
        Err(AuthError::InvalidCredentials) => return unauthenticated(true),
        Err(e) => return internal_error("session check", &e),
    };
    if !grant.can_administer() {
        return plain(StatusCode::FORBIDDEN, "not permitted");
    }
    let mut request = request;
    if !is_safe(request.method()) {
        if !same_origin(request.headers()) {
            return plain(StatusCode::FORBIDDEN, "cross-origin request refused");
        }
        request = match check_csrf(request, &token).await {
            Ok(request) => request,
            Err(response) => return response,
        };
    }
    request.extensions_mut().insert(OwnerSession {
        grant,
        token: Arc::new(token),
    });
    next.run(request).await
}

pub(crate) fn challenge(message: &'static str) -> Response {
    let mut response = plain(StatusCode::UNAUTHORIZED, message);
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static(BASIC_CHALLENGE),
    );
    response
}

/// Decodes `Basic <base64(user:password)>`. Anything else is `None`.
fn basic_credentials(value: &HeaderValue) -> Option<(String, Zeroizing<String>)> {
    if value.len() > MAX_AUTHORIZATION {
        return None;
    }
    let text = value.to_str().ok()?;
    let (scheme, encoded) = text.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .ok()?,
    );
    let text = std::str::from_utf8(&decoded).ok()?;
    let (user, password) = text.split_once(':')?;
    Some((user.to_owned(), Zeroizing::new(password.to_owned())))
}

/// The `/dav` boundary. File operations themselves arrive in M3; this
/// decides who may reach them and with which capability.
pub(crate) async fn dav(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let mut authorization = headers.get_all(header::AUTHORIZATION).iter();
    let authorization = match (authorization.next(), authorization.next()) {
        (_, Some(_)) => return plain(StatusCode::BAD_REQUEST, "ambiguous credentials"),
        (value, None) => value,
    };
    let cookie = session_cookie(headers);
    let grant = match (authorization, cookie) {
        (Some(_), Some(_)) => return plain(StatusCode::BAD_REQUEST, "ambiguous credentials"),
        (None, None) => return challenge("authentication required"),
        (Some(value), None) => {
            let Some((user, password)) = basic_credentials(value) else {
                return challenge("authentication required");
            };
            let grant = match state.auth.device(&user, &password).await {
                Ok(grant) => grant,
                Err(AuthError::InvalidCredentials) => return challenge("invalid credentials"),
                Err(e) => return internal_error("device check", &e),
            };
            // Device clients send no Origin; a browser page that does must
            // be our own.
            if !is_safe(request.method())
                && headers.contains_key(header::ORIGIN)
                && !same_origin(headers)
            {
                return plain(StatusCode::FORBIDDEN, "cross-origin request refused");
            }
            grant
        }
        (None, Some(cookie)) => {
            let Ok(token) = cookie else {
                return challenge("authentication required");
            };
            let grant = match state.auth.session(&token).await {
                Ok(grant) => grant,
                Err(AuthError::InvalidCredentials) => return challenge("authentication required"),
                Err(e) => return internal_error("session check", &e),
            };
            if !is_safe(request.method()) {
                if !same_origin(headers) {
                    return plain(StatusCode::FORBIDDEN, "cross-origin request refused");
                }
                // File bodies are not forms: the token travels in a header.
                if !csrf_from_header(headers).is_some_and(|t| token.verify_csrf(t)) {
                    return plain(StatusCode::FORBIDDEN, "missing or invalid CSRF token");
                }
            }
            grant
        }
    };
    if !is_dav_read(request.method()) && !grant.can_write() {
        // Authenticated: the refused body is read first (linger.rs).
        let (parts, body) = request.into_parts();
        let refused = plain(StatusCode::FORBIDDEN, "this device credential is read-only");
        return super::linger::refuse(&parts.headers, body, refused).await;
    }
    let mut request = request;
    request.extensions_mut().insert(DavGrant(grant));
    next.run(request).await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn origin_must_match_the_host_exactly() {
        let ok = |pairs| same_origin(&headers(pairs));
        assert!(ok(&[("host", "nas:8443"), ("origin", "https://nas:8443")]));
        assert!(ok(&[("host", "NAS"), ("origin", "https://nas:443")]));
        assert!(ok(&[("host", "nas")]));
        assert!(ok(&[("host", "nas"), ("sec-fetch-site", "same-origin")]));
        assert!(!ok(&[("host", "nas"), ("sec-fetch-site", "cross-site")]));
        assert!(!ok(&[("host", "nas"), ("sec-fetch-site", "same-site")]));
        assert!(!ok(&[("host", "nas:8443"), ("origin", "http://nas:8443")]));
        assert!(!ok(&[
            ("host", "nas:8443"),
            ("origin", "https://evil:8443")
        ]));
        assert!(!ok(&[("host", "nas:8443"), ("origin", "https://nas:8444")]));
        assert!(!ok(&[("host", "nas"), ("origin", "null")]));
        assert!(!ok(&[("origin", "https://nas")]));
        assert!(!ok(&[
            ("host", "nas"),
            ("origin", "https://nas"),
            ("origin", "https://evil")
        ]));
        assert!(!ok(&[
            ("host", "nas"),
            ("host", "evil"),
            ("origin", "https://nas")
        ]));
    }

    #[test]
    fn session_cookies_are_found_once_or_refused() {
        let token = "ab".repeat(32);
        let mut map = HeaderMap::new();
        map.append(
            header::COOKIE,
            HeaderValue::from_str(&format!("other=1; {SESSION_COOKIE}={token}")).unwrap(),
        );
        assert!(matches!(session_cookie(&map), Some(Ok(_))));
        map.append(
            header::COOKIE,
            HeaderValue::from_str(&format!("{SESSION_COOKIE}={token}")).unwrap(),
        );
        assert!(matches!(session_cookie(&map), Some(Err(()))));
        assert!(session_cookie(&headers(&[("cookie", "a=b")])).is_none());
        let mut bad = HeaderMap::new();
        bad.append(
            header::COOKIE,
            HeaderValue::from_str(&format!("{SESSION_COOKIE}=zz")).unwrap(),
        );
        assert!(matches!(session_cookie(&bad), Some(Err(()))));
    }

    #[test]
    fn basic_credentials_decode_strictly() {
        let value = |s: &str| HeaderValue::from_str(s).unwrap();
        // "owner:cpd-1-x" in base64.
        let (user, password) = basic_credentials(&value("Basic b3duZXI6Y3BkLTEteA==")).unwrap();
        assert_eq!(user, "owner");
        assert_eq!(password.as_str(), "cpd-1-x");
        assert!(basic_credentials(&value("basic b3duZXI6Y3BkLTEteA==")).is_some());
        for bad in [
            "Bearer b3duZXI6Y3BkLTEteA==",
            "Basic",
            "Basic !!!",
            "Basic b3duZXI=", // no colon
        ] {
            assert!(basic_credentials(&value(bad)).is_none(), "{bad}");
        }
        let long = format!("Basic {}", "A".repeat(MAX_AUTHORIZATION));
        assert!(basic_credentials(&value(&long)).is_none());
    }

    #[test]
    fn unknown_methods_are_mutations() {
        assert!(is_dav_read(&Method::GET));
        assert!(is_dav_read(&Method::from_bytes(b"PROPFIND").unwrap()));
        for method in [
            "PUT",
            "DELETE",
            "MKCOL",
            "MOVE",
            "COPY",
            "PROPPATCH",
            "LOCK",
            "UNLOCK",
            "POST",
            "FROB",
        ] {
            assert!(
                !is_dav_read(&Method::from_bytes(method.as_bytes()).unwrap()),
                "{method}"
            );
        }
        assert!(!is_safe(&Method::from_bytes(b"PROPFIND").unwrap()));
    }
}
