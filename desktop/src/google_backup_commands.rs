// Google Drive key-backup commands (IPC layer).
//
// Google is used only to store passphrase-encrypted key backups in the
// user's hidden Drive app folder. The access token stays in memory for the
// current create/restore session; accounts themselves are ordinary local
// accounts that never need Google again to sign.

use std::sync::Arc;
use std::time::Duration;

use nostr::{Keys, ToBech32};
use serde::Serialize;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;
use tokio::sync::{oneshot, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zeroize::Zeroizing;

use arcadestr_core::auth::AccountManager;
use arcadestr_core::cloud_backup::{
    self, google_oauth, AccessToken, BackupLabel, BackupOutcome, CloudBackupError,
    DriveAppDataClient, DriveError, GoogleOAuthConfig, LoopbackRedirect, OAuthError,
};
use arcadestr_core::nip46::AppSignerState;
use arcadestr_core::signers::ActiveSigner;

use crate::nip46_commands::{auth_operation, finish_local_login, prepare_local_login};

/// Time allowed for the user to finish the Google consent screen.
const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct GoogleBackupState(Mutex<GoogleSession>);

#[derive(Default)]
struct GoogleSession {
    token: Option<AccessToken>,
    cancellation: CancellationToken,
}

impl GoogleBackupState {
    async fn clear_token(&self) {
        let mut session = self.0.lock().await;
        session.cancellation.cancel();
        session.token = None;
    }

    /// Clone the live token out of the lock so no guard is held across I/O.
    async fn live_token(&self) -> Result<AccessToken, String> {
        let mut session = self.0.lock().await;
        match session.token.as_ref() {
            Some(token) if !token.is_expired() => Ok(token.clone()),
            Some(_) => {
                session.token = None;
                Err(DriveError::Unauthorized.to_string())
            }
            None => Err("Connect to Google first.".to_string()),
        }
    }
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|error| error.to_string())
}

async fn drive(state: &GoogleBackupState) -> Result<DriveAppDataClient, String> {
    let token = state.live_token().await?;
    Ok(DriveAppDataClient::new(http_client()?, token.secret()))
}

/// Map a backup error to a user-facing message, dropping the session when
/// Google reports it expired so the UI asks to reconnect.
async fn backup_error(state: &GoogleBackupState, error: CloudBackupError) -> String {
    if matches!(error, CloudBackupError::Drive(DriveError::Unauthorized)) {
        state.clear_token().await;
    }
    error.to_string()
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn npub(keys: &Keys) -> Result<String, String> {
    keys.public_key()
        .to_bech32()
        .map_err(|error| error.to_string())
}

#[derive(Serialize)]
pub struct GoogleBackupStatus {
    configured: bool,
    connected: bool,
}

#[tauri::command]
pub async fn google_backup_status(
    state: State<'_, GoogleBackupState>,
) -> Result<GoogleBackupStatus, String> {
    Ok(GoogleBackupStatus {
        configured: GoogleOAuthConfig::from_env().is_some(),
        connected: state.live_token().await.is_ok(),
    })
}

#[derive(Serialize)]
pub struct GoogleConnectResult {
    backup_count: usize,
}

/// Open Google's consent page in the system browser and wait for the
/// loopback redirect. Returns how many backup files exist (not decrypted).
#[tauri::command]
pub async fn google_backup_connect(
    app: AppHandle,
    state: State<'_, GoogleBackupState>,
) -> Result<GoogleConnectResult, String> {
    let cancellation = {
        let mut session = state.0.lock().await;
        session.cancellation.cancel();
        *session = GoogleSession::default();
        session.cancellation.clone()
    };
    let (token, backup_count) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Err(OAuthError::Denied.to_string()),
        result = tokio::time::timeout(AUTHORIZATION_TIMEOUT, authorize_google(&app)) => {
            result.map_err(|_| "Google authorization timed out. Try again.".to_string())??
        }
    };
    let mut session = state.0.lock().await;
    if cancellation.is_cancelled() {
        return Err(OAuthError::Denied.to_string());
    }
    session.token = Some(token);
    Ok(GoogleConnectResult { backup_count })
}

async fn authorize_google(app: &AppHandle) -> Result<(AccessToken, usize), String> {
    let config = GoogleOAuthConfig::from_env().ok_or(OAuthError::NotConfigured.to_string())?;
    let redirect = LoopbackRedirect::bind()
        .await
        .map_err(|error| error.to_string())?;
    let redirect_uri = redirect.redirect_uri().to_string();
    let pkce = google_oauth::generate_pkce().map_err(|error| error.to_string())?;
    let oauth_state = google_oauth::generate_state().map_err(|error| error.to_string())?;
    let url =
        google_oauth::authorization_url(&config, &redirect_uri, &pkce.challenge, &oauth_state)
            .map_err(|error| error.to_string())?;

    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|error| format!("Could not open the browser: {error}"))?;
    info!("Opened Google authorization in the system browser");

    let code = redirect
        .wait_for_code(&oauth_state)
        .await
        .map_err(|error| error.to_string())?;

    let http = http_client()?;
    let token = google_oauth::exchange_code(&http, &config, &code, &pkce.verifier, &redirect_uri)
        .await
        .map_err(|error| error.to_string())?;
    let client = DriveAppDataClient::new(http, token.secret());
    let backup_count = cloud_backup::count_backups(&client)
        .await
        .map_err(|error| error.to_string())?;
    info!(backup_count, "Connected to Google Drive app data");
    Ok((token, backup_count))
}

#[tauri::command]
pub async fn google_backup_cancel(state: State<'_, GoogleBackupState>) -> Result<(), String> {
    state.clear_token().await;
    Ok(())
}

#[tauri::command]
pub async fn google_backup_disconnect(state: State<'_, GoogleBackupState>) -> Result<(), String> {
    state.clear_token().await;
    Ok(())
}

#[tauri::command]
pub async fn save_ncryptsec_file(app: AppHandle, ncryptsec: String) -> Result<bool, String> {
    if ncryptsec.len() > 256 || arcadestr_core::storage::validate_nip49_format(&ncryptsec).is_err()
    {
        return Err("Invalid encrypted key.".into());
    }
    let (sender, receiver) = oneshot::channel();
    app.dialog()
        .file()
        .add_filter("Nostr encrypted key", &["ncryptsec"])
        .set_file_name("arcadestr-key.ncryptsec")
        .save_file(move |path| {
            let _ = sender.send(path);
        });
    let Some(path) = receiver
        .await
        .map_err(|_| "Could not open the save dialog.")?
    else {
        return Ok(false);
    };
    let path = path.into_path().map_err(|_| "Choose a local file.")?;
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path).map_err(|error| {
            format!("Could not create the backup file (choose a new filename): {error}")
        })?;
        file.write_all(ncryptsec.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|error| format!("Could not finish writing the backup file: {error}"))?;
        Ok(true)
    })
    .await
    .map_err(|_| "Could not finish saving the backup file.")?
}

#[derive(Serialize)]
pub struct FoundBackupView {
    file_id: String,
    npub: String,
    name: Option<String>,
    picture: Option<String>,
    created_at: i64,
}

#[derive(Serialize)]
pub struct GoogleScanResult {
    accounts: Vec<FoundBackupView>,
    locked_files: usize,
}

/// List the accounts whose backups open with `passphrase`. Labels come from
/// inside the encrypted backups; no relay is contacted.
#[tauri::command]
pub async fn google_backup_scan(
    passphrase: String,
    state: State<'_, GoogleBackupState>,
) -> Result<GoogleScanResult, String> {
    let passphrase = Zeroizing::new(passphrase);
    let client = drive(&state).await?;
    let scan = match cloud_backup::scan_backups(&client, &passphrase).await {
        Ok(scan) => scan,
        Err(error) => return Err(backup_error(&state, error).await),
    };
    let accounts = scan
        .accounts
        .into_iter()
        .filter_map(|found| {
            Some(FoundBackupView {
                npub: found.public_key.to_bech32().ok()?,
                file_id: found.file_id,
                name: found.label.name,
                picture: found.label.picture,
                created_at: found.created_at,
            })
        })
        .collect();
    Ok(GoogleScanResult {
        accounts,
        locked_files: scan.locked_files,
    })
}

/// Generate a new Nostr key, store a verified encrypted backup in Google
/// Drive, then save and activate it as a local account.
#[tauri::command]
pub async fn google_backup_create_account(
    passphrase: String,
    name: Option<String>,
    state: State<'_, GoogleBackupState>,
    account_manager: State<'_, Arc<AccountManager>>,
    app_state: State<'_, crate::AppState>,
    signer_state: State<'_, Arc<Mutex<AppSignerState>>>,
) -> Result<serde_json::Value, String> {
    let passphrase = Zeroizing::new(passphrase);
    cloud_backup::validate_passphrase(&passphrase).map_err(|error| error.to_string())?;
    let label = BackupLabel {
        name,
        picture: None,
    }
    .sanitized();
    let name = label.name.clone();
    let client = drive(&state).await?;

    let keys = Keys::generate();
    // The account is only saved once its backup is confirmed readable, so a
    // failed upload never leaves an unrecoverable identity behind.
    if let Err(error) = cloud_backup::upload_backup(&client, &keys, &passphrase, label, now()).await
    {
        return Err(backup_error(&state, error).await);
    }
    activate_keys(
        &keys,
        name,
        account_manager.inner(),
        app_state.inner(),
        signer_state.inner(),
    )
    .await
}

/// Restore an account chosen from `google_backup_scan` and activate it.
#[tauri::command]
pub async fn google_backup_restore_account(
    file_id: String,
    expected_npub: String,
    passphrase: String,
    state: State<'_, GoogleBackupState>,
    account_manager: State<'_, Arc<AccountManager>>,
    app_state: State<'_, crate::AppState>,
    signer_state: State<'_, Arc<Mutex<AppSignerState>>>,
) -> Result<serde_json::Value, String> {
    let passphrase = Zeroizing::new(passphrase);
    let client = drive(&state).await?;
    let backup = match cloud_backup::restore_backup(&client, &file_id, &passphrase).await {
        Ok(backup) => backup,
        Err(error) => return Err(backup_error(&state, error).await),
    };
    if npub(&backup.keys)? != expected_npub {
        return Err("This backup changed. Unlock your backups again before restoring.".into());
    }
    activate_keys(
        &backup.keys,
        backup.label.name.clone(),
        account_manager.inner(),
        app_state.inner(),
        signer_state.inner(),
    )
    .await
}

/// Save (or reuse) a local account for `keys` and make it active. Restoring
/// a key that already exists locally switches to it instead of duplicating.
async fn activate_keys(
    keys: &Keys,
    name: Option<String>,
    account_manager: &Arc<AccountManager>,
    app_state: &crate::AppState,
    signer_state: &Arc<Mutex<AppSignerState>>,
) -> Result<serde_json::Value, String> {
    let npub = npub(keys)?;
    let _operation = auth_operation(signer_state).await?;
    prepare_local_login(signer_state, app_state).await;

    let existing = account_manager
        .get_account_by_npub(&npub)
        .await
        .map_err(|error| error.to_string())?
        .filter(|account| account.is_local() && account.encrypted_nsec.is_some());
    let (account, name) = match existing {
        Some(account) => {
            let account = account_manager
                .switch_account(&account.id)
                .await
                .map_err(|error| error.to_string())?;
            // Keep the label the user already chose on this device.
            let name = account.display_name.clone().or(name);
            (account, name)
        }
        None => {
            let nsec = Zeroizing::new(
                keys.secret_key()
                    .to_bech32()
                    .map_err(|error| error.to_string())?,
            );
            let account = account_manager
                .login_with_nsec(&nsec)
                .await
                .map_err(|error| error.to_string())?;
            (account, name)
        }
    };
    finish_local_login(account, name, account_manager, app_state, signer_state).await
}

#[derive(Serialize)]
pub struct BackupCurrentResult {
    status: &'static str,
}

/// Back up the active local account to Google Drive. Remote-signer accounts
/// have no local key and are rejected.
#[tauri::command]
pub async fn google_backup_current_account(
    passphrase: String,
    expected_npub: String,
    state: State<'_, GoogleBackupState>,
    account_manager: State<'_, Arc<AccountManager>>,
    app_state: State<'_, crate::AppState>,
) -> Result<BackupCurrentResult, String> {
    let passphrase = Zeroizing::new(passphrase);
    cloud_backup::validate_passphrase(&passphrase).map_err(|error| error.to_string())?;
    let keys = {
        let auth = app_state.auth.lock().await;
        match auth.signer() {
            Some(ActiveSigner::DirectKey(signer)) => signer.keys().clone(),
            _ => {
                return Err(
                    "Only accounts whose secret key is stored on this device can be backed up."
                        .to_string(),
                )
            }
        }
    };
    let npub = npub(&keys)?;
    if npub != expected_npub {
        return Err("The active account changed. Start the backup again.".into());
    }

    let account = account_manager
        .get_account_by_npub(&npub)
        .await
        .map_err(|error| error.to_string())?;
    let cached = app_state.user_cache.get(&npub).await;
    let label = BackupLabel {
        name: cached
            .as_ref()
            .and_then(|profile| profile.display_name.clone())
            .or_else(|| account.as_ref().and_then(|a| a.display_name.clone())),
        picture: cached
            .as_ref()
            .and_then(|profile| profile.picture.clone())
            .or_else(|| account.as_ref().and_then(|a| a.picture.clone())),
    };
    let client = drive(&state).await?;
    match cloud_backup::backup_existing_key(&client, &keys, &passphrase, label, now()).await {
        Ok(BackupOutcome::Uploaded { .. }) => Ok(BackupCurrentResult { status: "uploaded" }),
        Ok(BackupOutcome::AlreadyBackedUp { .. }) => Ok(BackupCurrentResult {
            status: "already_backed_up",
        }),
        Err(error) => {
            warn!(%error, "Google backup of current account failed");
            Err(backup_error(&state, error).await)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_or_expired_token_requires_reconnect() {
        let state = GoogleBackupState::default();
        assert!(state.live_token().await.is_err());

        state.0.lock().await.token = Some(AccessToken::new("t".into(), Duration::from_secs(0)));
        assert!(state.live_token().await.is_err());
        assert!(
            state.0.lock().await.token.is_none(),
            "expired token is dropped"
        );

        state.0.lock().await.token = Some(AccessToken::new("t".into(), Duration::from_secs(3600)));
        assert_eq!(
            state.live_token().await.map(|t| t.secret().to_string()),
            Ok("t".into())
        );
    }

    #[tokio::test]
    async fn unauthorized_errors_clear_the_session() {
        let state = GoogleBackupState::default();
        state.0.lock().await.token = Some(AccessToken::new("t".into(), Duration::from_secs(3600)));
        let message = backup_error(&state, CloudBackupError::Drive(DriveError::Unauthorized)).await;
        assert!(message.contains("connect to Google again"));
        assert!(state.0.lock().await.token.is_none());
    }

    #[tokio::test]
    async fn clearing_session_cancels_in_flight_authorization() {
        let state = GoogleBackupState::default();
        let cancellation = state.0.lock().await.cancellation.clone();
        state.clear_token().await;
        assert!(cancellation.is_cancelled());
    }
}
