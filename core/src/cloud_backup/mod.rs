//! Encrypted key backup to the user's own Google Drive (hidden app folder).
//!
//! Keys are generated and encrypted locally; Google only stores opaque,
//! passphrase-encrypted envelopes. Signing never involves Google.

pub mod drive;
pub mod envelope;
pub mod google_oauth;

use nostr::{Keys, PublicKey};
use std::collections::HashMap;
use thiserror::Error;
use zeroize::Zeroizing;

pub use drive::{BackupStore, DriveAppDataClient, DriveError, RemoteBackup};
pub use envelope::{
    decrypt_backup, encrypt_backup, validate_passphrase, BackupError, BackupLabel, DecryptedBackup,
    MIN_PASSPHRASE_CHARS,
};
pub use google_oauth::{AccessToken, GoogleOAuthConfig, LoopbackRedirect, OAuthError};

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CloudBackupError {
    #[error(transparent)]
    Drive(#[from] DriveError),
    #[error(transparent)]
    Backup(#[from] BackupError),
    #[error("The uploaded backup could not be verified")]
    VerificationFailed,
    #[error("Backup task failed: {0}")]
    Task(String),
}

/// A backup that decrypted with the given passphrase. Carries no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundBackup {
    pub file_id: String,
    pub public_key: PublicKey,
    pub created_at: i64,
    pub label: BackupLabel,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanResult {
    pub accounts: Vec<FoundBackup>,
    /// Files that exist but did not open with this passphrase.
    pub locked_files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupOutcome {
    Uploaded { file_id: String },
    AlreadyBackedUp { file_id: String },
}

/// scrypt is CPU- and memory-heavy; keep it off the async executor.
async fn decrypt_blocking(
    bytes: Vec<u8>,
    passphrase: Zeroizing<String>,
) -> Result<Result<DecryptedBackup, BackupError>, CloudBackupError> {
    tokio::task::spawn_blocking(move || decrypt_backup(&bytes, &passphrase))
        .await
        .map_err(|error| CloudBackupError::Task(error.to_string()))
}

/// Count backup files without decrypting them.
pub async fn count_backups(store: &dyn BackupStore) -> Result<usize, CloudBackupError> {
    Ok(store.list().await?.len())
}

/// Decrypt every backup that opens with `passphrase`. Files that fail
/// (other passphrase, corrupt, foreign) are counted, never surfaced.
/// Several files for the same key collapse to the newest.
pub async fn scan_backups(
    store: &dyn BackupStore,
    passphrase: &str,
) -> Result<ScanResult, CloudBackupError> {
    validate_passphrase(passphrase)?;
    let files = store.list().await?;
    let mut by_key: HashMap<PublicKey, FoundBackup> = HashMap::new();
    let mut locked_files = 0;
    for file in files {
        let bytes = match store.download(&file.id).await {
            Ok(bytes) => bytes,
            Err(DriveError::TooLarge | DriveError::Http { status: 404, .. }) => {
                locked_files += 1;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        match decrypt_blocking(bytes, Zeroizing::new(passphrase.to_string())).await? {
            Ok(backup) => {
                let found = FoundBackup {
                    file_id: file.id,
                    public_key: backup.public_key(),
                    created_at: backup.created_at,
                    label: backup.label.clone(),
                };
                match by_key.get(&found.public_key) {
                    Some(existing) if existing.created_at >= found.created_at => {}
                    _ => {
                        by_key.insert(found.public_key, found);
                    }
                }
            }
            Err(_) => locked_files += 1,
        }
    }
    let mut accounts: Vec<_> = by_key.into_values().collect();
    accounts.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    Ok(ScanResult {
        accounts,
        locked_files,
    })
}

/// Download and decrypt one backup chosen from a previous scan.
pub async fn restore_backup(
    store: &dyn BackupStore,
    file_id: &str,
    passphrase: &str,
) -> Result<DecryptedBackup, CloudBackupError> {
    let bytes = store.download(file_id).await?;
    decrypt_blocking(bytes, Zeroizing::new(passphrase.to_string()))
        .await?
        .map_err(CloudBackupError::from)
}

/// Encrypt, upload and read back a backup. The account must not be treated
/// as backed up unless the stored copy decrypts to the same key.
pub async fn upload_backup(
    store: &dyn BackupStore,
    keys: &Keys,
    passphrase: &str,
    label: BackupLabel,
    created_at: i64,
) -> Result<String, CloudBackupError> {
    let keys_for_task = keys.clone();
    let pass = Zeroizing::new(passphrase.to_string());
    let bytes = tokio::task::spawn_blocking(move || {
        encrypt_backup(&keys_for_task, &pass, label, created_at)
    })
    .await
    .map_err(|error| CloudBackupError::Task(error.to_string()))??;

    let file_id = store.upload(&drive::new_backup_file_name(), &bytes).await?;
    let stored = store.download(&file_id).await?;
    if stored != bytes {
        return Err(CloudBackupError::VerificationFailed);
    }
    match decrypt_blocking(stored, Zeroizing::new(passphrase.to_string())).await? {
        Ok(restored) if restored.public_key() == keys.public_key() => Ok(file_id),
        _ => Err(CloudBackupError::VerificationFailed),
    }
}

/// Back up an existing key unless a backup that opens with the same
/// passphrase already holds it.
pub async fn backup_existing_key(
    store: &dyn BackupStore,
    keys: &Keys,
    passphrase: &str,
    label: BackupLabel,
    created_at: i64,
) -> Result<BackupOutcome, CloudBackupError> {
    let scan = scan_backups(store, passphrase).await?;
    if let Some(existing) = scan
        .accounts
        .iter()
        .find(|found| found.public_key == keys.public_key())
    {
        return Ok(BackupOutcome::AlreadyBackedUp {
            file_id: existing.file_id.clone(),
        });
    }
    let file_id = upload_backup(store, keys, passphrase, label, created_at).await?;
    Ok(BackupOutcome::Uploaded { file_id })
}

#[cfg(test)]
pub(crate) mod test_store {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;

    /// In-memory store with injectable failures.
    #[derive(Default)]
    pub struct MemoryStore {
        pub files: Mutex<Vec<(String, String, Vec<u8>)>>,
        pub unauthorized: Mutex<bool>,
        pub corrupt_uploads: Mutex<bool>,
    }

    impl MemoryStore {
        pub fn insert(&self, id: &str, bytes: Vec<u8>) {
            if let Ok(mut files) = self.files.lock() {
                files.push((id.into(), format!("arc_bk_{id}.json"), bytes));
            }
        }
        fn check(&self) -> Result<(), DriveError> {
            if self.unauthorized.lock().map(|g| *g).unwrap_or(false) {
                return Err(DriveError::Unauthorized);
            }
            Ok(())
        }
    }

    #[async_trait]
    impl BackupStore for MemoryStore {
        async fn list(&self) -> Result<Vec<RemoteBackup>, DriveError> {
            self.check()?;
            Ok(self
                .files
                .lock()
                .map_err(|_| DriveError::Malformed)?
                .iter()
                .map(|(id, name, _)| RemoteBackup {
                    id: id.clone(),
                    name: name.clone(),
                })
                .collect())
        }
        async fn download(&self, file_id: &str) -> Result<Vec<u8>, DriveError> {
            self.check()?;
            self.files
                .lock()
                .map_err(|_| DriveError::Malformed)?
                .iter()
                .find(|(id, _, _)| id == file_id)
                .map(|(_, _, bytes)| bytes.clone())
                .ok_or(DriveError::Http {
                    status: 404,
                    message: "not found".into(),
                })
        }
        async fn upload(&self, name: &str, contents: &[u8]) -> Result<String, DriveError> {
            self.check()?;
            let mut files = self.files.lock().map_err(|_| DriveError::Malformed)?;
            let id = format!("file{}", files.len());
            let mut stored = contents.to_vec();
            if self.corrupt_uploads.lock().map(|g| *g).unwrap_or(false) {
                stored.truncate(stored.len() / 2);
            }
            files.push((id.clone(), name.into(), stored));
            Ok(id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_store::MemoryStore;
    use super::*;

    const PASS: &str = "correct horse battery";
    const OTHER: &str = "another long passphrase";

    fn fast_backup(keys: &Keys, pass: &str, name: &str, created_at: i64) -> Vec<u8> {
        envelope::encrypt_backup_with_cost(
            keys,
            pass,
            BackupLabel {
                name: Some(name.into()),
                picture: None,
            },
            created_at,
            10,
        )
        .expect("encrypt")
    }

    #[tokio::test]
    async fn scan_returns_only_backups_opening_with_passphrase() {
        let store = MemoryStore::default();
        let mine = Keys::generate();
        let alt = Keys::generate();
        store.insert("a", fast_backup(&mine, PASS, "Main", 10));
        store.insert("b", fast_backup(&alt, PASS, "Alt", 20));
        store.insert("c", fast_backup(&Keys::generate(), OTHER, "Theirs", 30));
        store.insert("d", b"garbage".to_vec());

        let scan = scan_backups(&store, PASS).await.expect("scan");
        let names: Vec<_> = scan
            .accounts
            .iter()
            .map(|a| a.label.name.clone().unwrap_or_default())
            .collect();
        assert_eq!(names, ["Alt", "Main"], "newest first");
        assert_eq!(scan.locked_files, 2);
    }

    #[tokio::test]
    async fn duplicate_backups_of_one_key_collapse_to_newest() {
        let store = MemoryStore::default();
        let keys = Keys::generate();
        store.insert("old", fast_backup(&keys, PASS, "Old", 1));
        store.insert("new", fast_backup(&keys, PASS, "New", 2));
        let scan = scan_backups(&store, PASS).await.expect("scan");
        assert_eq!(scan.accounts.len(), 1);
        assert_eq!(scan.accounts[0].file_id, "new");
    }

    #[tokio::test]
    async fn scan_rejects_weak_passphrase_and_propagates_expired_session() {
        let store = MemoryStore::default();
        assert_eq!(
            scan_backups(&store, "short").await.err(),
            Some(CloudBackupError::Backup(BackupError::WeakPassphrase))
        );
        if let Ok(mut flag) = store.unauthorized.lock() {
            *flag = true;
        }
        assert_eq!(
            scan_backups(&store, PASS).await.err(),
            Some(CloudBackupError::Drive(DriveError::Unauthorized))
        );
    }

    #[tokio::test]
    async fn restore_returns_the_backed_up_key() {
        let store = MemoryStore::default();
        let keys = Keys::generate();
        store.insert("a", fast_backup(&keys, PASS, "Main", 1));
        let restored = restore_backup(&store, "a", PASS).await.expect("restore");
        assert_eq!(restored.public_key(), keys.public_key());
        assert_eq!(
            restore_backup(&store, "a", OTHER).await.err(),
            Some(CloudBackupError::Backup(BackupError::DecryptionFailed))
        );
    }

    #[tokio::test]
    async fn restored_key_signs_after_restart_without_drive() {
        use crate::auth::AccountManager;
        use nostr::{EventBuilder, Kind, ToBech32};

        let dir = tempfile::tempdir().expect("account directory");
        let account_key = Keys::generate();
        {
            let store = MemoryStore::default();
            store.insert("restore", fast_backup(&account_key, PASS, "Player", 1));
            let restored = restore_backup(&store, "restore", PASS)
                .await
                .expect("restore");
            let manager = AccountManager::new(dir.path())
                .await
                .expect("open account store");
            let nsec = Zeroizing::new(restored.keys.secret_key().to_bech32().expect("nsec"));
            manager
                .login_with_nsec(&nsec)
                .await
                .expect("persist local account");
        }

        let manager = AccountManager::new(dir.path())
            .await
            .expect("reopen account store");
        let account = manager
            .load_active_account()
            .await
            .expect("load account")
            .expect("active account");
        let signer = manager.get_signer(&account).expect("offline local signer");
        let event =
            EventBuilder::new(Kind::TextNote, "offline signing").build(account_key.public_key());
        let signed = signer.sign_event(event).await.expect("sign");
        assert_eq!(signed.pubkey, account_key.public_key());
        signed.verify().expect("valid signature");
    }

    #[tokio::test]
    async fn upload_is_verified_by_reading_back() {
        let store = MemoryStore::default();
        let keys = Keys::generate();
        let file_id = upload_backup(&store, &keys, PASS, BackupLabel::default(), 5)
            .await
            .expect("upload");
        let restored = restore_backup(&store, &file_id, PASS)
            .await
            .expect("restore");
        assert_eq!(restored.public_key(), keys.public_key());

        let corrupting = MemoryStore::default();
        if let Ok(mut flag) = corrupting.corrupt_uploads.lock() {
            *flag = true;
        }
        assert_eq!(
            upload_backup(&corrupting, &keys, PASS, BackupLabel::default(), 5)
                .await
                .err(),
            Some(CloudBackupError::VerificationFailed)
        );
    }

    #[tokio::test]
    async fn backing_up_an_already_backed_up_key_does_not_duplicate() {
        let store = MemoryStore::default();
        let keys = Keys::generate();
        store.insert("a", fast_backup(&keys, PASS, "Main", 1));
        let outcome = backup_existing_key(&store, &keys, PASS, BackupLabel::default(), 2)
            .await
            .expect("backup");
        assert_eq!(
            outcome,
            BackupOutcome::AlreadyBackedUp {
                file_id: "a".into()
            }
        );
        assert_eq!(store.files.lock().map(|f| f.len()).unwrap_or(0), 1);
    }

    #[tokio::test]
    async fn many_accounts_are_all_kept() {
        // Regression guard for Wisp-style pruning: nothing is ever deleted.
        let store = MemoryStore::default();
        for _ in 0..5 {
            upload_backup(&store, &Keys::generate(), PASS, BackupLabel::default(), 1)
                .await
                .expect("upload");
        }
        assert_eq!(
            scan_backups(&store, PASS)
                .await
                .expect("scan")
                .accounts
                .len(),
            5
        );
    }
}
