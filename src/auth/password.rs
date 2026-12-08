//! Argon2id password hashing on blocking threads, at most a fixed number at
//! once. A hash that would exceed the bound is refused immediately rather
//! than queued, so login floods cannot pile up memory or CPU work.

use std::sync::Arc;

use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use tokio::sync::Semaphore;

use super::AuthError;
use super::secrets::Password;

/// OWASP's first Argon2id configuration: 19 MiB, two passes, one lane.
pub const M_COST_KIB: u32 = 19 * 1024;
pub const T_COST: u32 = 2;
pub const P_COST: u32 = 1;

/// Stored hashes with larger parameters are refused before any work, so a
/// tampered database cannot make one login consume unbounded memory or time.
const MAX_M_COST_KIB: u32 = 256 * 1024;
const MAX_T_COST: u32 = 16;
const MAX_P_COST: u32 = 8;

#[derive(Debug, Clone)]
pub(super) struct Hasher {
    permits: Arc<Semaphore>,
}

impl Hasher {
    pub(super) fn new(concurrent: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(concurrent)),
        }
    }

    fn argon(params: Params) -> Argon2<'static> {
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
    }

    /// A new PHC hash of `password` with a random salt.
    pub(super) async fn hash(&self, password: &Password) -> Result<String, AuthError> {
        let permit = Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| AuthError::Busy)?;
        let salt = super::secrets::random32()?;
        let input = zeroize::Zeroizing::new(password.as_bytes().to_vec());
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let params = Params::new(M_COST_KIB, T_COST, P_COST, None)
                .map_err(|e| AuthError::Hash(e.to_string()))?;
            Self::argon(params)
                .hash_password_with_salt(&input, &salt[..16])
                .map(|hash| hash.to_string())
                .map_err(|e| AuthError::Hash(e.to_string()))
        })
        .await
        .map_err(|e| AuthError::Worker(e.to_string()))?
    }

    /// Whether `password` matches the stored PHC hash. Malformed or
    /// out-of-bounds stored hashes are errors, not mismatches.
    pub(super) async fn verify(
        &self,
        password: &Password,
        stored: &str,
    ) -> Result<bool, AuthError> {
        let permit = Arc::clone(&self.permits)
            .try_acquire_owned()
            .map_err(|_| AuthError::Busy)?;
        let stored = stored.to_owned();
        let input = zeroize::Zeroizing::new(password.as_bytes().to_vec());
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let hash = PasswordHash::new(&stored)
                .map_err(|e| AuthError::Corrupt(format!("password hash: {e}")))?;
            if hash.algorithm.as_str() != "argon2id" {
                return Err(AuthError::Corrupt("password hash is not Argon2id".into()));
            }
            let params = Params::try_from(&hash)
                .map_err(|e| AuthError::Corrupt(format!("password hash parameters: {e}")))?;
            if params.m_cost() > MAX_M_COST_KIB
                || params.t_cost() > MAX_T_COST
                || params.p_cost() > MAX_P_COST
            {
                return Err(AuthError::Corrupt(
                    "password hash parameters exceed the bound".into(),
                ));
            }
            match Self::argon(params).verify_password(&input, &hash) {
                Ok(()) => Ok(true),
                Err(argon2::password_hash::Error::PasswordInvalid) => Ok(false),
                Err(e) => Err(AuthError::Hash(e.to_string())),
            }
        })
        .await
        .map_err(|e| AuthError::Worker(e.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    async fn hashes_verify_and_bound_their_inputs() {
        let hasher = Hasher::new(2);
        let password = Password::new("correct horse battery").unwrap();
        let hash = hasher.hash(&password).await.unwrap();
        assert!(
            hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "{hash}"
        );
        assert!(hasher.verify(&password, &hash).await.unwrap());
        let wrong = Password::attempt("correct horse battery!");
        assert!(!hasher.verify(&wrong, &hash).await.unwrap());
        // Salted: the same password hashes differently.
        assert_ne!(hasher.hash(&password).await.unwrap(), hash);

        let huge = hash.replace("m=19456", "m=4194304");
        assert!(matches!(
            hasher.verify(&password, &huge).await,
            Err(AuthError::Corrupt(_))
        ));
        let argon2i = hash.replace("$argon2id$", "$argon2i$");
        assert!(matches!(
            hasher.verify(&password, &argon2i).await,
            Err(AuthError::Corrupt(_))
        ));
        assert!(hasher.verify(&password, "not a hash").await.is_err());
    }

    #[tokio::test]
    async fn work_beyond_the_bound_is_refused_not_queued() {
        let hasher = Hasher::new(1);
        let held = Arc::clone(&hasher.permits).try_acquire_owned().unwrap();
        let password = Password::new("correct horse battery").unwrap();
        assert!(matches!(hasher.hash(&password).await, Err(AuthError::Busy)));
        drop(held);
        assert!(hasher.hash(&password).await.is_ok());
    }
}
