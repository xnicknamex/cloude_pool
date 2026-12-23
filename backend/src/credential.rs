//! Provider credentials (ADR 0012 section 13): the core stores them, the
//! plugin speaks the provider's protocol.

use std::fmt;

use zeroize::Zeroizing;

use crate::backend::BoxFuture;

/// A credential's text. Wiped from memory on drop and never printed; keep
/// it out of errors and logs.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(text: impl Into<String>) -> Self {
        Self(Zeroizing::new(text.into()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// An account's credential as stored now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credential {
    pub secret: Secret,
    /// Rises with every replacement; at least 1.
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CredentialError {
    /// Someone else replaced it, for example the owner: read it again.
    #[error("the credential was replaced meanwhile")]
    Stale,
    /// It could not be read or stored. A plugin whose new credential could
    /// not be stored may go on with it in memory; the core tells the owner.
    #[error("credential storage: {0}")]
    Storage(String),
}

/// The credential of one account, and of no other.
///
/// A plugin that gets a new credential from the provider (a rotated refresh
/// token) calls [`Self::replace`] before it uses it for anything else, and
/// refreshes one at a time. A missing or refused credential is
/// [`BackendError::AuthExpired`](crate::BackendError::AuthExpired) of the
/// operation, not a failure to open the account.
pub trait CredentialStore: Send + Sync {
    /// `None` if the account has none yet.
    fn current(&self) -> BoxFuture<'_, Result<Option<Credential>, CredentialError>>;

    /// Stores `new` durably if `expected_generation` is still the current
    /// one (0 if there is none), and returns its generation.
    fn replace(
        &self,
        new: Secret,
        expected_generation: u64,
    ) -> BoxFuture<'_, Result<u64, CredentialError>>;
}
