//! Shareable game links: OS deep links (`arcadestr://game/<naddr>`) and the
//! commands that build and resolve them. Parsing rules live in
//! `arcadestr_core::share_link`; this module only wires them to Tauri.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arcadestr_app::models::GameListing as AppGameListing;
use arcadestr_core::share_link::{encode_listing_share, parse_listing_link, ShareLink};
use nostr::nips::nip19::ToBech32;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tauri_plugin_deep_link::DeepLinkExt;
use tracing::{debug, info, warn};

use crate::AppState;

/// Frontend event: links are waiting in [`take_pending_listing_links`].
pub(crate) const LISTING_LINK_EVENT: &str = "listing-link-opened";
/// Links kept while the frontend is not draining them.
const MAX_PENDING_LINKS: usize = 8;
/// Budget for the publisher's NIP-65 lookup when building a share link.
const RELAY_LIST_BUDGET: Duration = Duration::from_secs(3);
/// How long opening a link waits for the first relay connection.
const RELAY_CONNECT_WAIT: Duration = Duration::from_secs(8);
const RELAY_CONNECT_POLL: Duration = Duration::from_millis(500);

/// Validated links received from the OS, waiting for the frontend.
#[derive(Default)]
pub(crate) struct PendingListingLinks(Mutex<VecDeque<String>>);

impl PendingListingLinks {
    /// Queues a link if it is a valid game link. Returns whether it was queued.
    fn push(&self, link: &str) -> bool {
        if let Err(error) = parse_listing_link(link) {
            debug!(%error, "ignoring deep link that is not a game link");
            return false;
        }
        let Ok(mut queue) = self.0.lock() else {
            warn!("pending link queue is poisoned; dropping deep link");
            return false;
        };
        if queue.len() >= MAX_PENDING_LINKS {
            queue.pop_front();
        }
        queue.push_back(link.to_string());
        true
    }

    fn take(&self) -> Vec<String> {
        self.0
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default()
    }
}

/// Registers the deep-link handlers. Call from `setup`, after the
/// single-instance plugin (which forwards second-launch URLs here).
pub(crate) fn install<R: Runtime>(app: &AppHandle<R>) {
    app.manage(PendingListingLinks::default());

    // Installers register the scheme; an AppImage and dev builds must do it
    // themselves so the OS can find the current executable.
    #[cfg(target_os = "linux")]
    let needs_runtime_registration = cfg!(debug_assertions) || app.env().appimage.is_some();
    #[cfg(windows)]
    let needs_runtime_registration = cfg!(debug_assertions);
    #[cfg(any(target_os = "linux", windows))]
    if needs_runtime_registration {
        if let Err(error) = app.deep_link().register_all() {
            warn!(%error, "could not register the arcadestr:// link handler");
        }
    }

    match app.deep_link().get_current() {
        Ok(Some(urls)) => receive(app, urls.iter().map(|url| url.as_str())),
        Ok(None) => {}
        Err(error) => debug!(%error, "no startup deep link"),
    }

    let handle = app.clone();
    app.deep_link().on_open_url(move |event| {
        let urls = event.urls();
        receive(&handle, urls.iter().map(|url| url.as_str()));
    });
}

fn receive<'a, R: Runtime>(app: &AppHandle<R>, urls: impl Iterator<Item = &'a str>) {
    let Some(pending) = app.try_state::<PendingListingLinks>() else {
        return;
    };
    let mut queued = false;
    for url in urls {
        queued |= pending.push(url);
    }
    if queued {
        info!("game link received from the OS");
        crate::tray::show_main(app);
        if let Err(error) = app.emit(LISTING_LINK_EVENT, ()) {
            warn!(%error, "failed to notify the frontend of a game link");
        }
    }
}

/// Drains game links received from the OS. The frontend calls this on start
/// and whenever [`LISTING_LINK_EVENT`] fires, so no link is lost to a race.
#[tauri::command]
pub(crate) fn take_pending_listing_links(pending: State<'_, PendingListingLinks>) -> Vec<String> {
    pending.take()
}

/// Builds the share link for a listing, with up to two of the publisher's
/// NIP-65 write relays as hints. A missing relay list still yields a link.
#[tauri::command]
pub(crate) async fn listing_share_link(
    publisher_npub: String,
    listing_id: String,
    state: State<'_, AppState>,
) -> Result<ShareLink, String> {
    let client = { state.nostr.lock().await.clone() };
    let lookup = tokio::time::timeout(
        arcadestr_core::relay_manager::fetch_hang_guard(RELAY_LIST_BUDGET),
        client.fetch_relay_list_within(&publisher_npub, RELAY_LIST_BUDGET),
    )
    .await;
    let relay_hints = match lookup {
        Ok(Ok(relay_list)) => relay_list.write_relays,
        _ => {
            debug!("no NIP-65 relay list for {publisher_npub}; sharing without relay hints");
            Vec::new()
        }
    };
    encode_listing_share(&publisher_npub, &listing_id, relay_hints).map_err(|e| e.to_string())
}

/// Resolves a game link to the current signed revision of its listing.
#[tauri::command]
pub(crate) async fn resolve_listing_link(
    link: String,
    state: State<'_, AppState>,
) -> Result<AppGameListing, String> {
    let pointer = parse_listing_link(&link).map_err(|error| error.to_string())?;
    // A link that launched the app arrives before any relay has connected.
    wait_for_connected_relay(&state).await;

    let coordinate = pointer.coordinate();
    // Connected relays first: adding hint relays means new connections, and
    // the query then waits for them. Hints are only for listings we lack.
    let event =
        match crate::adp_commands::fetch_listing_event_by_coordinate(&state, &coordinate).await {
            Ok(event) => event,
            Err(_) if !pointer.relay_hints.is_empty() => {
                add_relay_hints(&state, &pointer.relay_hints).await;
                crate::adp_commands::fetch_listing_event_by_coordinate(&state, &coordinate)
                    .await
                    .map_err(|_| NOT_FOUND.to_string())?
            }
            Err(_) => return Err(NOT_FOUND.to_string()),
        };
    let listing = arcadestr_core::marketplace::parse_listing(event)?;
    // `fetch_listing_event_by_coordinate` already pins author, kind and `d`;
    // re-check so a parser change cannot widen what a link may open.
    let expected_npub = nostr::PublicKey::from_hex(&pointer.publisher_pubkey)
        .ok()
        .and_then(|key| key.to_bech32().ok());
    if listing.id != pointer.identifier || expected_npub.as_deref() != Some(&listing.merchant_npub)
    {
        return Err("The listing does not match the link.".to_string());
    }

    let buyer_pubkey_hex = {
        let auth = state.auth.lock().await;
        auth.public_key().map(|public_key| public_key.to_hex())
    };
    Ok(crate::enrich_listing_ownership(
        AppGameListing::from_listing(listing),
        Arc::clone(&state.database),
        buyer_pubkey_hex,
        "resolve_listing_link",
    )
    .await)
}

const NOT_FOUND: &str = "This game could not be found on your relays.";

/// Adds a link's relay hints to the pool. The relay manager applies the
/// user's relay policy; a refused hint just leaves the configured relays.
async fn add_relay_hints(state: &State<'_, AppState>, hints: &[String]) {
    let manager = {
        let shared = { state.nostr.lock().await.get_relay_manager().clone() };
        let manager = shared.lock().await.clone();
        manager
    };
    for url in hints {
        if let Err(error) = manager.add_discovered_relay(url.clone()).await {
            debug!("link relay hint {url} not added: {error}");
        }
    }
}

/// Waits up to [`RELAY_CONNECT_WAIT`] for one connected relay. Returns
/// immediately once any is connected; on timeout the fetch runs anyway and
/// reports "not found" through the normal path.
async fn wait_for_connected_relay(state: &State<'_, AppState>) {
    let manager_arc = { state.nostr.lock().await.relay_manager() };
    let deadline = tokio::time::Instant::now() + RELAY_CONNECT_WAIT;
    loop {
        let connected = {
            let manager = manager_arc.lock().await;
            manager
                .get_connected_relays()
                .await
                .iter()
                .any(|status| status.connected)
        };
        if connected || tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(RELAY_CONNECT_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcadestr_core::share_link::encode_listing_share;

    fn valid_link() -> String {
        encode_listing_share(
            "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            "game",
            Vec::<String>::new(),
        )
        .map(|link| link.app_url)
        .unwrap_or_default()
    }

    #[test]
    fn queue_accepts_only_game_links_and_drains_once() {
        let pending = PendingListingLinks::default();
        assert!(!pending.push("arcadestr://settings"));
        assert!(!pending.push("https://evil.example/game/naddr1x"));
        assert!(pending.push(&valid_link()));
        assert_eq!(pending.take(), vec![valid_link()]);
        assert!(pending.take().is_empty());
    }

    #[test]
    fn queue_is_bounded_and_keeps_the_newest_links() {
        let pending = PendingListingLinks::default();
        for _ in 0..MAX_PENDING_LINKS + 3 {
            assert!(pending.push(&valid_link()));
        }
        assert_eq!(pending.take().len(), MAX_PENDING_LINKS);
    }
}
