//! Frontend bridge for Google Drive key backup (desktop only).

use serde::{Deserialize, Serialize};

/// Mirrors `MIN_PASSPHRASE_CHARS` in `arcadestr_core::cloud_backup`.
pub const MIN_BACKUP_PASSPHRASE_CHARS: usize = 12;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleBackupStatus {
    pub configured: bool,
    pub connected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleConnectResult {
    pub backup_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundBackup {
    pub file_id: String,
    pub npub: String,
    pub name: Option<String>,
    pub picture: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleScanResult {
    pub accounts: Vec<FoundBackup>,
    pub locked_files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupCurrentResult {
    pub status: String,
}

/// Client-side passphrase check; the backend enforces the same rule.
pub fn passphrase_problem(passphrase: &str, confirmation: Option<&str>) -> Option<String> {
    if passphrase.trim().is_empty()
        || passphrase.chars().count() < MIN_BACKUP_PASSPHRASE_CHARS
        || passphrase.trim().chars().all(|ch| ch.is_ascii_digit())
    {
        return Some(format!(
            "Use a backup passphrase of at least {MIN_BACKUP_PASSPHRASE_CHARS} characters, not a numeric PIN."
        ));
    }
    if confirmation.is_some_and(|confirmation| confirmation != passphrase) {
        return Some("The passphrases do not match.".to_string());
    }
    None
}

#[cfg(not(feature = "web"))]
mod imp {
    use super::*;
    use crate::tauri_invoke::{invoke, invoke_void};

    pub async fn status() -> Result<GoogleBackupStatus, String> {
        invoke("google_backup_status", serde_json::json!({})).await
    }
    pub async fn connect() -> Result<GoogleConnectResult, String> {
        invoke("google_backup_connect", serde_json::json!({})).await
    }
    pub async fn cancel() -> Result<(), String> {
        invoke_void("google_backup_cancel", serde_json::json!({})).await
    }
    pub async fn disconnect() -> Result<(), String> {
        invoke_void("google_backup_disconnect", serde_json::json!({})).await
    }
    pub async fn scan(passphrase: String) -> Result<GoogleScanResult, String> {
        invoke(
            "google_backup_scan",
            serde_json::json!({ "passphrase": passphrase }),
        )
        .await
    }
    pub async fn create_account(
        passphrase: String,
        name: Option<String>,
    ) -> Result<serde_json::Value, String> {
        invoke(
            "google_backup_create_account",
            serde_json::json!({ "passphrase": passphrase, "name": name }),
        )
        .await
    }
    pub async fn restore_account(
        file_id: String,
        expected_npub: String,
        passphrase: String,
    ) -> Result<serde_json::Value, String> {
        invoke(
            "google_backup_restore_account",
            serde_json::json!({ "fileId": file_id, "expectedNpub": expected_npub, "passphrase": passphrase }),
        )
        .await
    }
    pub async fn backup_current_account(
        passphrase: String,
        expected_npub: String,
    ) -> Result<BackupCurrentResult, String> {
        invoke(
            "google_backup_current_account",
            serde_json::json!({ "passphrase": passphrase, "expectedNpub": expected_npub }),
        )
        .await
    }
}

#[cfg(feature = "web")]
mod imp {
    use super::*;

    const UNAVAILABLE: &str = "Google backup is only available in the desktop app.";

    pub async fn status() -> Result<GoogleBackupStatus, String> {
        Ok(GoogleBackupStatus::default())
    }
    pub async fn connect() -> Result<GoogleConnectResult, String> {
        Err(UNAVAILABLE.to_string())
    }
    pub async fn cancel() -> Result<(), String> {
        Ok(())
    }
    pub async fn disconnect() -> Result<(), String> {
        Ok(())
    }
    pub async fn scan(_passphrase: String) -> Result<GoogleScanResult, String> {
        Err(UNAVAILABLE.to_string())
    }
    pub async fn create_account(
        _passphrase: String,
        _name: Option<String>,
    ) -> Result<serde_json::Value, String> {
        Err(UNAVAILABLE.to_string())
    }
    pub async fn restore_account(
        _file_id: String,
        _expected_npub: String,
        _passphrase: String,
    ) -> Result<serde_json::Value, String> {
        Err(UNAVAILABLE.to_string())
    }
    pub async fn backup_current_account(
        _passphrase: String,
        _expected_npub: String,
    ) -> Result<BackupCurrentResult, String> {
        Err(UNAVAILABLE.to_string())
    }
}

pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passphrase_rules_match_backend_minimum() {
        assert!(passphrase_problem("", None).is_some());
        assert!(passphrase_problem("            ", None).is_some());
        assert!(passphrase_problem("elevenchars", None).is_some());
        assert!(passphrase_problem("twelve chars", None).is_none());
        assert_eq!(
            passphrase_problem("twelve chars", Some("twelve charz")).as_deref(),
            Some("The passphrases do not match.")
        );
        assert!(passphrase_problem("twelve chars", Some("twelve chars")).is_none());
    }
}
