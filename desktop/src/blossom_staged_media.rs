//! Media added to a draft Store Page and uploaded only when the page is
//! published.
//!
//! A staged entry outlives the app: the draft keeps just its opaque id, and
//! the file location stays here on the desktop. Before an entry is used
//! again, the file must still have the size and modification time it had
//! when picked, so a replaced or edited file is never uploaded in its place.

use arcadestr_core::storage::Database;
use sqlx::Row;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use uuid::Uuid;

/// Entries older than this were abandoned with their draft.
pub const STAGED_MEDIA_RETENTION_SECS: u64 = 180 * 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedMediaRecord {
    pub staged_id: Uuid,
    pub publisher_hex: String,
    pub path: PathBuf,
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
    pub modified_unix_nanos: Option<i64>,
    pub created_at: u64,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StagedMediaError {
    #[error("the staged media entry does not exist")]
    NotFound,
    #[error("the file location can't be stored")]
    UnsupportedPath,
    #[error("invalid staged media record")]
    InvalidRecord,
    #[error("staged media storage failed: {0}")]
    Storage(String),
}

fn storage(error: impl std::fmt::Display) -> StagedMediaError {
    StagedMediaError::Storage(error.to_string())
}

/// Modification time as nanoseconds since the epoch, when the platform
/// reports one that fits.
pub fn unix_nanos(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_nanos()).ok())
}

/// Whether the file on disk is still the one that was staged.
pub fn file_unchanged(record: &StagedMediaRecord, len: u64, modified: Option<SystemTime>) -> bool {
    record.size == len && record.modified_unix_nanos == modified.and_then(unix_nanos)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

pub struct BlossomStagedMediaRepository {
    database: Arc<Database>,
}

impl BlossomStagedMediaRepository {
    pub fn new(database: Arc<Database>) -> Self {
        Self { database }
    }

    pub async fn insert(
        &self,
        publisher_hex: &str,
        path: &Path,
        filename: &str,
        mime_type: &str,
        size: u64,
        modified: Option<SystemTime>,
    ) -> Result<StagedMediaRecord, StagedMediaError> {
        let path_text = path.to_str().ok_or(StagedMediaError::UnsupportedPath)?;
        let size_value = i64::try_from(size).map_err(|_| StagedMediaError::InvalidRecord)?;
        let record = StagedMediaRecord {
            staged_id: Uuid::new_v4(),
            publisher_hex: publisher_hex.to_string(),
            path: path.to_path_buf(),
            filename: filename.to_string(),
            mime_type: mime_type.to_string(),
            size,
            modified_unix_nanos: modified.and_then(unix_nanos),
            created_at: now_secs(),
        };
        let created_at =
            i64::try_from(record.created_at).map_err(|_| StagedMediaError::InvalidRecord)?;
        sqlx::query(
            "INSERT INTO blossom_staged_media (staged_id, publisher_pubkey, path, filename, mime_type, size, modified_unix_nanos, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(record.staged_id.to_string())
        .bind(&record.publisher_hex)
        .bind(path_text)
        .bind(&record.filename)
        .bind(&record.mime_type)
        .bind(size_value)
        .bind(record.modified_unix_nanos)
        .bind(created_at)
        .execute(self.database.pool())
        .await
        .map_err(storage)?;
        Ok(record)
    }

    /// The entry, only for the publisher that staged it. Another account's
    /// entry reads as missing, never as someone else's file.
    pub async fn get(
        &self,
        staged_id: Uuid,
        publisher_hex: &str,
    ) -> Result<StagedMediaRecord, StagedMediaError> {
        let row = sqlx::query(
            "SELECT staged_id, publisher_pubkey, path, filename, mime_type, size, modified_unix_nanos, created_at FROM blossom_staged_media WHERE staged_id = ? AND publisher_pubkey = ?",
        )
        .bind(staged_id.to_string())
        .bind(publisher_hex)
        .fetch_optional(self.database.pool())
        .await
        .map_err(storage)?
        .ok_or(StagedMediaError::NotFound)?;
        let text = |name: &str| row.try_get::<String, _>(name).map_err(storage);
        let size: i64 = row.try_get("size").map_err(storage)?;
        let created_at: i64 = row.try_get("created_at").map_err(storage)?;
        Ok(StagedMediaRecord {
            staged_id: Uuid::parse_str(&text("staged_id")?)
                .map_err(|_| StagedMediaError::InvalidRecord)?,
            publisher_hex: text("publisher_pubkey")?,
            path: PathBuf::from(text("path")?),
            filename: text("filename")?,
            mime_type: text("mime_type")?,
            size: u64::try_from(size).map_err(|_| StagedMediaError::InvalidRecord)?,
            modified_unix_nanos: row.try_get("modified_unix_nanos").map_err(storage)?,
            created_at: u64::try_from(created_at).map_err(|_| StagedMediaError::InvalidRecord)?,
        })
    }

    pub async fn remove(
        &self,
        staged_id: Uuid,
        publisher_hex: &str,
    ) -> Result<bool, StagedMediaError> {
        let result = sqlx::query(
            "DELETE FROM blossom_staged_media WHERE staged_id = ? AND publisher_pubkey = ?",
        )
        .bind(staged_id.to_string())
        .bind(publisher_hex)
        .execute(self.database.pool())
        .await
        .map_err(storage)?;
        Ok(result.rows_affected() > 0)
    }

    /// Drop entries abandoned long ago with their drafts.
    pub async fn prune_expired(&self) -> Result<u64, StagedMediaError> {
        let cutoff = now_secs().saturating_sub(STAGED_MEDIA_RETENTION_SECS);
        let cutoff = i64::try_from(cutoff).map_err(|_| StagedMediaError::InvalidRecord)?;
        let result = sqlx::query("DELETE FROM blossom_staged_media WHERE created_at < ?")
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
    use std::time::Duration;

    async fn repository() -> (tempfile::TempDir, BlossomStagedMediaRepository) {
        let dir = tempfile::tempdir().expect("temp dir");
        let database = Database::new(&dir.path().join("staged.db"))
            .await
            .expect("database migrates");
        (dir, BlossomStagedMediaRepository::new(Arc::new(database)))
    }

    #[tokio::test]
    async fn a_staged_entry_survives_and_belongs_to_its_publisher_only() {
        let (_dir, repository) = repository().await;
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let record = repository
            .insert(
                "alice",
                Path::new("/media/hero.png"),
                "hero.png",
                "image/png",
                42,
                Some(modified),
            )
            .await
            .expect("staged");
        let loaded = repository
            .get(record.staged_id, "alice")
            .await
            .expect("loads");
        assert_eq!(loaded, record);
        assert_eq!(
            repository.get(record.staged_id, "mallory").await,
            Err(StagedMediaError::NotFound)
        );
        assert_eq!(
            repository.remove(record.staged_id, "mallory").await,
            Ok(false)
        );
        assert_eq!(repository.remove(record.staged_id, "alice").await, Ok(true));
        assert_eq!(
            repository.get(record.staged_id, "alice").await,
            Err(StagedMediaError::NotFound)
        );
    }

    #[tokio::test]
    async fn expired_entries_are_pruned_and_recent_ones_kept() {
        let (_dir, repository) = repository().await;
        let recent = repository
            .insert(
                "alice",
                Path::new("/media/a.png"),
                "a.png",
                "image/png",
                1,
                None,
            )
            .await
            .expect("staged");
        let old = repository
            .insert(
                "alice",
                Path::new("/media/b.png"),
                "b.png",
                "image/png",
                1,
                None,
            )
            .await
            .expect("staged");
        sqlx::query("UPDATE blossom_staged_media SET created_at = 0 WHERE staged_id = ?")
            .bind(old.staged_id.to_string())
            .execute(repository.database.pool())
            .await
            .expect("aged");
        assert_eq!(repository.prune_expired().await, Ok(1));
        assert!(repository.get(recent.staged_id, "alice").await.is_ok());
        assert_eq!(
            repository.get(old.staged_id, "alice").await,
            Err(StagedMediaError::NotFound)
        );
    }

    #[test]
    fn a_resized_or_touched_file_is_not_the_staged_file() {
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let record = StagedMediaRecord {
            staged_id: Uuid::new_v4(),
            publisher_hex: "alice".into(),
            path: PathBuf::from("/media/hero.png"),
            filename: "hero.png".into(),
            mime_type: "image/png".into(),
            size: 42,
            modified_unix_nanos: unix_nanos(modified),
            created_at: 0,
        };
        assert!(file_unchanged(&record, 42, Some(modified)));
        assert!(!file_unchanged(&record, 43, Some(modified)));
        assert!(!file_unchanged(
            &record,
            42,
            Some(modified + Duration::from_secs(1))
        ));
        assert!(!file_unchanged(&record, 42, None));
    }
}
