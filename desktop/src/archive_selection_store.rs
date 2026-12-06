//! Build archives picked for a draft, kept across restarts until published.
//!
//! Only the file's location and a cheap identity (size, modification time,
//! and device/inode where the platform has them) are stored. Nothing is
//! copied or hashed here: the archive is copied and hashed only when the
//! publisher starts publishing, and the identity decides whether the file on
//! disk is still the one that was picked.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arcadestr_core::storage::Database;
use sqlx::Row;

/// Selections older than this were abandoned with their draft.
pub const ARCHIVE_SELECTION_RETENTION_SECS: u64 = 180 * 24 * 60 * 60;

/// The picked file's identity at selection time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredIdentity {
    pub size: u64,
    pub modified_unix_nanos: Option<i64>,
    pub device: Option<u64>,
    pub inode: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSelection {
    pub selection_id: String,
    pub publisher_npub: String,
    pub source_path: PathBuf,
    pub filename: String,
    pub identity: StoredIdentity,
    pub created_at: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StoreError {
    UnsupportedPath,
    InvalidRecord,
    Storage,
}

fn storage(error: sqlx::Error) -> StoreError {
    tracing::warn!(name: "archive.selection.store.failed", error = %error, "archive selection storage failed");
    StoreError::Storage
}

/// Modification time as nanoseconds since the epoch, when it fits.
pub fn unix_nanos(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok())
}

/// The modification time a stored nanosecond count stands for.
pub fn from_unix_nanos(nanos: i64) -> Option<SystemTime> {
    u64::try_from(nanos)
        .ok()
        .and_then(|nanos| UNIX_EPOCH.checked_add(Duration::from_nanos(nanos)))
}

// SQLite integers are signed; device and inode numbers round-trip bit for bit.
fn to_sql(value: u64) -> i64 {
    i64::from_ne_bytes(value.to_ne_bytes())
}

fn from_sql(value: i64) -> u64 {
    u64::from_ne_bytes(value.to_ne_bytes())
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

pub struct ArchiveSelectionStore {
    database: Arc<Database>,
}

impl ArchiveSelectionStore {
    pub fn new(database: Arc<Database>) -> Self {
        Self { database }
    }

    pub async fn insert(&self, record: &StoredSelection) -> Result<(), StoreError> {
        let path = record
            .source_path
            .to_str()
            .ok_or(StoreError::UnsupportedPath)?;
        let size = i64::try_from(record.identity.size).map_err(|_| StoreError::InvalidRecord)?;
        let created_at = i64::try_from(record.created_at).map_err(|_| StoreError::InvalidRecord)?;
        sqlx::query(
            "INSERT INTO archive_selections (selection_id, publisher_npub, source_path, filename, size, modified_unix_nanos, device, inode, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.selection_id)
        .bind(&record.publisher_npub)
        .bind(path)
        .bind(&record.filename)
        .bind(size)
        .bind(record.identity.modified_unix_nanos)
        .bind(record.identity.device.map(to_sql))
        .bind(record.identity.inode.map(to_sql))
        .bind(created_at)
        .execute(self.database.pool())
        .await
        .map_err(storage)?;
        Ok(())
    }

    /// The selection, only for the publisher that picked it. Another
    /// account's selection reads as missing, never as someone else's file.
    pub async fn get(
        &self,
        selection_id: &str,
        publisher_npub: &str,
    ) -> Result<Option<StoredSelection>, StoreError> {
        let Some(row) = sqlx::query(
            "SELECT selection_id, publisher_npub, source_path, filename, size, modified_unix_nanos, device, inode, created_at FROM archive_selections WHERE selection_id = ? AND publisher_npub = ?",
        )
        .bind(selection_id)
        .bind(publisher_npub)
        .fetch_optional(self.database.pool())
        .await
        .map_err(storage)?
        else {
            return Ok(None);
        };
        let invalid = |_| StoreError::InvalidRecord;
        let size: i64 = row.try_get("size").map_err(invalid)?;
        let created_at: i64 = row.try_get("created_at").map_err(invalid)?;
        let device: Option<i64> = row.try_get("device").map_err(invalid)?;
        let inode: Option<i64> = row.try_get("inode").map_err(invalid)?;
        Ok(Some(StoredSelection {
            selection_id: row.try_get("selection_id").map_err(invalid)?,
            publisher_npub: row.try_get("publisher_npub").map_err(invalid)?,
            source_path: PathBuf::from(row.try_get::<String, _>("source_path").map_err(invalid)?),
            filename: row.try_get("filename").map_err(invalid)?,
            identity: StoredIdentity {
                size: u64::try_from(size).map_err(|_| StoreError::InvalidRecord)?,
                modified_unix_nanos: row.try_get("modified_unix_nanos").map_err(invalid)?,
                device: device.map(from_sql),
                inode: inode.map(from_sql),
            },
            created_at: u64::try_from(created_at).map_err(|_| StoreError::InvalidRecord)?,
        }))
    }

    pub async fn remove(
        &self,
        selection_id: &str,
        publisher_npub: &str,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "DELETE FROM archive_selections WHERE selection_id = ? AND publisher_npub = ?",
        )
        .bind(selection_id)
        .bind(publisher_npub)
        .execute(self.database.pool())
        .await
        .map_err(storage)?;
        Ok(result.rows_affected() > 0)
    }

    /// Drop selections abandoned long ago with their drafts.
    pub async fn prune_expired(&self) -> Result<u64, StoreError> {
        let cutoff = now_secs().saturating_sub(ARCHIVE_SELECTION_RETENTION_SECS);
        let cutoff = i64::try_from(cutoff).map_err(|_| StoreError::InvalidRecord)?;
        let result = sqlx::query("DELETE FROM archive_selections WHERE created_at < ?")
            .bind(cutoff)
            .execute(self.database.pool())
            .await
            .map_err(storage)?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn store() -> (tempfile::TempDir, ArchiveSelectionStore) {
        let dir = tempfile::tempdir().expect("temp dir");
        let database = Database::new(&dir.path().join("selections.db"))
            .await
            .expect("database migrates");
        (dir, ArchiveSelectionStore::new(Arc::new(database)))
    }

    fn record(id: &str, publisher: &str) -> StoredSelection {
        StoredSelection {
            selection_id: id.into(),
            publisher_npub: publisher.into(),
            source_path: PathBuf::from("/builds/game.zip"),
            filename: "game.zip".into(),
            identity: StoredIdentity {
                size: 42,
                modified_unix_nanos: Some(1_700_000_000_123_456_789),
                device: Some(u64::MAX),
                inode: Some(7),
            },
            created_at: now_secs(),
        }
    }

    #[tokio::test]
    async fn a_selection_survives_and_belongs_to_its_publisher_only() {
        let (_dir, store) = store().await;
        let saved = record("a", "alice");
        store.insert(&saved).await.expect("stored");
        assert_eq!(store.get("a", "alice").await, Ok(Some(saved)));
        assert_eq!(store.get("a", "mallory").await, Ok(None));
        assert_eq!(store.remove("a", "mallory").await, Ok(false));
        assert_eq!(store.remove("a", "alice").await, Ok(true));
        assert_eq!(store.get("a", "alice").await, Ok(None));
    }

    #[tokio::test]
    async fn abandoned_selections_are_pruned_and_recent_ones_kept() {
        let (_dir, store) = store().await;
        store
            .insert(&record("recent", "alice"))
            .await
            .expect("stored");
        let mut old = record("old", "alice");
        old.created_at = 0;
        store.insert(&old).await.expect("stored");
        assert_eq!(store.prune_expired().await, Ok(1));
        assert!(store.get("recent", "alice").await.expect("reads").is_some());
        assert_eq!(store.get("old", "alice").await, Ok(None));
    }

    #[test]
    fn modification_times_round_trip_through_nanoseconds() {
        let time = UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_789);
        let nanos = unix_nanos(time).expect("fits");
        assert_eq!(from_unix_nanos(nanos), Some(time));
        assert_eq!(from_unix_nanos(-1), None);
    }
}
