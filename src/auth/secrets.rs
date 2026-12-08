//! Secret values that cross the API boundary: session tokens, CSRF tokens,
//! device app passwords, and the owner password. None of them prints its
//! value through `Debug`, and their bytes are zeroized when dropped.

use std::fmt;

use hmac::{KeyInit, Mac};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use super::{AuthError, DeviceId};

type HmacSha256 = hmac::Hmac<Sha256>;

const CSRF_CONTEXT: &[u8] = b"cloude_pool csrf v1";
const DEVICE_CONTEXT: &[u8] = b"cloude_pool device v1";
const APP_PASSWORD_PREFIX: &str = "cpd-";

/// Characters of an owner password, after NFKC normalization.
pub const MIN_PASSWORD_CHARS: usize = 12;
pub const MAX_PASSWORD_CHARS: usize = 256;

pub(super) fn random32() -> Result<Zeroizing<[u8; 32]>, AuthError> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(bytes.as_mut_slice()).map_err(|e| AuthError::Random(e.to_string()))?;
    Ok(bytes)
}

fn hex_into(text: &str, out: &mut [u8; 32]) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return false;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    for (i, [hi, lo]) in bytes.as_chunks::<2>().0.iter().enumerate() {
        match (digit(*hi), digit(*lo)) {
            (Some(hi), Some(lo)) => out[i] = (hi << 4) | lo,
            _ => return false,
        }
    }
    true
}

/// An owner browser session token: 32 random bytes, sent as 64 lowercase
/// hex characters in a cookie. Only its SHA-256 is stored.
pub struct SessionToken(Zeroizing<[u8; 32]>);

impl SessionToken {
    pub(super) fn generate() -> Result<Self, AuthError> {
        Ok(Self(random32()?))
    }

    /// Parses the cookie value; anything malformed is simply not a session.
    pub fn parse(text: &str) -> Option<Self> {
        let mut bytes = Zeroizing::new([0u8; 32]);
        hex_into(text, &mut bytes).then_some(Self(bytes))
    }

    pub fn to_text(&self) -> Zeroizing<String> {
        Zeroizing::new(crate::storage::format::hex(self.0.as_slice()))
    }

    pub(super) fn lookup_hash(&self) -> [u8; 32] {
        Sha256::digest(self.0.as_slice()).into()
    }

    fn csrf_mac(&self) -> HmacSha256 {
        // HMAC accepts keys of any length; 32 bytes cannot fail.
        let mut mac = <HmacSha256 as KeyInit>::new_from_slice(self.0.as_slice())
            .unwrap_or_else(|_| unreachable!("HMAC takes any key length"));
        mac.update(CSRF_CONTEXT);
        mac
    }

    /// The CSRF token bound to this session, for forms and request headers.
    /// It is derived, not stored: it is valid exactly while the session is.
    pub fn csrf_token(&self) -> String {
        crate::storage::format::hex(&self.csrf_mac().finalize().into_bytes())
    }

    /// Constant-time check of a presented CSRF token.
    pub fn verify_csrf(&self, presented: &str) -> bool {
        let mut tag = [0u8; 32];
        hex_into(presented, &mut tag) && self.csrf_mac().verify_slice(&tag).is_ok()
    }
}

impl fmt::Debug for SessionToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionToken(..)")
    }
}

/// A device app password: `cpd-<device id>-<64 hex characters>`. The id is
/// public and selects the credential; the 32-byte secret is checked against
/// an HMAC verifier in constant time.
pub struct AppPassword {
    id: DeviceId,
    secret: Zeroizing<[u8; 32]>,
}

impl AppPassword {
    pub(super) fn generate(id: DeviceId) -> Result<Self, AuthError> {
        Ok(Self {
            id,
            secret: random32()?,
        })
    }

    pub fn parse(text: &str) -> Option<Self> {
        let rest = text.strip_prefix(APP_PASSWORD_PREFIX)?;
        let (id, secret_hex) = rest.split_once('-')?;
        if id.is_empty() || id.len() > 19 || !id.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let id = DeviceId::new(id.parse().ok()?);
        let mut secret = Zeroizing::new([0u8; 32]);
        hex_into(secret_hex, &mut secret).then_some(Self { id, secret })
    }

    pub fn id(&self) -> DeviceId {
        self.id
    }

    pub fn to_text(&self) -> Zeroizing<String> {
        Zeroizing::new(format!(
            "{APP_PASSWORD_PREFIX}{}-{}",
            self.id.get(),
            crate::storage::format::hex(self.secret.as_slice())
        ))
    }

    fn mac(&self) -> HmacSha256 {
        let mut mac = <HmacSha256 as KeyInit>::new_from_slice(self.secret.as_slice())
            .unwrap_or_else(|_| unreachable!("HMAC takes any key length"));
        mac.update(DEVICE_CONTEXT);
        mac.update(&self.id.get().to_be_bytes());
        mac
    }

    pub(super) fn verifier(&self) -> [u8; 32] {
        self.mac().finalize().into_bytes().into()
    }

    pub(super) fn matches(&self, verifier: &[u8]) -> bool {
        self.mac().verify_slice(verifier).is_ok()
    }
}

impl fmt::Debug for AppPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AppPassword({:?}, ..)", self.id)
    }
}

/// The owner's password, NFKC-normalized, 12 to 256 characters, without
/// control characters.
pub struct Password(Zeroizing<String>);

impl Password {
    pub fn new(text: &str) -> Result<Self, AuthError> {
        let normalized: Zeroizing<String> = Zeroizing::new(text.nfkc().collect());
        let chars = normalized.chars().count();
        if chars < MIN_PASSWORD_CHARS {
            return Err(AuthError::InvalidPassword("shorter than 12 characters"));
        }
        if chars > MAX_PASSWORD_CHARS {
            return Err(AuthError::InvalidPassword("longer than 256 characters"));
        }
        if normalized.chars().any(char::is_control) {
            return Err(AuthError::InvalidPassword("contains control characters"));
        }
        Ok(Self(normalized))
    }

    /// For checking a login attempt: never rejected for its shape, so a
    /// malformed attempt costs the same as a wrong one.
    pub fn attempt(text: &str) -> Self {
        let mut normalized: Zeroizing<String> = Zeroizing::new(text.nfkc().collect());
        if normalized.len() > 4 * MAX_PASSWORD_CHARS {
            let mut end = 4 * MAX_PASSWORD_CHARS;
            while !normalized.is_char_boundary(end) {
                end -= 1;
            }
            normalized.truncate(end);
        }
        Self(normalized)
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(..)")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn session_tokens_round_trip_and_bind_csrf() {
        let token = SessionToken::generate().unwrap();
        let text = token.to_text();
        assert_eq!(text.len(), 64);
        let parsed = SessionToken::parse(&text).unwrap();
        assert_eq!(parsed.lookup_hash(), token.lookup_hash());
        let csrf = token.csrf_token();
        assert!(parsed.verify_csrf(&csrf));
        let other = SessionToken::generate().unwrap();
        assert!(!other.verify_csrf(&csrf));
        assert!(!token.verify_csrf(&csrf.to_uppercase()));
        assert!(!token.verify_csrf(""));
        assert!(!token.verify_csrf(&csrf[..63]));
        for bad in ["", "zz", &text[..63], &text.to_uppercase()] {
            assert!(SessionToken::parse(bad).is_none(), "{bad}");
        }
        assert_eq!(format!("{token:?}"), "SessionToken(..)");
    }

    #[test]
    fn app_passwords_parse_strictly_and_verify() {
        let password = AppPassword::generate(DeviceId::new(42)).unwrap();
        let text = password.to_text();
        assert!(text.starts_with("cpd-42-"));
        let parsed = AppPassword::parse(&text).unwrap();
        assert_eq!(parsed.id(), DeviceId::new(42));
        let verifier = password.verifier();
        assert!(parsed.matches(&verifier));
        // The verifier binds the id: the same secret under another id fails.
        let moved = AppPassword::parse(&text.replacen("cpd-42-", "cpd-43-", 1)).unwrap();
        assert!(!moved.matches(&verifier));
        let mut flipped = verifier;
        flipped[0] ^= 1;
        assert!(!parsed.matches(&flipped));
        for bad in [
            "",
            "cpd-42",
            "cpd--00",
            "cpx-42-00",
            "cpd-+4-0000000000000000000000000000000000000000000000000000000000000000",
            "cpd-42-000000000000000000000000000000000000000000000000000000000000000",
        ] {
            assert!(AppPassword::parse(bad).is_none(), "{bad}");
        }
        assert!(!format!("{password:?}").contains(&text[7..]));
    }

    #[test]
    fn owner_passwords_are_normalized_and_bounded() {
        assert!(Password::new("short").is_err());
        assert!(Password::new(&"x".repeat(257)).is_err());
        assert!(Password::new("twelve chars\u{7}").is_err());
        assert!(Password::new("correct horse").is_ok());
        // NFKC: a full-width and an ASCII spelling are the same password.
        let wide = Password::new("ｃｏｒｒｅｃｔ ｈｏｒｓｅ").unwrap();
        assert_eq!(wide.as_bytes(), b"correct horse");
        assert!(Password::attempt(&"y".repeat(5000)).as_bytes().len() <= 1024);
        assert_eq!(format!("{wide:?}"), "Password(..)");
    }
}
