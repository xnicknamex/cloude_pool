//! Request paths, `Destination` headers, and hrefs of the `/dav` space.
//!
//! A request path is percent-decoded segment by segment. A segment that
//! decodes to a `/` (an encoded separator) or to invalid UTF-8 is refused
//! rather than reinterpreted, and every segment must pass the namespace's
//! naming profile, so `..`, control characters, and reserved names never
//! reach the namespace. Hrefs in replies percent-encode everything but
//! unreserved characters.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use crate::namespace::{NamespacePath, PathError};

/// The mount point of the WebDAV space.
pub const PREFIX: &str = "/dav";

/// Characters percent-encoded in an href segment: all but RFC 3986
/// unreserved characters.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HrefError {
    #[error("the path is outside {PREFIX}")]
    OutsideDav,
    #[error("the path is not valid percent-encoded UTF-8")]
    BadEncoding,
    #[error("the path contains an encoded separator")]
    EncodedSeparator,
    #[error(transparent)]
    Invalid(#[from] PathError),
    #[error("the destination is on another server")]
    OtherServer,
    #[error("the destination is not a valid URI")]
    BadUri,
}

/// The namespace path of a request path such as `/dav/My%20Files/a.txt`.
pub fn path_of(uri_path: &str) -> Result<NamespacePath, HrefError> {
    path_under(PREFIX, uri_path)
}

/// [`path_of`] for a space mounted at `prefix` (the file browser's too).
pub(crate) fn path_under(prefix: &str, uri_path: &str) -> Result<NamespacePath, HrefError> {
    let rest = if uri_path == prefix {
        ""
    } else {
        uri_path
            .strip_prefix(prefix)
            .and_then(|r| r.strip_prefix('/'))
            .ok_or(HrefError::OutsideDav)?
    };
    let mut decoded = String::with_capacity(rest.len() + 1);
    for segment in rest.split('/').filter(|s| !s.is_empty()) {
        let name = percent_decode_str(segment)
            .decode_utf8()
            .map_err(|_| HrefError::BadEncoding)?;
        if name.contains('/') {
            return Err(HrefError::EncodedSeparator);
        }
        decoded.push('/');
        decoded.push_str(&name);
    }
    if decoded.is_empty() {
        decoded.push('/');
    }
    Ok(NamespacePath::parse(&decoded)?)
}

/// The namespace path a `Destination` header names. It must be an absolute
/// path, or an absolute URI on the same authority as the request's `Host`.
pub fn destination(value: &str, host: Option<&str>) -> Result<NamespacePath, HrefError> {
    if value.starts_with('/') {
        let uri: axum::http::Uri = value.parse().map_err(|_| HrefError::BadUri)?;
        return path_of(uri.path());
    }
    let uri: axum::http::Uri = value.parse().map_err(|_| HrefError::BadUri)?;
    let scheme = uri.scheme_str().ok_or(HrefError::BadUri)?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return Err(HrefError::OtherServer);
    }
    let authority = uri.authority().ok_or(HrefError::BadUri)?;
    let same = host.is_some_and(|h| h.eq_ignore_ascii_case(authority.as_str()));
    if !same {
        return Err(HrefError::OtherServer);
    }
    path_of(uri.path())
}

/// The href of `path`, with a trailing slash for a collection.
pub fn href(path: &NamespacePath, collection: bool) -> String {
    href_under(PREFIX, path, collection)
}

/// [`href`] for a space mounted at `prefix`.
pub(crate) fn href_under(prefix: &str, path: &NamespacePath, collection: bool) -> String {
    let mut out = String::from(prefix);
    for name in path.components() {
        out.push('/');
        out.extend(utf8_percent_encode(name.as_str(), SEGMENT));
    }
    if collection || path.is_root() {
        out.push('/');
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn p(path: &str) -> NamespacePath {
        NamespacePath::parse(path).unwrap()
    }

    #[test]
    fn request_paths_decode_segment_by_segment() {
        assert_eq!(path_of("/dav").unwrap(), NamespacePath::root());
        assert_eq!(path_of("/dav/").unwrap(), NamespacePath::root());
        assert_eq!(path_of("/dav/a%20b/c.txt").unwrap(), p("/a b/c.txt"));
        assert_eq!(path_of("/dav//a///b/").unwrap(), p("/a/b"));
        assert_eq!(path_of("/dav/%C3%A4").unwrap(), p("/ä"));
        assert_eq!(path_of("/davx"), Err(HrefError::OutsideDav));
        assert_eq!(path_of("/other/a"), Err(HrefError::OutsideDav));
        assert_eq!(path_of("/dav/a%2Fb"), Err(HrefError::EncodedSeparator));
        assert_eq!(path_of("/dav/a%2fb"), Err(HrefError::EncodedSeparator));
        assert_eq!(path_of("/dav/%FF"), Err(HrefError::BadEncoding));
        for bad in [
            "/dav/..",
            "/dav/a/%2E%2E",
            "/dav/a%5Cb",
            "/dav/a%00",
            "/dav/nul.txt",
        ] {
            assert!(matches!(path_of(bad), Err(HrefError::Invalid(_))), "{bad}");
        }
    }

    #[test]
    fn destinations_must_stay_on_this_server() {
        let host = Some("pool.test:8443");
        assert_eq!(destination("/dav/x", host).unwrap(), p("/x"));
        assert_eq!(
            destination("https://pool.test:8443/dav/a%20b", host).unwrap(),
            p("/a b")
        );
        assert_eq!(
            destination("https://POOL.test:8443/dav/x", host).unwrap(),
            p("/x")
        );
        for other in [
            "https://evil.test/dav/x",
            "https://pool.test/dav/x",
            "ftp://pool.test:8443/dav/x",
        ] {
            assert_eq!(
                destination(other, host),
                Err(HrefError::OtherServer),
                "{other}"
            );
        }
        assert_eq!(
            destination("https://pool.test:8443/dav/x", None),
            Err(HrefError::OtherServer)
        );
        assert_eq!(
            destination("https://pool.test:8443/admin/x", host),
            Err(HrefError::OutsideDav)
        );
        assert_eq!(destination("not a uri", host), Err(HrefError::BadUri));
    }

    #[test]
    fn hrefs_encode_and_mark_collections() {
        assert_eq!(href(&NamespacePath::root(), true), "/dav/");
        assert_eq!(
            href(&p("/a b/ä#%.txt"), false),
            "/dav/a%20b/%C3%A4%23%25.txt"
        );
        assert_eq!(href(&p("/dir"), true), "/dav/dir/");
        assert_eq!(
            path_of(&href(&p("/a b/ä~-_.x"), false)).unwrap(),
            p("/a b/ä~-_.x")
        );
    }
}
