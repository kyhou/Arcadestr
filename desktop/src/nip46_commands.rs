// NIP-46 Tauri Commands (IPC Layer)
//
// These are the functions the Leptos frontend calls via `invoke()`.
// Each command is the single crossing point between the untrusted WebView and the trusted Rust backend.

use nostr::nips::nip46::NostrConnectURI;
use nostr::prelude::ToBech32;
use nostr::signer::NostrSigner;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use arcadestr_core::auth::{Account, AccountInfo, AccountManager, AuthState};
use arcadestr_core::nip46::{
    activate_profile, attempt_manual_reconnect, cancel_bunker_retry, clear_last_active_profile_id,
    delete_profile_from_keyring, generate_login_qr, get_profile_metadata_by_id,
    init_signer_session, list_profile_index, load_profile_from_keyring, logout, ping_active_signer,
    save_profile_to_keyring, set_last_active_profile_id, AppSignerState, ConnectionState,
    PendingQrState, ProfileMetadata, QrLoginSession, QrLoginStatus,
};
use arcadestr_core::signers::{ActiveSigner, SdkSignerAdapter};

fn local_account_json(account: &AccountInfo) -> serde_json::Value {
    serde_json::json!({
        "id": account.id,
        "name": account.display_name,
        "npub": account.npub,
        "signing_mode": "local",
        "last_used": account.last_used,
        "is_current": account.is_active,
        "picture": account.picture,
        "display_name": account.display_name,
        "username": serde_json::Value::Null,
        "nip05": serde_json::Value::Null,
        "about": serde_json::Value::Null,
    })
}

/// Active remote-signer account response. Carries the same secret-free label
/// metadata as the saved-profile list, so the active account is labelled
/// consistently after restart or switching, before kind-0 refresh completes.
async fn remote_account_json(
    app_state: &crate::AppState,
    profile_id: &str,
    npub: &str,
    name: String,
    stored: Option<&ProfileMetadata>,
) -> serde_json::Value {
    let mut cached = std::collections::HashMap::new();
    if let Some(profile) = app_state.user_cache.get(npub).await {
        cached.insert(npub.to_owned(), profile);
    }
    let profile = stored.cloned().map(|mut profile| {
        profile.id = profile_id.to_owned();
        profile.pubkey_bech32 = npub.to_owned();
        profile.name = name.clone();
        profile
    });
    let mut account = profile
        .map(|profile| {
            crate::command_contracts::build_list_saved_profiles_response(
                vec![profile],
                Some(profile_id),
                &cached,
            )["accounts"][0]
                .clone()
        })
        .unwrap_or_else(|| {
            serde_json::json!({
                "id": profile_id, "npub": npub, "name": name, "signing_mode": "nip46",
                "last_used": 0, "is_current": true,
                "display_name": cached.get(npub).and_then(|p| p.display_name.clone()),
                "picture": cached.get(npub).and_then(|p| p.picture.clone()),
            })
        });
    account["npub"] = serde_json::json!(npub);
    serde_json::json!({ "account": account })
}

fn local_account_login_json(account: &Account, name: Option<String>) -> serde_json::Value {
    serde_json::json!({
        "account": {
            "id": account.id,
            "name": name.or_else(|| account.display_name.clone()),
            "npub": account.npub,
            "signing_mode": "local",
            "last_used": account.last_used,
            "is_current": true,
        }
    })
}

fn activate_local_account(
    account_manager: &AccountManager,
    account: &Account,
    auth: &mut AuthState,
) -> Result<(), String> {
    let nsec = account_manager
        .get_nsec(account)
        .map_err(|err| err.to_string())?;
    auth.connect_with_key(&nsec)
        .map_err(|err| err.to_string())?;
    Ok(())
}

pub(crate) async fn auth_operation(
    state: &Arc<Mutex<AppSignerState>>,
) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    let gate = { state.lock().await.auth_operations.clone() };
    gate.acquire_owned()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn cancel_login(state: State<'_, Arc<Mutex<AppSignerState>>>) -> Result<(), String> {
    let _operation = auth_operation(state.inner()).await?;
    state.lock().await.invalidate_pending_auth();
    Ok(())
}

async fn activate_remote_account(
    signer: Arc<dyn nostr::NostrSigner>,
    app_state: &crate::AppState,
) -> Result<nostr::PublicKey, String> {
    let public_key = signer
        .get_public_key()
        .await
        .map_err(|error| format!("failed to get active signer pubkey: {error}"))?;
    install_remote_account(signer, public_key, app_state).await
}

async fn install_remote_account(
    signer: Arc<dyn nostr::NostrSigner>,
    public_key: nostr::PublicKey,
    app_state: &crate::AppState,
) -> Result<nostr::PublicKey, String> {
    let mut auth = app_state.auth.lock().await;
    auth.set_signer(ActiveSigner::Sdk(SdkSignerAdapter::new(signer)));
    auth.set_public_key(public_key);
    app_state
        .settlement_recovery
        .observe(Some(public_key.to_hex()));
    Ok(public_key)
}

/// Create and activate an encrypted local account from an nsec.
#[tauri::command]
pub async fn login_with_nsec(
    nsec: String,
    name: Option<String>,
    account_manager: State<'_, Arc<AccountManager>>,
    app_state: State<'_, crate::AppState>,
    signer_state: State<'_, Arc<Mutex<AppSignerState>>>,
) -> Result<serde_json::Value, String> {
    let _operation = auth_operation(signer_state.inner()).await?;
    prepare_local_login(signer_state.inner(), app_state.inner()).await;
    let account = account_manager
        .login_with_nsec(&nsec)
        .await
        .map_err(|err| err.to_string())?;
    finish_local_login(
        account,
        name,
        account_manager.inner(),
        app_state.inner(),
        signer_state.inner(),
    )
    .await
}

/// First half of a local-key login: drop any pending remote-signer flow.
/// Callers must hold the auth operation gate.
pub(crate) async fn prepare_local_login(
    signer_state: &Arc<Mutex<AppSignerState>>,
    app_state: &crate::AppState,
) {
    signer_state.lock().await.invalidate_pending_auth();
    app_state.settlement_recovery.activate(None);
}

/// Second half of a local-key login: label, deactivate any remote signer and
/// install the stored local key as the active signer.
pub(crate) async fn finish_local_login(
    account: Account,
    name: Option<String>,
    account_manager: &AccountManager,
    app_state: &crate::AppState,
    signer_state: &Arc<Mutex<AppSignerState>>,
) -> Result<serde_json::Value, String> {
    if let Some(display_name) = name.clone() {
        account_manager
            .update_profile(&account.id, Some(display_name), account.picture.clone())
            .await
            .map_err(|err| err.to_string())?;
    }

    cancel_bunker_retry(signer_state).await;
    clear_last_active_profile_id();
    {
        let mut signer_guard = signer_state.lock().await;
        signer_guard.session_generation = signer_guard.session_generation.wrapping_add(1);
        signer_guard.active_client = None;
        signer_guard.active_profile_id = None;
        signer_guard.connection_state = ConnectionState::Disconnected;
    }

    {
        let mut auth = app_state.auth.lock().await;
        activate_local_account(account_manager, &account, &mut auth)?;
        app_state
            .settlement_recovery
            .observe(Some(account.pubkey.clone()));
    }

    Ok(local_account_login_json(&account, name))
}

/// Called by Leptos when the user submits a bunker URI or NIP-05 address.
/// Flow A entry point - BLOCKING VERSION (waits for handshake).
/// On success: saves profile to keyring and returns the user npub.
///
/// IMPORTANT: This function BLOCKS until the user approves the connection
/// in their signer app (Amber, nsec.app, etc.). The frontend will show
/// "Connecting..." during this time.
#[tauri::command]
pub async fn connect_bunker(
    identifier: String,
    display_name: String,
    state: State<'_, Arc<Mutex<AppSignerState>>>,
    app_handle: AppHandle,
    app_state: State<'_, crate::AppState>,
) -> Result<serde_json::Value, String> {
    let generation = {
        let _operation = auth_operation(state.inner()).await?;
        state.lock().await.invalidate_pending_auth()
    };
    info!(
        "connect_bunker called (blocking handshake): display_name={}",
        display_name
    );

    // STEP 1: Parse the identifier to get bunker_uri and optional user_pubkey hint
    let (bunker_uri, _user_pubkey_hint) = if identifier.contains('@') {
        // NIP-05 identifier - resolve to get bunker URI
        match resolve_nip05_to_uri_and_pubkey(&identifier).await {
            Ok((uri, pubkey)) => (uri, Some(pubkey)),
            Err(e) => {
                error!("Failed to resolve NIP-05: {}", e);
                return Err(format!("Failed to resolve NIP-05: {}", e));
            }
        }
    } else {
        // Parse bunker URI directly
        match parse_bunker_uri(&identifier) {
            Ok(uri) => (uri, None),
            Err(e) => {
                error!("Failed to parse bunker URI: {}", e);
                return Err(format!("Invalid bunker URI: {}", e));
            }
        }
    };

    // STEP 2: Set up auth URL handler for bunkers that need browser approval (e.g., nsec.app)
    let app_handle_clone = app_handle.clone();
    let auth_url_handler = move |auth_url: url::Url| {
        info!(
            "Auth URL received from bunker: {}",
            arcadestr_core::connection_secrets::redact_url_query(auth_url.as_str())
        );
        // Emit event to frontend to open browser
        let _ = app_handle_clone.emit("bunker-auth-challenge", auth_url.to_string());
    };

    // STEP 3: Perform BLOCKING NIP-46 handshake
    // This waits for the user to approve the connection in their signer app
    info!("Starting blocking NIP-46 handshake...");
    let bunker_uri_string: String = bunker_uri.to_string();
    let (mut profile, client) = init_signer_session(&bunker_uri_string, Some(auth_url_handler))
        .await
        .map_err(|e| {
            error!("NIP-46 handshake failed: {}", e);
            format!("Failed to connect to bunker: {}", e)
        })?;

    info!(
        "NIP-46 handshake successful! user_pubkey={}",
        profile.user_pubkey.to_hex()
    );

    // STEP 4: Allow the user to override the auto-generated name
    if !display_name.is_empty() {
        // A pasted connection URI is never accepted as a label.
        profile.name = arcadestr_core::connection_secrets::sanitize_account_label(
            &display_name,
            &profile.user_pubkey.to_hex(),
        );
    }

    // Approval can arrive after cancellation or another account selection.
    let _operation = auth_operation(state.inner()).await?;
    if state.lock().await.auth_generation != generation {
        return Err("Login canceled or superseded".into());
    }
    // STEP 5: Save to keyring
    save_profile_to_keyring(&profile).map_err(|e| {
        error!("save_profile_to_keyring failed: {}", e);
        e.to_string()
    })?;

    info!("Profile saved to keyring: id={}", profile.id);

    // STEP 6: Get bunker pubkey for state management
    profile
        .bunker_uri
        .remote_signer_public_key()
        .ok_or("No remote signer public key in URI")?;

    // STEP 7: Update state with the client
    {
        let mut state_guard = state.lock().await;
        state_guard.session_generation = state_guard.session_generation.wrapping_add(1);
        state_guard.active_client = Some(client.clone());
        state_guard.active_profile_id = Some(profile.id.clone());
        state_guard.connection_state = ConnectionState::Connected; // Already connected!
    }
    let signer = client
        .signer()
        .await
        .map_err(|error| format!("failed to access active signer: {error}"))?;
    activate_remote_account(signer, &app_state).await?;

    // STEP 8: Set as last active profile for auto-restore on next startup
    if let Err(e) = set_last_active_profile_id(&profile.id) {
        warn!("Failed to set last active profile ID: {}", e);
    }

    // STEP 9: Return success with correct user npub
    let user_npub = profile
        .user_pubkey
        .to_bech32()
        .map_err(|e| format!("Failed to encode pubkey: {}", e))?;

    info!("Authentication complete! user_npub={}", user_npub);

    // Return profile info with connected state
    Ok(serde_json::json!({
        "id": profile.id,
        "name": profile.name,
        "pubkey": user_npub,
        "pubkey_hex": profile.user_pubkey.to_hex(),
        "connection_state": "connected",
    }))
}

/// Parse a bunker:// URI and extract the NostrConnectURI
/// Note: The user_pubkey is NOT available from the bunker URI itself - it must be
/// obtained from the NIP-46 handshake via get_public_key().
fn parse_bunker_uri(uri_str: &str) -> Result<NostrConnectURI, String> {
    use nostr::nips::nip46::NostrConnectURI;

    let uri = NostrConnectURI::parse(uri_str)
        .map_err(|e| format!("Failed to parse bunker URI: {}", e))?;

    // For bunker URIs, we cannot determine the user pubkey from the URI alone.
    // The user pubkey will be obtained during the NIP-46 handshake.
    Ok(uri)
}

/// Resolve NIP-05 identifier to NostrConnectURI and public key
async fn resolve_nip05_to_uri_and_pubkey(
    identifier: &str,
) -> Result<(nostr::nips::nip46::NostrConnectURI, nostr::PublicKey), String> {
    use nostr::nips::nip05;

    let address = nostr::nips::nip05::Nip05Address::parse(identifier)
        .map_err(|e| format!("Invalid NIP-05 format: {}", e))?;

    let client = reqwest::Client::new();
    let url = format!(
        "https://{}/.well-known/nostr.json?name={}",
        address.domain(),
        address.name()
    );

    info!("Fetching NIP-05 from: {}", url);

    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch NIP-05: {}", e))?;

    let json: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("Failed to parse NIP-05 JSON: {}", e))?;

    // Extract the public key from the response
    let names = json
        .get("names")
        .and_then(|n| n.as_object())
        .ok_or_else(|| "No 'names' field in NIP-05 response".to_string())?;

    let pubkey_hex = names
        .get(address.name())
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            format!(
                "No pubkey found for '{}' in NIP-05 response",
                address.name()
            )
        })?;

    let pubkey = nostr::PublicKey::from_hex(pubkey_hex)
        .map_err(|e| format!("Invalid pubkey in NIP-05 response: {}", e))?;

    // Get NIP-46 relays from the response
    let nip46_relays = json
        .get("nip46")
        .and_then(|n| n.as_object())
        .and_then(|n| n.get(address.name()))
        .and_then(|v| v.as_array())
        .ok_or_else(|| "No NIP-46 relays found in NIP-05 response".to_string())?;

    if nip46_relays.is_empty() {
        return Err("NIP-46 relay list is empty".to_string());
    }

    // Parse relay URLs
    let mut relays = Vec::new();
    for relay_url in nip46_relays {
        if let Some(url_str) = relay_url.as_str() {
            match url_str.parse::<nostr::types::url::RelayUrl>() {
                Ok(url) => relays.push(url),
                Err(e) => warn!("Invalid relay URL in NIP-05 response: {}", e),
            }
        }
    }

    if relays.is_empty() {
        return Err("No valid NIP-46 relays found".to_string());
    }

    let relay_count = relays.len();

    // Create NostrConnectURI
    let uri = nostr::nips::nip46::NostrConnectURI::client(pubkey, relays, "Arcadestr");

    info!(
        "Resolved NIP-05 {} to pubkey {} with {} relays",
        identifier, pubkey_hex, relay_count
    );

    Ok((uri, pubkey))
}

/// Get the current NIP-46 connection status
/// Called by frontend to poll for connection state changes
fn regtest_probe_allowed(debug: bool, opt_in: Option<&str>) -> bool {
    debug && opt_in == Some("true")
}

#[cfg(test)]
mod probe_tests {
    #[test]
    fn probe_requires_debug_and_explicit_opt_in() {
        assert!(!super::regtest_probe_allowed(false, Some("true")));
        assert!(!super::regtest_probe_allowed(true, None));
        assert!(!super::regtest_probe_allowed(true, Some("TRUE")));
        assert!(super::regtest_probe_allowed(true, Some("true")));
    }
}

/// Non-paying debug probe. Never accepts user payloads, persists data, or publishes events.
#[tauri::command]
pub async fn regtest_nip44_probe(app_state: State<'_, crate::AppState>) -> Result<String, String> {
    use arcadestr_core::signers::NostrSigner as _;
    if !regtest_probe_allowed(
        cfg!(debug_assertions),
        std::env::var("ARCADESTR_REGTEST_NIP46_PROBE")
            .ok()
            .as_deref(),
    ) {
        return Err("Regtest signer probe is disabled".into());
    }
    let auth = app_state.auth.lock().await.clone();
    let buyer = auth.public_key().ok_or("Connect a remote signer first")?;
    let signer = auth.signer().ok_or("Connect a remote signer first")?;
    if !matches!(signer, ActiveSigner::Sdk(_) | ActiveSigner::Nip46(_)) {
        return Err("Remote signer required for the regtest probe".into());
    }
    let peer = nostr::Keys::generate();
    let expected = "Arcadestr non-paying Gate 3 NIP-44 challenge";
    let ciphertext = nostr::nips::nip44::encrypt(
        peer.secret_key(),
        &buyer,
        expected,
        nostr::nips::nip44::Version::V2,
    )
    .map_err(|_| "Unable to prepare the local challenge")?;
    let plaintext = signer.nip44_decrypt(&peer.public_key(), &ciphertext).await
        .map_err(|error| match error {
            arcadestr_core::signers::SignerError::AuthorizationDenied =>
                "Remote signer denied authorization. Grant permission in the signer and retry; no payment was sent.",
            arcadestr_core::signers::SignerError::ConnectionTimeout =>
                "Remote signer timed out. Check its connection and retry; no payment was sent.",
            _ => "Remote signer decryption failed; no payment was sent.",
        })?;
    if app_state.auth.lock().await.public_key() != Some(buyer) {
        return Err("Active account changed; probe result ignored".into());
    }
    if plaintext != expected {
        return Err("Signer returned an invalid challenge result".into());
    }
    Ok("NIP-44 decryption verified. No payment or storage changes.".into())
}

#[tauri::command]
pub async fn get_connection_status(
    state: State<'_, Arc<Mutex<AppSignerState>>>,
) -> Result<serde_json::Value, String> {
    let state_guard = state.lock().await;

    let status = match &state_guard.connection_state {
        ConnectionState::Disconnected => "disconnected",
        ConnectionState::Connecting => "connecting",
        ConnectionState::Connected => "connected",
        ConnectionState::Failed(_) => "failed",
    };

    let error = match &state_guard.connection_state {
        ConnectionState::Failed(e) => Some(e.clone()),
        _ => None,
    };

    Ok(serde_json::json!({
        "status": status,
        "error": error,
        "has_active_client": state_guard.active_client.is_some(),
        "is_offline_mode": state_guard.is_offline_mode,
    }))
}

/// Called by Leptos to start a QR login session.
/// Flow B entry point. Returns the URI string for QR rendering.
/// The frontend renders the string as a QR code and polls for connection.
#[tauri::command]
pub async fn start_qr_login(
    state: State<'_, Arc<Mutex<AppSignerState>>>,
    _app_handle: AppHandle,
) -> Result<String, String> {
    let _operation = auth_operation(state.inner()).await?;
    state.lock().await.invalidate_pending_auth();
    info!("start_qr_login called");

    // Generate QR with no specific permissions requested
    let (uri_string, app_keys, secret) = generate_login_qr(None).await.map_err(|e| {
        error!("generate_login_qr failed: {}", e);
        e.to_string()
    })?;

    let session = QrLoginSession::start(&uri_string, app_keys, secret, 300)
        .await
        .map_err(|_| "Could not start the QR login listener".to_string())?;
    // Store pending QR state in AppSignerState
    {
        let mut state_guard = state.lock().await;
        state_guard.pending_qr = Some(PendingQrState {
            uri: uri_string.clone(),
            session: Some(Arc::new(session)),
            created_at: std::time::Instant::now(),
        });
    }

    info!("QR login started, URI generated and stored in pending state");
    Ok(uri_string)
}

/// Check if a QR connection has been established.
/// Called by frontend to poll for connection status after showing QR.
/// Returns the profile info if connected, or None if still waiting.
#[tauri::command]
pub async fn check_qr_connection(
    state: State<'_, Arc<Mutex<AppSignerState>>>,
    app_handle: AppHandle,
    app_state: State<'_, crate::AppState>,
) -> Result<Option<serde_json::Value>, String> {
    tracing::debug!("check_qr_connection called");

    let (pending, generation) = {
        let state_guard = state.lock().await;
        (
            state_guard
                .pending_qr
                .clone()
                .ok_or("No QR login in progress")?,
            state_guard.auth_generation,
        )
    };

    // Check if QR has expired (5 minute timeout)
    if pending.created_at.elapsed().as_secs() > 300 {
        // Clear expired QR state
        let mut state_guard = state.lock().await;
        if state_guard.auth_generation == generation {
            state_guard.invalidate_pending_auth();
        }
        return Err("QR code expired. Please generate a new one.".to_string());
    }

    let session = pending.session.as_ref().ok_or("QR listener unavailable")?;
    match session.status() {
        QrLoginStatus::Waiting => Ok(None),
        QrLoginStatus::Ready { profile, client } => {
            let _operation = auth_operation(state.inner()).await?;
            {
                let guard = state.lock().await;
                if !guard.can_complete_qr(generation, &pending.uri) {
                    return Err("QR login canceled or superseded".into());
                }
            }
            info!("QR connection established for profile: {}", profile.id);

            // Save profile to keyring
            if let Err(e) = save_profile_to_keyring(&profile) {
                error!("Failed to save QR profile to keyring: {}", e);
                state.lock().await.invalidate_pending_auth();
                return Err(format!("Connected but failed to save profile: {}", e));
            }

            {
                let mut state_guard = state.lock().await;
                state_guard.pending_qr = None;
                state_guard.session_generation = state_guard.session_generation.wrapping_add(1);
                state_guard.active_profile_id = Some(profile.id.clone());
                state_guard.active_client = Some(client.clone());
                state_guard.connection_state = ConnectionState::Connected;
            }
            let signer = client
                .signer()
                .await
                .map_err(|error| format!("failed to access QR signer: {error}"))?;
            install_remote_account(signer, profile.user_pubkey, &app_state).await?;
            if let Err(error) = set_last_active_profile_id(&profile.id) {
                warn!("Failed to persist active QR profile: {error}");
            }
            session.accept();

            info!(
                "QR profile {} activated with its connected signer",
                profile.id
            );

            // Emit success event
            let user_npub = profile.user_pubkey.to_bech32().map_err(|e| e.to_string())?;
            let _ = app_handle.emit("qr-login-complete", user_npub.clone());

            // Return profile info
            Ok(Some(serde_json::json!({
                "id": profile.id,
                "name": profile.name,
                "pubkey": user_npub,
                "pubkey_hex": profile.user_pubkey.to_hex(),
            })))
        }
        QrLoginStatus::Failed(error) => {
            let mut guard = state.lock().await;
            if guard.can_complete_qr(generation, &pending.uri) {
                guard.invalidate_pending_auth();
            }
            Err(error)
        }
    }
}

/// Called by Leptos to list all saved profiles for the profile switcher UI.
/// Returns an array of { id, name, npub, is_current, picture, display_name, etc. } — NO secrets.
/// Deduplicates by npub (only shows first profile for each npub).
#[tauri::command]
pub async fn list_saved_profiles(
    signer_state: State<'_, Arc<Mutex<AppSignerState>>>,
    app_state: State<'_, crate::AppState>,
    account_manager: State<'_, Arc<AccountManager>>,
) -> Result<serde_json::Value, String> {
    info!("list_saved_profiles called");

    // Get the currently active profile ID from state
    let active_profile_id = {
        let state_guard = signer_state.lock().await;
        state_guard.active_profile_id.clone()
    };

    let profiles = profile_index().await;

    let mut cached_profiles = std::collections::HashMap::new();
    for profile in &profiles {
        if let Some(cached) = app_state.user_cache.get(&profile.pubkey_bech32).await {
            cached_profiles.insert(profile.pubkey_bech32.clone(), cached);
        }
    }
    let mut accounts_list: Vec<serde_json::Value> =
        crate::command_contracts::build_list_saved_profiles_response(
            profiles,
            active_profile_id.as_deref(),
            &cached_profiles,
        )["accounts"]
            .as_array()
            .cloned()
            .unwrap_or_default();

    let local_accounts = account_manager
        .list_accounts()
        .await
        .map_err(|err| err.to_string())?;
    for account in local_accounts {
        if !accounts_list.iter().any(|entry| {
            entry.get("npub").and_then(|value| value.as_str()) == Some(account.npub.as_str())
        }) {
            let mut entry = local_account_json(&account);
            if let Some(profile) = app_state.user_cache.get(&account.npub).await {
                entry["picture"] = serde_json::json!(profile.picture);
                entry["display_name"] = serde_json::json!(profile.display_name);
                entry["username"] = serde_json::json!(profile.name);
                entry["nip05"] = serde_json::json!(profile.nip05);
                entry["about"] = serde_json::json!(profile.about);
            }
            accounts_list.push(entry);
        }
    }

    info!("Returning {} unique profiles", accounts_list.len());
    Ok(serde_json::json!({
        "accounts": accounts_list,
    }))
}

/// Switch the active session to a different saved profile.
#[tauri::command]
pub async fn switch_profile(
    profile_id: String,
    state: State<'_, Arc<Mutex<AppSignerState>>>,
    app_handle: AppHandle,
    app_state: State<'_, crate::AppState>,
    account_manager: State<'_, Arc<AccountManager>>,
) -> Result<serde_json::Value, String> {
    let _operation = auth_operation(state.inner()).await?;
    state.lock().await.invalidate_pending_auth();
    app_state.settlement_recovery.activate(None);
    info!("switch_profile called: profile_id={}", profile_id);

    // STEP 1: Cancel any existing bunker retry task
    cancel_bunker_retry(state.inner()).await;

    if let Some(account) = account_manager
        .get_account(&profile_id)
        .await
        .map_err(|err| err.to_string())?
    {
        let account = account_manager
            .switch_account(&account.id)
            .await
            .map_err(|err| err.to_string())?;
        clear_last_active_profile_id();
        {
            let mut signer_guard = state.lock().await;
            signer_guard.session_generation = signer_guard.session_generation.wrapping_add(1);
            signer_guard.active_client = None;
            signer_guard.active_profile_id = None;
            signer_guard.connection_state = ConnectionState::Disconnected;
        }
        {
            let mut auth = app_state.auth.lock().await;
            activate_local_account(account_manager.inner(), &account, &mut auth)?;
            app_state
                .settlement_recovery
                .observe(Some(account.pubkey.clone()));
        }
        let npub = account.npub.clone();
        let _ = app_handle.emit("auth_success", npub);
        return Ok(local_account_login_json(
            &account,
            account.display_name.clone(),
        ));
    }

    // Get the profile metadata to find the bunker pubkey
    let metadata = match get_profile_metadata_by_id(&profile_id) {
        Some(m) => m,
        None => {
            error!("Profile metadata {} not found in index", profile_id);
            return Err(format!("Profile not found: {}", profile_id));
        }
    };

    // Determine which key to use for loading the profile
    let key_to_use = if metadata.bunker_pubkey_hex.is_empty() {
        // Old profile - use profile_id
        profile_id.clone()
    } else {
        // New profile - use bunker_pubkey_hex
        metadata.bunker_pubkey_hex.clone()
    };

    // Load the full profile. A locked or unavailable credential store is
    // reported as such (with a retry path); it is never treated as "not found".
    let key = key_to_use.clone();
    match tokio::task::spawn_blocking(move || {
        arcadestr_core::nip46::try_load_profile_from_keyring(&key)
    })
    .await
    {
        Ok(Ok(Some(_))) => {}
        Ok(Ok(None)) => {
            error!(
                "Profile {} not found in keyring (key: {})",
                profile_id, key_to_use
            );
            return Err(format!("Profile not found: {}", profile_id));
        }
        Ok(Err(_)) => {
            return Err(arcadestr_core::credential_store::status()
                .message()
                .to_string())
        }
        Err(error) => return Err(format!("Signer profile could not be loaded: {error}")),
    }

    // All NIP-46 profiles retain enough data to restore a signing client.
    // Use the key_to_use (bunker_pubkey_hex for new profiles, profile_id for old)
    activate_profile(state.inner(), &key_to_use)
        .await
        .map_err(|e| {
            error!("activate_profile failed: {}", e);
            e.to_string()
        })?;

    // Set as last active profile
    if let Err(e) = set_last_active_profile_id(&profile_id) {
        warn!("Failed to set last active profile ID: {}", e);
    }

    // Get the activated profile info
    let client = { state.lock().await.active_client.clone() }
        .ok_or_else(|| "Failed to activate profile - no active client".to_string())?;
    let signer = client
        .signer()
        .await
        .map_err(|error| format!("failed to access active signer: {error}"))?;
    let pubkey = activate_remote_account(signer, &app_state).await?;
    let user_npub = pubkey.to_bech32().unwrap_or_default();
    let _ = app_handle.emit("auth_success", user_npub.clone());
    let name = metadata.name.clone();
    Ok(remote_account_json(&app_state, &profile_id, &user_npub, name, Some(&metadata)).await)
}

/// Attempt to manually reconnect to the bunker.
/// This is called when the user clicks the "reconnect" button in offline mode.
#[tauri::command]
pub async fn attempt_reconnect(
    state: State<'_, Arc<Mutex<AppSignerState>>>,
    app_handle: AppHandle,
) -> Result<serde_json::Value, String> {
    info!("attempt_reconnect called");

    match attempt_manual_reconnect(state.inner()).await {
        Ok(_) => {
            info!("Manual reconnect successful");

            // Get the user pubkey
            let client = { state.lock().await.active_client.clone() };
            if let Some(client) = client {
                match client.signer().await {
                    Ok(signer) => match signer.get_public_key().await {
                        Ok(pubkey) => {
                            let user_npub = pubkey.to_bech32().unwrap_or_default();
                            let _ = app_handle.emit("bunker_reconnected", user_npub.clone());
                            Ok(serde_json::json!({
                                "success": true,
                                "npub": user_npub,
                            }))
                        }
                        Err(e) => Err(format!("Connected but failed to get pubkey: {}", e)),
                    },
                    Err(e) => Err(format!("Connected but failed to get signer: {}", e)),
                }
            } else {
                Ok(serde_json::json!({ "success": true }))
            }
        }
        Err(e) => {
            error!("Manual reconnect failed: {}", e);
            Err(format!("Reconnect failed: {}", e))
        }
    }
}

#[cfg(test)]
mod local_account_tests {
    use super::*;
    use nostr::{Keys, ToBech32};
    use tauri::Manager;

    #[tokio::test]
    async fn cancel_login_rejects_pending_approval_without_disconnecting_selected_account() {
        let app = tauri::test::mock_app();
        let mut signer = AppSignerState::new();
        signer.active_profile_id = Some("existing-account".into());
        signer.connection_state = ConnectionState::Connecting;
        signer.session_generation = 7;
        let generation = signer.invalidate_pending_auth();
        signer.pending_qr = Some(PendingQrState {
            uri: "nostrconnect://pending".into(),
            session: None,
            created_at: std::time::Instant::now(),
        });
        let signer = Arc::new(Mutex::new(signer));
        app.manage(signer.clone());
        cancel_login(app.state()).await.expect("cancel command");
        let state = signer.lock().await;
        assert!(!state.can_complete_qr(generation, "nostrconnect://pending"));
        assert_eq!(state.active_profile_id.as_deref(), Some("existing-account"));
        assert_eq!(state.session_generation, 7);
        assert_eq!(state.connection_state, ConnectionState::Connecting);
    }

    #[test]
    fn local_account_login_response_contains_local_signing_metadata() {
        let keys = Keys::generate();
        let npub = keys
            .public_key()
            .to_bech32()
            .expect("generated public key should encode");
        let account = Account {
            id: "user_test".to_string(),
            pubkey: keys.public_key().to_hex(),
            npub: npub.clone(),
            signing_mode: arcadestr_core::auth::SigningMode::Local,
            encrypted_nsec: None,
            display_name: None,
            picture: None,
            created_at: 0,
            last_used: 0,
            is_active: true,
        };

        let result = local_account_login_json(&account, Some("Local test".to_string()));

        assert_eq!(result["account"]["npub"], npub);
        assert_eq!(result["account"]["signing_mode"], "local");
        assert_eq!(result["account"]["name"], "Local test");
    }
}

/// Delete a saved profile permanently (removes from keyring).
/// If it is the active profile, logout first.
#[tauri::command]
pub async fn delete_profile(
    profile_id: String,
    state: State<'_, Arc<Mutex<AppSignerState>>>,
    app_state: State<'_, crate::AppState>,
    account_manager: State<'_, Arc<AccountManager>>,
) -> Result<(), String> {
    let _operation = auth_operation(state.inner()).await?;
    state.lock().await.invalidate_pending_auth();
    info!("delete_profile called: profile_id={}", profile_id);

    if account_manager
        .get_account(&profile_id)
        .await
        .map_err(|err| err.to_string())?
        .is_some()
    {
        account_manager
            .delete_account(&profile_id)
            .await
            .map_err(|err| err.to_string())?;
        let mut auth = app_state.auth.lock().await;
        auth.disconnect();
        app_state.settlement_recovery.activate(None);
        drop(auth);
        let mut signer_guard = state.lock().await;
        signer_guard.session_generation = signer_guard.session_generation.wrapping_add(1);
        signer_guard.active_client = None;
        signer_guard.active_profile_id = None;
        signer_guard.connection_state = ConnectionState::Disconnected;
        return Ok(());
    }

    // Get the profile metadata to find the bunker pubkey
    let metadata = match get_profile_metadata_by_id(&profile_id) {
        Some(m) => m,
        None => {
            error!("Profile metadata {} not found in index", profile_id);
            return Err(format!("Profile not found: {}", profile_id));
        }
    };

    // Check if this is the active profile (compare by profile_id)
    // For old profiles without bunker_pubkey_hex, we use the profile_id
    let key_to_delete = if metadata.bunker_pubkey_hex.is_empty() {
        // Old profile - use profile_id as the key
        profile_id.clone()
    } else {
        // New profile - use bunker_pubkey_hex as the key
        metadata.bunker_pubkey_hex.clone()
    };

    {
        let state_guard = state.lock().await;
        // Check if active_profile_id matches either the bunker pubkey or the profile id
        let is_active = state_guard.active_profile_id.as_ref() == Some(&key_to_delete)
            || state_guard.active_profile_id.as_ref() == Some(&profile_id);
        if is_active {
            info!("Profile {} is active, logging out first", profile_id);
            drop(state_guard);
            logout(state.inner()).await;
        }
    }

    delete_profile_from_keyring(&key_to_delete).map_err(|e| {
        error!("delete_profile_from_keyring failed: {}", e);
        e.to_string()
    })?;

    // Always clear last active profile ID to prevent restore attempts of deleted profile
    info!(
        "Clearing last active profile ID after deleting profile {}",
        profile_id
    );
    clear_last_active_profile_id();

    // Also clear the active session state if this was the active profile
    {
        let mut state_guard = state.lock().await;
        if state_guard.active_profile_id.as_ref() == Some(&profile_id)
            || state_guard.active_profile_id.as_ref() == Some(&key_to_delete)
        {
            info!(
                "Clearing active session state for deleted profile {}",
                profile_id
            );
            state_guard.active_profile_id = None;
            state_guard.active_client = None;
            state_guard.connection_state = ConnectionState::Disconnected;
        }
    }

    Ok(())
}

/// Sign and publish a game event (example usage from game logic).
/// This demonstrates how all signing is transparently routed to the bunker.
#[tauri::command]
pub async fn publish_game_score(
    score: u64,
    state: State<'_, Arc<Mutex<AppSignerState>>>,
) -> Result<String, String> {
    let state_guard = state.lock().await;

    let _client = state_guard
        .active_client
        .as_ref()
        .ok_or("No active session. Please log in first.")?;

    // The client knows it holds a NostrConnect internally.
    // To sign an event, we would:
    //   1. Create an EventBuilder for the game score
    //   2. Use the client to sign it (which sends NIP-46 request to bunker)
    //   3. Return the event ID

    // For now, return a placeholder since we need the full event builder integration
    info!("publish_game_score called with score: {}", score);

    // TODO: Implement full event signing via NIP-46
    // let builder = nostr::EventBuilder::text_note(format!("I scored {} on Arcadestr!", score));
    // let event = client.sign_event_builder(builder).await?;

    Ok(format!("score_{}_published", score))
}

/// Ping the active bunker to check connection health.
/// Emits "bunker-heartbeat" event.
#[tauri::command]
pub async fn ping_bunker(
    state: State<'_, Arc<Mutex<AppSignerState>>>,
    app_handle: AppHandle,
) -> Result<serde_json::Value, String> {
    let is_alive = ping_active_signer(state.inner()).await;

    let payload = serde_json::json!({
        "alive": is_alive,
    });

    let _ = app_handle.emit("bunker-heartbeat", payload.clone());

    Ok(payload)
}

/// Logout from current session.
#[tauri::command]
pub async fn logout_nip46(
    state: State<'_, Arc<Mutex<AppSignerState>>>,
    app_handle: AppHandle,
    app_state: State<'_, crate::AppState>,
    account_manager: State<'_, Arc<AccountManager>>,
) -> Result<(), String> {
    let _operation = auth_operation(state.inner()).await?;
    state.lock().await.invalidate_pending_auth();
    info!("logout_nip46 called");
    logout(state.inner()).await;
    account_manager
        .clear_active_account()
        .await
        .map_err(|err| err.to_string())?;
    app_state.auth.lock().await.disconnect();
    app_state.settlement_recovery.activate(None);

    // Emit logout event to notify frontend
    let _ = app_handle.emit("auth_logout", ());
    info!("Emitted auth_logout event");

    Ok(())
}

/// Check if any saved profiles exist (for startup check)
#[tauri::command]
pub async fn has_accounts(account_manager: State<'_, Arc<AccountManager>>) -> Result<bool, String> {
    info!("has_accounts called");
    let profiles = profile_index().await;
    let has_local_accounts = account_manager
        .has_accounts()
        .await
        .map_err(|err| err.to_string())?;
    Ok(!profiles.is_empty() || has_local_accounts)
}

/// Bounded profile-index read off the async runtime. When the credential store
/// is unavailable this returns the non-secret local metadata cache.
async fn profile_index() -> Vec<ProfileMetadata> {
    tokio::task::spawn_blocking(list_profile_index)
        .await
        .unwrap_or_default()
}

fn credential_status_json(
    status: &arcadestr_core::credential_store::CredentialStoreStatus,
    restored: bool,
) -> serde_json::Value {
    let mut value = serde_json::to_value(status).unwrap_or_else(|_| serde_json::json!({}));
    value["message"] = serde_json::json!(status.message());
    value["restored"] = serde_json::json!(restored);
    value
}

/// Report whether the OS credential store is usable. Never prompts.
#[tauri::command]
pub async fn get_credential_store_status() -> Result<serde_json::Value, String> {
    Ok(credential_status_json(
        &arcadestr_core::credential_store::status(),
        false,
    ))
}

/// Explicit user retry after unlocking the system keyring. May show an unlock
/// prompt; waits a bounded time. If the store becomes available, the saved
/// remote-signer session is restored unless a newer login/switch already
/// happened (restore refuses to overwrite a newer session).
#[tauri::command]
pub async fn retry_credential_store(
    state: State<'_, Arc<Mutex<AppSignerState>>>,
) -> Result<serde_json::Value, String> {
    let status = tokio::task::spawn_blocking(arcadestr_core::nip46::retry_credential_store)
        .await
        .map_err(|error| format!("Credential store retry failed: {error}"))?;
    let restored = status == arcadestr_core::credential_store::CredentialStoreStatus::Available
        && matches!(
            arcadestr_core::nip46::restore_session_on_startup(state.inner()).await,
            arcadestr_core::nip46::SessionRestoreResult::Success
        );
    Ok(credential_status_json(&status, restored))
}

/// Load the currently active account if one exists
/// Returns the active profile info or error if none is active
#[tauri::command]
pub async fn load_active_account(
    state: State<'_, Arc<Mutex<AppSignerState>>>,
    app_state: State<'_, crate::AppState>,
    account_manager: State<'_, Arc<AccountManager>>,
) -> Result<serde_json::Value, String> {
    // Do not depend on the startup task winning a race against frontend mount.
    arcadestr_core::nip46::restore_session_on_startup(state.inner()).await;
    let _operation = auth_operation(state.inner()).await?;
    info!("load_active_account called");

    let (active_profile_id, active_client) = {
        let state_guard = state.lock().await;
        (
            state_guard.active_profile_id.clone(),
            state_guard.active_client.clone(),
        )
    };

    // Check if we have an active profile
    if let Some(profile_id) = active_profile_id {
        // Get profile metadata for the name
        let profile_name = get_profile_metadata_by_id(&profile_id)
            .map(|m| m.name)
            .unwrap_or_default();

        // Try to get the client and fetch pubkey
        if let Some(client) = active_client {
            let signer = client
                .signer()
                .await
                .map_err(|error| format!("failed to access active signer: {error}"))?;
            let pubkey = activate_remote_account(signer, &app_state).await?;
            let user_npub = pubkey.to_bech32().unwrap_or_default();
            let metadata = get_profile_metadata_by_id(&profile_id);
            return Ok(remote_account_json(
                &app_state,
                &profile_id,
                &user_npub,
                profile_name,
                metadata.as_ref(),
            )
            .await);
        }
    }

    if let Some(account) = account_manager
        .load_active_account()
        .await
        .map_err(|err| err.to_string())?
    {
        let mut auth = app_state.auth.lock().await;
        activate_local_account(account_manager.inner(), &account, &mut auth)?;
        app_state
            .settlement_recovery
            .observe(Some(account.pubkey.clone()));
        return Ok(local_account_login_json(
            &account,
            account.display_name.clone(),
        ));
    }

    // No active account
    Err("No active account".to_string())
}
