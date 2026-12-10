//! Release update checks and, on Windows and macOS, signed in-app updates.
//!
//! Version logic lives in `arcadestr_core::update_check`; this module stores
//! the user's choice, runs the periodic check and wires it to Tauri. Nothing
//! contacts GitHub until the user has answered the first-run notice, unless
//! they press "Check now" themselves.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use arcadestr_core::update_check::{
    evaluate_manifest, AvailableUpdate, InstallKind, UpdatePreferences, UpdateStatus,
    CHECK_INTERVAL_SECS, LATEST_MANIFEST_URL, MAX_MANIFEST_BYTES, RELEASE_REPOSITORY_URL,
    UPDATE_STATUS_EVENT,
};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tauri_plugin_opener::OpenerExt;
use tracing::{debug, info, warn};

/// Lets startup network traffic (relays, profiles) go first.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct UpdateState {
    path: PathBuf,
    preferences: Mutex<UpdatePreferences>,
    available: Mutex<Option<AvailableUpdate>>,
    /// Wakes the periodic loop after the preferences change.
    wake: tokio::sync::Notify,
    installing: AtomicBool,
}

impl UpdateState {
    fn load(path: PathBuf) -> Self {
        let preferences = load_preferences(&path);
        Self {
            path,
            preferences: Mutex::new(preferences),
            available: Mutex::new(None),
            wake: tokio::sync::Notify::new(),
            installing: AtomicBool::new(false),
        }
    }

    fn preferences(&self) -> UpdatePreferences {
        self.preferences
            .lock()
            .map(|preferences| preferences.clone())
            .unwrap_or_default()
    }

    /// Applies `change`, persists the result and only then keeps it.
    fn update_preferences(
        &self,
        change: impl FnOnce(&mut UpdatePreferences),
    ) -> Result<UpdatePreferences, String> {
        let mut guard = self
            .preferences
            .lock()
            .map_err(|_| "Update settings are unavailable.".to_string())?;
        let mut next = guard.clone();
        change(&mut next);
        save_preferences(&self.path, &next)?;
        *guard = next.clone();
        Ok(next)
    }

    fn available(&self) -> Option<AvailableUpdate> {
        self.available
            .lock()
            .ok()
            .and_then(|available| available.clone())
    }

    /// Returns whether the stored value changed.
    fn set_available(&self, update: Option<AvailableUpdate>) -> bool {
        let Ok(mut available) = self.available.lock() else {
            return false;
        };
        let changed = *available != update;
        *available = update;
        changed
    }

    fn status(&self) -> UpdateStatus {
        let preferences = self.preferences();
        UpdateStatus {
            current_version: CURRENT_VERSION.to_string(),
            checks_enabled: preferences.checks_enabled,
            notice_acknowledged: preferences.notice_acknowledged,
            install_kind: install_kind(),
            available: self.available(),
        }
    }
}

fn preferences_path() -> PathBuf {
    crate::settings_file_path().with_file_name("update-settings.json")
}

/// A missing or unreadable file falls back to the defaults, which show the
/// first-run notice again rather than checking silently.
fn load_preferences(path: &Path) -> UpdatePreferences {
    match std::fs::read_to_string(path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_else(|error| {
            warn!(%error, "invalid update settings; using defaults");
            UpdatePreferences::default()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => UpdatePreferences::default(),
        Err(error) => {
            warn!(%error, "could not read update settings; using defaults");
            UpdatePreferences::default()
        }
    }
}

fn save_preferences(path: &Path, preferences: &UpdatePreferences) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Invalid update settings path".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("Failed to create settings directory: {error}"))?;
    let json = serde_json::to_string_pretty(preferences)
        .map_err(|error| format!("Failed to serialize update settings: {error}"))?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, json)
        .map_err(|error| format!("Failed to write update settings: {error}"))?;
    std::fs::rename(&temporary, path)
        .map_err(|error| format!("Failed to save update settings: {error}"))
}

/// In-app updates need a signed updater bundle: the Windows installers and the
/// macOS app. Debug builds never self-update.
fn install_kind() -> InstallKind {
    use tauri::utils::config::BundleType;
    match tauri::utils::platform::bundle_type() {
        Some(BundleType::Nsis | BundleType::Msi | BundleType::App)
            if cfg!(all(
                any(windows, target_os = "macos"),
                not(debug_assertions)
            )) =>
        {
            InstallKind::InApp
        }
        Some(BundleType::Deb) => InstallKind::Deb,
        Some(BundleType::Rpm) => InstallKind::Rpm,
        _ => InstallKind::Manual,
    }
}

/// Registers the state and starts the periodic check. Call from `setup`.
pub(crate) fn install<R: Runtime>(app: &AppHandle<R>) {
    app.manage(UpdateState::load(preferences_path()));
    let handle = app.clone();
    tauri::async_runtime::spawn(async move { run_periodic_checks(handle).await });
}

async fn run_periodic_checks<R: Runtime>(app: AppHandle<R>) {
    tokio::time::sleep(FIRST_CHECK_DELAY).await;
    let Some(state) = app.try_state::<UpdateState>() else {
        return;
    };
    loop {
        if state.preferences().allows_automatic_checks() {
            if let Err(error) = check_and_publish(&app, &state).await {
                debug!(%error, "automatic update check failed");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(CHECK_INTERVAL_SECS)) => {}
            _ = state.wake.notified() => {}
        }
    }
}

async fn check_and_publish<R: Runtime>(
    app: &AppHandle<R>,
    state: &UpdateState,
) -> Result<Option<AvailableUpdate>, String> {
    let manifest = fetch_manifest().await?;
    let skipped = state.preferences().skipped_version;
    let update = evaluate_manifest(&manifest, CURRENT_VERSION, skipped.as_deref())
        .map_err(|error| error.to_string())?;
    if state.set_available(update.clone()) {
        if let Some(update) = &update {
            info!(version = %update.version, "a newer Arcadestr release is available");
        }
        if let Err(error) = app.emit(UPDATE_STATUS_EVENT, state.status()) {
            warn!(%error, "failed to notify the frontend about an update");
        }
    }
    Ok(update)
}

async fn fetch_manifest() -> Result<Vec<u8>, String> {
    const UNREACHABLE: &str = "Could not reach GitHub to check for updates.";
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(format!("Arcadestr/{CURRENT_VERSION}"))
        .build()
        .map_err(|_| UNREACHABLE.to_string())?;
    let mut response = client
        .get(LATEST_MANIFEST_URL)
        .send()
        .await
        .map_err(|_| UNREACHABLE.to_string())?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        // Releases published before update checks existed have no manifest.
        return Err("No update information is published yet.".to_string());
    }
    if !response.status().is_success() {
        return Err(UNREACHABLE.to_string());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| UNREACHABLE.to_string())?
    {
        if body.len() + chunk.len() > MAX_MANIFEST_BYTES {
            return Err("The update information is larger than expected.".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[tauri::command]
pub(crate) fn get_update_status(state: State<'_, UpdateState>) -> UpdateStatus {
    state.status()
}

/// Answers the first-run notice or changes the Settings toggle.
#[tauri::command]
pub(crate) fn set_update_checks_enabled(
    enabled: bool,
    state: State<'_, UpdateState>,
) -> Result<UpdateStatus, String> {
    state.update_preferences(|preferences| {
        preferences.checks_enabled = enabled;
        preferences.notice_acknowledged = true;
    })?;
    if !enabled {
        state.set_available(None);
    }
    state.wake.notify_one();
    Ok(state.status())
}

/// An explicit user request, so it runs even with automatic checks off.
#[tauri::command]
pub(crate) async fn check_for_updates_now<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, UpdateState>,
) -> Result<UpdateStatus, String> {
    check_and_publish(&app, &state).await?;
    Ok(state.status())
}

#[tauri::command]
pub(crate) fn skip_update_version(
    version: String,
    state: State<'_, UpdateState>,
) -> Result<UpdateStatus, String> {
    let matches_available = state
        .available()
        .is_some_and(|update| update.version == version);
    if !matches_available {
        return Err("That version is not the available update.".to_string());
    }
    state.update_preferences(|preferences| preferences.skipped_version = Some(version))?;
    state.set_available(None);
    Ok(state.status())
}

/// Opens the available release's page (built locally from its validated
/// version), or the releases list. The webview never supplies the URL.
#[tauri::command]
pub(crate) fn open_update_release_page<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, UpdateState>,
) -> Result<(), String> {
    let url = state
        .available()
        .map(|update| update.release_url)
        .unwrap_or_else(|| format!("{RELEASE_REPOSITORY_URL}/releases/latest"));
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|_| "Could not open the release page in your browser.".to_string())
}

#[tauri::command]
pub(crate) fn open_update_download_page<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    app.opener()
        .open_url("https://arcadestr.com/download/", None::<&str>)
        .map_err(|_| "Could not open the Arcadestr download page in your browser.".to_string())
}

/// Downloads, verifies and installs the update, then restarts. Only signed
/// Windows and macOS bundles support this; the updater rejects any download
/// whose signature does not match the public key in `tauri.conf.json`.
#[tauri::command]
pub(crate) async fn install_update<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, UpdateState>,
) -> Result<(), String> {
    if install_kind() != InstallKind::InApp {
        return Err(
            "This installation cannot update itself. Download the new version instead.".to_string(),
        );
    }
    if state.installing.swap(true, Ordering::SeqCst) {
        return Err("The update is already being installed.".to_string());
    }
    let result = in_app::download_and_install(&app).await;
    state.installing.store(false, Ordering::SeqCst);
    result?;
    app.restart()
}

#[cfg(any(windows, target_os = "macos"))]
mod in_app {
    use arcadestr_core::update_check::{UpdateInstallProgress, UPDATE_PROGRESS_EVENT};
    use tauri::{AppHandle, Emitter, Runtime};
    use tauri_plugin_updater::UpdaterExt;
    use tracing::warn;

    pub(super) async fn download_and_install<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
        const FAILED: &str = "The update could not be downloaded. Try again later or download it from the release page.";
        let updater = app.updater().map_err(|error| {
            warn!(%error, "updater unavailable");
            FAILED.to_string()
        })?;
        let update = updater
            .check()
            .await
            .map_err(|error| {
                warn!(%error, "updater check failed");
                FAILED.to_string()
            })?
            .ok_or_else(|| "Arcadestr is already up to date.".to_string())?;
        let mut downloaded: u64 = 0;
        let progress_app = app.clone();
        update
            .download_and_install(
                move |chunk, total| {
                    downloaded = downloaded.saturating_add(chunk as u64);
                    let _ = progress_app.emit(
                        UPDATE_PROGRESS_EVENT,
                        UpdateInstallProgress { downloaded, total },
                    );
                },
                || {},
            )
            .await
            .map_err(|error| {
                warn!(%error, "update download or verification failed");
                FAILED.to_string()
            })
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod in_app {
    use tauri::{AppHandle, Runtime};

    pub(super) async fn download_and_install<R: Runtime>(
        _app: &AppHandle<R>,
    ) -> Result<(), String> {
        Err("In-app updates are not available on this platform.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_broken_settings_fall_back_to_the_notice() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("update-settings.json");
        assert_eq!(load_preferences(&path), UpdatePreferences::default());
        std::fs::write(&path, "{ not json").expect("write");
        let loaded = load_preferences(&path);
        assert!(!loaded.notice_acknowledged);
        assert!(!loaded.allows_automatic_checks());
    }

    #[test]
    fn preferences_round_trip_through_the_file() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("nested").join("update-settings.json");
        let preferences = UpdatePreferences {
            checks_enabled: false,
            notice_acknowledged: true,
            skipped_version: Some("1.2.3".into()),
        };
        save_preferences(&path, &preferences).expect("save");
        assert_eq!(load_preferences(&path), preferences);
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn answering_the_notice_persists_the_choice() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("update-settings.json");
        let state = UpdateState::load(path.clone());
        assert!(!state.status().notice_acknowledged);
        state
            .update_preferences(|preferences| {
                preferences.checks_enabled = false;
                preferences.notice_acknowledged = true;
            })
            .expect("save");
        let reloaded = UpdateState::load(path);
        assert!(reloaded.status().notice_acknowledged);
        assert!(!reloaded.status().checks_enabled);
    }

    #[test]
    fn failed_save_keeps_the_previous_preferences() {
        let directory = tempfile::tempdir().expect("tempdir");
        // A directory where the file should be makes the rename fail.
        let path = directory.path().join("update-settings.json");
        std::fs::create_dir_all(&path).expect("blocking directory");
        let state = UpdateState::load(path);
        assert!(state
            .update_preferences(|preferences| preferences.notice_acknowledged = true)
            .is_err());
        assert!(!state.preferences().notice_acknowledged);
    }

    #[test]
    fn development_builds_never_self_update() {
        if cfg!(debug_assertions) {
            assert_ne!(install_kind(), InstallKind::InApp);
        }
    }
}
