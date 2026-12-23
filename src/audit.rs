//! The audit log (M6-7, ADR 0014 section 8): what the owner, or a command on
//! the server, changed. Most entries are written by the triggers of migration
//! 0018; [`record`] adds those that are more than one row change. No entry
//! holds a credential or a setting's value.

use sqlx::{SqliteConnection, SqlitePool};

use crate::metadata::MetadataStore;

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct AuditEntry {
    pub id: i64,
    pub at_ms: i64,
    pub action: String,
    pub subject: String,
}

/// Reads the log.
#[derive(Clone, Debug)]
pub struct AuditLog {
    reader: SqlitePool,
}

impl AuditLog {
    pub fn new(store: &MetadataStore) -> Self {
        Self {
            reader: store.reader().clone(),
        }
    }

    /// The newest entries first; with `before`, only older ones than that id.
    pub async fn entries(
        &self,
        before: Option<i64>,
        limit: u32,
    ) -> Result<Vec<AuditEntry>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, at_ms, action, subject FROM audit_log WHERE id < ? \
             ORDER BY id DESC LIMIT ?",
        )
        .bind(before.unwrap_or(i64::MAX))
        .bind(limit)
        .fetch_all(&self.reader)
        .await
    }
}

/// Adds an entry in the transaction of the change it is about. `subject`
/// must hold no secret.
pub(crate) async fn record(
    conn: &mut SqliteConnection,
    action: &'static str,
    subject: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO audit_log (action, subject) VALUES (?, ?)")
        .bind(action)
        .bind(subject)
        .execute(conn)
        .await
        .map(|_| ())
}
