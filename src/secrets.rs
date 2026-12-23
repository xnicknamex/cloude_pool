//! Provider credentials, encrypted in the metadata database (M6-3, ADR 0014
//! section 4).
//!
//! The key is derived from the data key under its own label. The account id
//! and the generation are bound to each ciphertext, so a row cannot stand in
//! for another account's or for an older one. A plugin gets only the handle
//! of its own account, never the vault, a key, or the database.
//!
//! Nothing that goes wrong here says anything about stored objects: the
//! worst outcome is that the owner has to log in again.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use aes_gcm::aead::{AeadInOut, Nonce, Tag};
use aes_gcm::{Aes256Gcm, KeyInit};
use cloude_pool_backend::{BoxFuture, Credential, CredentialError, CredentialStore, Secret};
use sqlx::{SqliteConnection, SqlitePool};
use zeroize::Zeroizing;

use crate::hosts::AccountId;
use crate::keys::{KeyError, hkdf32, pool_id, random};
use crate::metadata::{BEGIN_READ, BEGIN_WRITE, MetadataStore, in_transaction};
use crate::storage::pool::PoolKeys;

const LABEL: &[u8] = b"cloude_pool provider secret v1";
const TAG_LEN: usize = 16;

/// Encrypts and stores the credentials of all accounts.
pub struct SecretVault {
    writer: SqlitePool,
    reader: SqlitePool,
    key_id: u32,
    key: Zeroizing<[u8; 32]>,
    /// Accounts whose plugin holds a newer credential than could be stored.
    undurable: Mutex<BTreeSet<AccountId>>,
}

impl fmt::Debug for SecretVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretVault")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl SecretVault {
    pub async fn open(store: &MetadataStore, keys: &PoolKeys) -> Result<Self, KeyError> {
        let pool = in_transaction(
            store.reader(),
            BEGIN_READ,
            async |conn: &mut SqliteConnection| pool_id(conn).await,
        )
        .await?;
        let key_id = keys.key_id().get();
        Ok(Self {
            writer: store.writer().clone(),
            reader: store.reader().clone(),
            key_id,
            key: hkdf32(
                pool.as_bytes(),
                keys.data_key().expose(),
                &[LABEL, &key_id.to_be_bytes()],
            )?,
            undurable: Mutex::default(),
        })
    }

    fn cipher(&self) -> Result<Aes256Gcm, KeyError> {
        Aes256Gcm::new_from_slice(&self.key[..]).map_err(|_| KeyError::Crypto("secret key length"))
    }

    fn aad(account: AccountId, generation: i64) -> [u8; 16] {
        let mut aad = [0; 16];
        aad[..8].copy_from_slice(&account.get().to_be_bytes());
        aad[8..].copy_from_slice(&generation.to_be_bytes());
        aad
    }

    /// Stores `secret` as the account's next generation. With `expected`,
    /// only if that is the current one (0: none yet); `None` means it was
    /// not. Without it, this write wins over any other.
    pub(crate) async fn store(
        &self,
        conn: &mut SqliteConnection,
        account: AccountId,
        secret: &Secret,
        expected: Option<u64>,
    ) -> Result<Option<u64>, KeyError> {
        let now = crate::clock::unix_now_ms().ok_or(KeyError::Clock)?;
        let current: i64 = sqlx::query_scalar(
            "SELECT COALESCE((SELECT generation FROM account_secrets WHERE account_id = ?), 0)",
        )
        .bind(account.get())
        .fetch_one(&mut *conn)
        .await?;
        if expected.is_some_and(|e| i64::try_from(e) != Ok(current)) {
            return Ok(None);
        }
        let generation = current
            .checked_add(1)
            .ok_or(KeyError::Crypto("generations exhausted"))?;
        let nonce = *random::<12>()?;
        let mut sealed = Zeroizing::new(secret.expose().as_bytes().to_vec());
        let tag = self
            .cipher()?
            .encrypt_inout_detached(
                &Nonce::<Aes256Gcm>::from(nonce),
                &Self::aad(account, generation),
                sealed.as_mut_slice().into(),
            )
            .map_err(|_| KeyError::Crypto("AES-GCM seal"))?;
        sealed.extend_from_slice(tag.as_slice());
        sqlx::query(
            "INSERT INTO account_secrets \
             (account_id, key_id, generation, nonce, ciphertext, updated_at_ms) \
             VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (account_id) DO UPDATE SET \
             key_id = excluded.key_id, generation = excluded.generation, \
             nonce = excluded.nonce, ciphertext = excluded.ciphertext, \
             updated_at_ms = excluded.updated_at_ms",
        )
        .bind(account.get())
        .bind(i64::from(self.key_id))
        .bind(generation)
        .bind(&nonce[..])
        .bind(&sealed[..])
        .bind(now)
        .execute(&mut *conn)
        .await?;
        Ok(u64::try_from(generation).ok())
    }

    async fn load(&self, account: AccountId) -> Result<Option<Credential>, KeyError> {
        let row: Option<(i64, i64, Vec<u8>, Vec<u8>)> = sqlx::query_as(
            "SELECT key_id, generation, nonce, ciphertext FROM account_secrets \
             WHERE account_id = ?",
        )
        .bind(account.get())
        .fetch_optional(&self.reader)
        .await?;
        let Some((key_id, generation, nonce, mut sealed)) = row else {
            return Ok(None);
        };
        if key_id != i64::from(self.key_id) {
            return Err(KeyError::Crypto("credential under another data key"));
        }
        let damaged = || KeyError::Corrupt("a stored credential is damaged".into());
        let nonce = <[u8; 12]>::try_from(nonce).map_err(|_| damaged())?;
        let tag = sealed.split_off(sealed.len().checked_sub(TAG_LEN).ok_or_else(damaged)?);
        let tag = Tag::<Aes256Gcm>::try_from(&tag[..]).map_err(|_| damaged())?;
        let mut text = Zeroizing::new(sealed);
        self.cipher()?
            .decrypt_inout_detached(
                &Nonce::<Aes256Gcm>::from(nonce),
                &Self::aad(account, generation),
                text.as_mut_slice().into(),
                &tag,
            )
            .map_err(|_| damaged())?;
        let text = std::str::from_utf8(&text).map_err(|_| damaged())?;
        Ok(Some(Credential {
            secret: Secret::new(text),
            generation: u64::try_from(generation).map_err(|_| damaged())?,
        }))
    }

    /// The handle the plugin of `account` gets.
    pub fn handle(self: &Arc<Self>, account: AccountId) -> Arc<dyn CredentialStore> {
        Arc::new(Handle {
            vault: Arc::clone(self),
            account,
        })
    }

    fn undurable(&self) -> MutexGuard<'_, BTreeSet<AccountId>> {
        // A panic elsewhere cannot leave a plain set inconsistent.
        self.undurable
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the last new credential of `account` could not be stored: it
    /// works until the daemon stops, then the owner may have to log in again.
    pub fn is_undurable(&self, account: AccountId) -> bool {
        self.undurable().contains(&account)
    }

    pub(crate) fn mark_durable(&self, account: AccountId) {
        self.undurable().remove(&account);
    }
}

struct Handle {
    vault: Arc<SecretVault>,
    account: AccountId,
}

impl CredentialStore for Handle {
    fn current(&self) -> BoxFuture<'_, Result<Option<Credential>, CredentialError>> {
        Box::pin(async {
            self.vault
                .load(self.account)
                .await
                .map_err(|e| CredentialError::Storage(e.to_string()))
        })
    }

    fn replace(
        &self,
        new: Secret,
        expected_generation: u64,
    ) -> BoxFuture<'_, Result<u64, CredentialError>> {
        Box::pin(async move {
            if new.expose().is_empty() {
                return Err(CredentialError::Storage("an empty credential".into()));
            }
            let stored = in_transaction(
                &self.vault.writer,
                BEGIN_WRITE,
                async |conn: &mut SqliteConnection| {
                    self.vault
                        .store(conn, self.account, &new, Some(expected_generation))
                        .await
                },
            )
            .await;
            match stored {
                Ok(Some(generation)) => {
                    self.vault.mark_durable(self.account);
                    Ok(generation)
                }
                Ok(None) => Err(CredentialError::Stale),
                Err(e) => {
                    self.vault.undurable().insert(self.account);
                    Err(CredentialError::Storage(e.to_string()))
                }
            }
        })
    }
}

/// A credential under test: held in memory until the account it reaches is
/// known to be the right one.
pub(crate) struct TrialCredential(Mutex<Credential>);

impl TrialCredential {
    pub(crate) fn new(secret: Secret) -> Self {
        Self(Mutex::new(Credential {
            secret,
            generation: 1,
        }))
    }

    /// The credential now: the plugin may have rotated it while testing.
    pub(crate) fn get(&self) -> Credential {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Credential> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl CredentialStore for TrialCredential {
    fn current(&self) -> BoxFuture<'_, Result<Option<Credential>, CredentialError>> {
        Box::pin(async { Ok(Some(self.get())) })
    }

    fn replace(
        &self,
        new: Secret,
        expected_generation: u64,
    ) -> BoxFuture<'_, Result<u64, CredentialError>> {
        Box::pin(async move {
            let mut held = self.lock();
            if held.generation != expected_generation {
                return Err(CredentialError::Stale);
            }
            held.secret = new;
            held.generation += 1;
            Ok(held.generation)
        })
    }
}
