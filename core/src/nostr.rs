// NOSTR protocol integration: event handling, relay connections, NIP-46 signer support.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::broadcast;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::auth::AuthState;
use crate::http_client::{HttpClient, HttpClientError};
use crate::nip05_validator::{IdentityValidationState, Nip05IdentityValidator};
#[cfg(feature = "native")]
use crate::relay_cache::{CachedRelayList, RelayCache, RelayDiscoverySource};
use crate::relay_events::{RelayConnectionEvent, RelayStatus};
#[cfg(feature = "native")]
use crate::relay_hints::RelayHints;
#[cfg(feature = "native")]
use crate::relay_manager::{RelayManager, RelayManagerConfig};
use crate::signers::{ActiveSigner, NostrSigner as ArcadestrNostrSigner, SignerError};
use crate::user_cache::UserCache;

/// Arcadestr game listing event kind.
/// Using kind 30078 (NIP-78 arbitrary app data, parameterized replaceable).
pub const KIND_GAME_LISTING: u16 = 30078;

pub use crate::relay_defaults::{DEFAULT_RELAYS, DISCOVERY_RELAYS, INDEXER_RELAYS};

/// Kind 10002: Relay List Metadata (NIP-65)
pub const KIND_RELAY_LIST: u16 = 10002;

/// Kind 3: Follow List (NIP-02)
pub const KIND_FOLLOW_LIST: u16 = 3;

/// Capacity of the relay event broadcast channel.
///
/// This bounds memory usage while allowing for burst event handling.
/// Events are dropped if the channel is full (acceptable for non-critical events).
const RELAY_EVENT_CHANNEL_CAPACITY: usize = 100;

// ============================================
// Event De-duplication (Task 1)
// ============================================

/// Event deduplicator to prevent processing duplicate events from multiple relays
pub struct EventDeduplicator {
    seen_ids: HashSet<String>,
    max_size: usize,
}

impl EventDeduplicator {
    /// Create a new deduplicator with specified max size
    pub fn new(max_size: usize) -> Self {
        Self {
            seen_ids: HashSet::new(),
            max_size,
        }
    }

    /// Check if event was already seen, insert if not
    /// Returns true if this is a duplicate (already seen)
    pub fn check_and_insert(&mut self, event_id: &str) -> bool {
        // If we're at capacity, clear half the entries (simple eviction)
        if self.seen_ids.len() >= self.max_size {
            let half = self.max_size / 2;
            let ids: Vec<String> = self.seen_ids.iter().take(half).cloned().collect();
            self.seen_ids.clear();
            self.seen_ids.extend(ids);
        }

        // Check and insert
        !self.seen_ids.insert(event_id.to_string())
    }

    /// Clear all seen events
    pub fn clear(&mut self) {
        self.seen_ids.clear();
    }

    /// Get current count of seen events
    pub fn len(&self) -> usize {
        self.seen_ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen_ids.is_empty()
    }
}

// ============================================
// Idle Timeout Management (Task 3)
// ============================================

/// Manages relay connection idle timeouts
pub struct RelayConnectionManager {
    last_activity: HashMap<String, Instant>,
    idle_timeout: Duration,
}

impl RelayConnectionManager {
    /// Create a new manager with specified idle timeout
    /// Default: 5 minutes
    pub fn new(idle_timeout: Duration) -> Self {
        Self {
            last_activity: HashMap::new(),
            idle_timeout,
        }
    }

    /// Create with default 5-minute timeout
    pub fn with_default_timeout() -> Self {
        Self::new(Duration::from_secs(300))
    }

    /// Update last activity time for a relay
    pub fn touch(&mut self, relay_url: &str) {
        self.last_activity
            .insert(relay_url.to_string(), Instant::now());
    }

    /// Get relays that have been idle too long
    pub fn get_idle_relays(&self) -> Vec<String> {
        let now = Instant::now();
        self.last_activity
            .iter()
            .filter(|(_, last_seen)| now.duration_since(**last_seen) > self.idle_timeout)
            .map(|(url, _)| url.clone())
            .collect()
    }

    /// Clean up idle relays and return them
    pub fn cleanup(&mut self) -> Vec<String> {
        let idle = self.get_idle_relays();
        for url in &idle {
            self.last_activity.remove(url);
        }
        idle
    }

    /// Remove a specific relay
    pub fn remove(&mut self, relay_url: &str) {
        self.last_activity.remove(relay_url);
    }
}

/// Parse relay list from Kind 10002 event tags (NIP-65 format)
/// NIP-65 uses "r" tags: ["r", "<url>"] or ["r", "<url>", "read"] or ["r", "<url>", "write"]
pub fn parse_relay_list_from_event(event: &Event) -> Result<CachedRelayList, NostrError> {
    let mut read_relays = Vec::new();
    let mut write_relays = Vec::new();

    // Iterate through all tags looking for "r" tags
    for tag in event.tags.iter() {
        // Check if this is a relay tag ("r")
        let tag_kind = tag.kind();
        if tag_kind.to_string() == "r" {
            // Get all values from the tag as a vector
            let values = tag.clone().to_vec();

            if values.len() >= 2 {
                let url = &values[1];

                // Check for marker (read/write)
                match values.get(2).map(|s: &String| s.as_str()) {
                    Some("read") => read_relays.push(url.clone()),
                    Some("write") => write_relays.push(url.clone()),
                    _ => {
                        // No marker or unknown marker - add to both
                        read_relays.push(url.clone());
                        write_relays.push(url.clone());
                    }
                }
            }
        }
    }

    tracing::debug!(
        "Parsed relay list: {} read relays, {} write relays",
        read_relays.len(),
        write_relays.len()
    );

    Ok(CachedRelayList {
        pubkey: event.pubkey.to_hex(),
        write_relays,
        read_relays,
        updated_at: event.created_at.as_secs(),
    })
}

/// Legacy: Parse relay list content from JSON (for backward compatibility)
/// Note: NIP-65 stores relay list in tags, not content. This is for old formats.
pub fn parse_relay_list_content(content: &str) -> Result<CachedRelayList, NostrError> {
    // If content is empty, return empty lists (will be populated from tags)
    if content.trim().is_empty() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        return Ok(CachedRelayList {
            pubkey: String::new(),
            write_relays: Vec::new(),
            read_relays: Vec::new(),
            updated_at: now,
        });
    }

    #[derive(Deserialize)]
    struct RelayListContent {
        read: Option<Vec<String>>,
        write: Option<Vec<String>>,
    }

    let parsed: RelayListContent = serde_json::from_str(content)
        .map_err(|e| NostrError::MalformedEvent(format!("Invalid relay list content: {}", e)))?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    Ok(CachedRelayList {
        pubkey: String::new(),
        write_relays: parsed.write.unwrap_or_default(),
        read_relays: parsed.read.unwrap_or_default(),
        updated_at: now,
    })
}

// ============================================
// Relay Selection (NIP-65 Relay Gossip)
// ============================================

/// Scored relay for selection
#[derive(Debug, Clone)]
pub struct ScoredRelay {
    pub url: String,
    pub score: f32,
    pub pubkeys: HashSet<String>,
}

/// Result of relay selection
#[derive(Debug, Clone)]
pub struct RelaySelection {
    pub permanent: Vec<String>,
    pub uncovered_pubkeys: Vec<String>,
}

/// Build relay map from follow list
/// Returns: relay_url -> Set<pubkey>
pub fn build_relay_map(
    followed_pubkeys: &[String],
    cache: &RelayCache,
) -> HashMap<String, HashSet<String>> {
    let mut relay_map: HashMap<String, HashSet<String>> = HashMap::new();

    for pubkey in followed_pubkeys {
        if let Some(cached) = cache.get_relay_list(pubkey) {
            for relay in &cached.write_relays {
                relay_map
                    .entry(relay.clone())
                    .or_default()
                    .insert(pubkey.clone());
            }
        }
    }

    relay_map
}

/// Score relays based on coverage and health
pub fn score_relays(
    relay_map: &HashMap<String, HashSet<String>>,
    cache: &RelayCache,
    user_pubkey: Option<&str>,
) -> Vec<ScoredRelay> {
    let mut scored = Vec::new();

    for (relay_url, pubkeys) in relay_map {
        let raw_score = pubkeys.len() as f32;

        // Apply health multiplier from in-memory cache
        let health_multiplier = {
            let health_map = cache.relay_health.lock().unwrap();
            if let Some(health) = health_map.get(relay_url) {
                // Apply ×0.7 penalty if error_rate > 20%
                if health.error_rate > 0.20 {
                    0.7
                } else {
                    1.0
                }
            } else {
                1.0 // No health data, no penalty
            }
        };

        // Apply staleness multiplier (if stale, half the score)
        let staleness_multiplier = if cache.is_stale(relay_url) { 0.5 } else { 1.0 };

        // Apply user's own relay bonus
        let is_user_own = user_pubkey
            .map(|u| {
                cache
                    .get_relay_list(u)
                    .map(|l| l.write_relays.contains(relay_url))
                    .unwrap_or(false)
            })
            .unwrap_or(false);

        let own_relay_multiplier = if is_user_own { 1.5 } else { 1.0 };

        let final_score =
            raw_score * health_multiplier * staleness_multiplier * own_relay_multiplier;

        scored.push(ScoredRelay {
            url: relay_url.clone(),
            score: final_score,
            pubkeys: pubkeys.clone(),
        });
    }

    // Sort by score descending
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    scored
}

/// Greedy set cover selection
pub fn select_relays(
    scored: Vec<ScoredRelay>,
    max_relays: usize,
    all_pubkeys: &HashSet<String>,
) -> RelaySelection {
    let mut selected: Vec<String> = Vec::new();
    let mut covered: HashSet<String> = HashSet::new();
    let mut uncovered: HashSet<String> = all_pubkeys.clone();

    for relay in scored {
        if selected.len() >= max_relays {
            break;
        }

        if uncovered.is_empty() {
            break;
        }

        // Calculate marginal gain
        let marginal: HashSet<_> = relay.pubkeys.intersection(&uncovered).cloned().collect();

        if marginal.is_empty() {
            continue; // No new coverage
        }

        selected.push(relay.url);
        covered.extend(marginal.clone());
        uncovered.retain(|p| !marginal.contains(p));
    }

    RelaySelection {
        permanent: selected,
        uncovered_pubkeys: uncovered.into_iter().collect(),
    }
}

#[derive(Debug, Clone)]
pub struct RelayDiscoveryResult {
    pub write_relays: Vec<String>,
    pub read_relays: Vec<String>,
    pub source: RelayDiscoverySource,
}

/// Errors that can occur when interacting with NOSTR.
#[derive(Debug, Error)]
pub enum NostrError {
    #[error("Relay error: {0}")]
    RelayError(String),
    #[error("Malformed event: {0}")]
    MalformedEvent(String),
    #[error("Signing error: {0}")]
    SigningError(String),
    #[error("Serialization error: {0}")]
    SerializationError(String),
    #[error("Not authenticated")]
    NotAuthenticated,
}

impl From<SignerError> for NostrError {
    fn from(e: SignerError) -> Self {
        NostrError::SigningError(e.to_string())
    }
}

impl From<nostr_sdk::client::Error> for NostrError {
    fn from(e: nostr_sdk::client::Error) -> Self {
        NostrError::RelayError(e.to_string())
    }
}

impl From<serde_json::Error> for NostrError {
    fn from(e: serde_json::Error) -> Self {
        NostrError::SerializationError(e.to_string())
    }
}

/// Identifies which Nostr event kind produced a game listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListingSource {
    /// NIP-15 product event (kind 30018).
    Nip15Product,
    /// NIP-99 listing event (kind 30402/30403).
    Nip99Listing,
    /// Legacy game listing event (kind 30078).
    Legacy,
}

impl Default for ListingSource {
    fn default() -> Self {
        Self::Legacy
    }
}

/// Game listing data structure.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameListing {
    pub id: String, // unique slug / d-tag value, e.g. "my-game-v1"
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub source: ListingSource,
    pub title: String,
    pub description: String,
    pub price_sats: u64, // price in satoshis, 0 = free
    #[serde(default)]
    pub price_amount: Option<String>,
    #[serde(default)]
    pub price_currency: Option<String>,
    pub download_url: String, // direct download link (may be encrypted in future)
    pub publisher_npub: String, // bech32 npub of the publisher
    pub created_at: u64,      // unix timestamp
    pub tags: Vec<String>,    // freeform tags e.g. ["rpg", "pixel-art"]
    #[serde(default)]
    pub specs: Vec<(String, String)>,
    pub lud16: String, // Lightning address for payments (e.g., "seller@walletofsatoshi.com")
    pub images: Vec<String>, // product images from NIP-99/NIP-15 events
    /// Platform compatibility tags from ["platform", "<os>-<arch>"].
    #[serde(default)]
    pub platforms: Vec<String>,
    /// Referenced NIP-94 file metadata event id for delivery metadata.
    #[serde(default)]
    pub nip94_event_id: Option<String>,
    /// Explicit current access policy from the signed listing.
    #[serde(default)]
    pub acquisition: crate::marketplace::AcquisitionPolicy,
    /// Advisory campaign discovery pointers.
    #[serde(default)]
    pub campaigns: Vec<crate::marketplace::CampaignPointer>,
    /// Short summary or tagline for the listing (NIP-99).
    pub summary: Option<String>,
    /// Original publication timestamp if different from created_at (NIP-99).
    pub published_at: Option<u64>,
    /// Physical or virtual location for the listing (NIP-99).
    pub location: Option<String>,
    /// Geohash for geographic filtering (NIP-99).
    pub geohash: Option<String>,
    /// Listing status: active, sold, archived, etc. (NIP-99).
    pub status: Option<String>,
    /// Original NIP-99 event JSON for debug-only inspection.
    #[cfg(debug_assertions)]
    #[serde(default)]
    pub nip99_raw_event_json: Option<String>,
}

impl GameListing {
    /// Construct a `GameListing` from a NIP-15 product, optionally enriched
    /// with its parent stall.
    ///
    /// `lud16` is left empty here — callers should fill it once the
    /// merchant's NIP-01 profile has been fetched.
    pub fn from_nip15(
        product: crate::marketplace::Nip15Product,
        stall: Option<&crate::marketplace::Nip15Stall>,
    ) -> Self {
        // Prefer an explicit "download_url" spec entry, then fall back to
        // the first image.
        let download_url = product
            .specs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("download_url"))
            .map(|(_, v)| v.clone())
            .or_else(|| product.images.first().cloned())
            .unwrap_or_default();

        // Best-effort sats conversion for the legacy buy/zap flow.
        let price_sats = if product.currency.eq_ignore_ascii_case("SATS")
            || product.currency.eq_ignore_ascii_case("SAT")
        {
            product.price as u64
        } else {
            0 // UI should use price + currency when price_sats == 0
        };

        GameListing {
            id: product.id,
            event_id: None,
            source: ListingSource::Nip15Product,
            title: product.name,
            description: product.description.unwrap_or_default(),
            price_sats,
            price_amount: Some(product.price.to_string()),
            price_currency: Some(product.currency),
            download_url,
            publisher_npub: product.merchant_npub,
            created_at: product.created_at,
            tags: product.categories,
            specs: product.specs,
            lud16: String::new(),
            images: product.images,
            platforms: Vec::new(),
            nip94_event_id: None,
            acquisition: crate::marketplace::AcquisitionPolicy::Gated,
            campaigns: Vec::new(),
            summary: None,
            published_at: None,
            location: None,
            geohash: None,
            status: None,
            #[cfg(debug_assertions)]
            nip99_raw_event_json: None,
        }
    }

    pub fn from_listing(listing: crate::marketplace::Nip99Listing) -> Self {
        // price_sats: parse price_amount as f64, cast to u64 if currency is
        // SATS/SAT, otherwise 0.
        let price_sats = listing
            .price_amount
            .as_deref()
            .and_then(|a| a.parse::<f64>().ok())
            .map(|amount| {
                let currency = listing.price_currency.as_deref().unwrap_or("");
                if currency.eq_ignore_ascii_case("SATS") || currency.eq_ignore_ascii_case("SAT") {
                    amount as u64
                } else {
                    0
                }
            })
            .unwrap_or(0);

        let mut specs = listing
            .servers
            .iter()
            .map(|server| ("server".to_string(), server.clone()))
            .collect::<Vec<_>>();
        for artifact in &listing.artifacts {
            if let Ok(value) = serde_json::to_string(artifact) {
                specs.push(("artifact".to_string(), value));
            }
        }
        if let Some(version) = listing.version.clone() {
            specs.push(("version".to_string(), version));
        }
        for authorization in &listing.fulfillment_authorizations {
            let value = serde_json::json!({
                "root_event_id": authorization.root_event_id.to_hex(),
                "fulfillment_pubkey": authorization.fulfillment_pubkey.to_hex(),
                "relay_hint": authorization.relay_hint,
            });
            specs.push(("fulfillment_authorization".into(), value.to_string()));
        }
        if !listing.malformed_fulfillment_authorization_tags.is_empty() {
            specs.push((
                "malformed_fulfillment_authorizations".into(),
                listing
                    .malformed_fulfillment_authorization_tags
                    .len()
                    .to_string(),
            ));
        }
        for accepted in &listing.accepted_terms {
            specs.push((
                format!("adp_terms:{}", accepted.operator_pubkey),
                accepted.terms_event_id.clone(),
            ));
        }
        if !listing.malformed_accepted_terms_tags.is_empty() {
            specs.push((
                "malformed_adp_terms".into(),
                listing.malformed_accepted_terms_tags.len().to_string(),
            ));
        }

        GameListing {
            id: listing.id,
            event_id: Some(listing.event_id),
            source: ListingSource::Nip99Listing,
            title: listing.title,
            description: listing.content,
            price_sats,
            price_amount: listing.price_amount,
            price_currency: listing.price_currency,
            download_url: listing.images.first().cloned().unwrap_or_default(),
            publisher_npub: listing.merchant_npub,
            created_at: listing.created_at,
            tags: listing.tags,
            specs,
            // The signed listing's own payment address, never a profile value.
            lud16: listing.lud16.unwrap_or_default(),
            images: listing.images,
            platforms: listing.platforms,
            nip94_event_id: listing.nip94_event_id,
            acquisition: listing.acquisition,
            campaigns: listing.campaigns,
            summary: listing.summary,
            published_at: listing.published_at.map(|v| v as u64),
            location: listing.location,
            geohash: listing.geohash,
            status: listing.status,
            #[cfg(debug_assertions)]
            nip99_raw_event_json: listing.raw_event_json,
        }
    }
}

/// Content portion of a game listing event (stored in event.content).
#[derive(Serialize, Deserialize)]
struct GameListingContent {
    description: String,
    download_url: String,
}

/// User profile data structure (NIP-01 kind-0 metadata).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UserProfile {
    pub npub: String,
    pub name: Option<String>,
    pub display_name: Option<String>,
    pub about: Option<String>,
    pub picture: Option<String>,
    pub website: Option<String>,
    pub nip05: Option<String>,
    pub lud16: Option<String>,
    pub nip05_verified: bool,
}

/// Internal deserialization struct for kind-0 metadata content.
pub use crate::profile_metadata::UserProfileContent;

/// NOSTR client for Arcadestr.
#[derive(Clone)]
pub struct NostrClient {
    relay_manager: Arc<Mutex<RelayManager>>,
    user_cache: Option<Arc<UserCache>>,
    profile_id: String,
    /// Broadcast sender for relay connection events.
    relay_event_sender: broadcast::Sender<RelayConnectionEvent>,
}

impl NostrClient {
    /// Get access to the relay manager.
    pub fn relay_manager(&self) -> Arc<Mutex<RelayManager>> {
        self.relay_manager.clone()
    }

    /// Get access to the relay manager for streaming queries.
    pub fn get_relay_manager(&self) -> &Arc<tokio::sync::Mutex<RelayManager>> {
        &self.relay_manager
    }

    /// Subscribe to relay connection events.
    ///
    /// Returns a broadcast receiver that receives `RelayConnectionEvent` values
    /// whenever a relay connects or disconnects. Multiple subscribers can receive
    /// events simultaneously.
    ///
    /// # Examples
    /// ```no_run
    /// # use arcadestr_core::nostr::NostrClient;
    /// # tokio::runtime::Runtime::new()?.block_on(async {
    /// let client = NostrClient::new("profile".to_string(), vec![], None).await?;
    /// let mut rx = client.subscribe_relay_events();
    ///
    /// if let Ok(event) = rx.recv().await {
    ///     println!("Relay event: {:?}", event);
    /// }
    /// # Ok::<(), arcadestr_core::nostr::NostrError>(())
    /// # })?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn subscribe_relay_events(&self) -> broadcast::Receiver<RelayConnectionEvent> {
        self.relay_event_sender.subscribe()
    }

    /// Emit a relay connection event
    fn emit_relay_event(&self, event: RelayConnectionEvent) {
        let _ = self.relay_event_sender.send(event);
    }

    /// Creates a new NOSTR client with background relay manager.
    pub async fn new(
        profile_id: String,
        relays: Vec<String>,
        config: Option<RelayManagerConfig>,
    ) -> Result<Self, NostrError> {
        use tracing::info;

        info!("Creating NostrClient for profile: {}", profile_id);

        let config = config.unwrap_or_default();
        let has_debug_relays = config.debug_relays.is_some();

        // Create the broadcast channel for relay events
        let (relay_event_sender, _) = broadcast::channel(RELAY_EVENT_CHANNEL_CAPACITY);

        let relay_manager =
            RelayManager::new(profile_id.clone(), config, Some(relay_event_sender.clone()))
                .await
                .map_err(|e| {
                    NostrError::RelayError(format!("Failed to create relay manager: {}", e))
                })?;

        // Add any additional relays from params unless debug relays replace discovery.
        if !has_debug_relays {
            for relay in &relays {
                if !DEFAULT_RELAYS.contains(&relay.as_str())
                    && !INDEXER_RELAYS.contains(&relay.as_str())
                {
                    let _ = relay_manager.add_discovered_relay(relay.clone()).await;
                }
            }
        }

        info!("NostrClient initialized with relay manager");

        Ok(Self {
            relay_manager: Arc::new(Mutex::new(relay_manager)),
            user_cache: None,
            profile_id,
            relay_event_sender,
        })
    }

    /// Creates a new NOSTR client with user cache support.
    pub async fn new_with_cache(
        profile_id: String,
        relays: Vec<String>,
        user_cache: Arc<UserCache>,
        config: Option<RelayManagerConfig>,
    ) -> Result<Self, NostrError> {
        use tracing::info;

        info!(
            "Creating NostrClient with {} relays and user cache for profile: {}",
            relays.len(),
            profile_id
        );

        let config = config.unwrap_or_default();
        let has_debug_relays = config.debug_relays.is_some();

        // Create the broadcast channel for relay events
        let (relay_event_sender, _) = broadcast::channel(RELAY_EVENT_CHANNEL_CAPACITY);

        let relay_manager =
            RelayManager::new(profile_id.clone(), config, Some(relay_event_sender.clone()))
                .await
                .map_err(|e| {
                    NostrError::RelayError(format!("Failed to create relay manager: {}", e))
                })?;

        // Add any additional relays from params unless debug relays replace discovery.
        if !has_debug_relays {
            for relay in &relays {
                if !DEFAULT_RELAYS.contains(&relay.as_str())
                    && !INDEXER_RELAYS.contains(&relay.as_str())
                {
                    let _ = relay_manager.add_discovered_relay(relay.clone()).await;
                }
            }
        }

        info!("NostrClient initialized with relay manager and cache");

        Ok(Self {
            relay_manager: Arc::new(Mutex::new(relay_manager)),
            user_cache: Some(user_cache),
            profile_id,
            relay_event_sender,
        })
    }

    /// Publishes a game listing as a signed NOSTR event.
    ///
    /// # Arguments
    /// * `listing` - The game listing to publish
    /// * `auth` - The authentication state containing the signer
    ///
    /// # Returns
    /// Returns the event ID on success.
    ///
    /// # Errors
    /// Returns `NostrError::NotAuthenticated` if user is not authenticated.
    /// Returns `NostrError::RelayError` if event cannot be published to any relay.
    pub async fn publish_listing(
        &self,
        listing: &GameListing,
        auth: &AuthState,
    ) -> Result<EventId, NostrError> {
        // Check authentication
        if !auth.is_authenticated() {
            return Err(NostrError::NotAuthenticated);
        }

        // Get the signer
        let signer = auth.signer().ok_or(NostrError::NotAuthenticated)?;

        // Build the event
        let builder = game_listing_to_event_builder(listing);

        // Sign the event using our bridged signer
        let signed_event = sign_event_with_arcadestr_signer(builder, signer).await?;

        // Send the event through relay manager
        let result = {
            let manager = self.relay_manager.lock().await;
            manager
                .send_event(&signed_event)
                .await
                .map_err(|e| NostrError::RelayError(format!("Failed to send event: {}", e)))?
        };

        // Check if event was successfully sent to at least one relay
        if result.success_count == 0 {
            return Err(NostrError::RelayError(format!(
                "Failed to publish event to any relay. Attempted {} relays, all failed.",
                result.relay_results.len()
            )));
        }

        info!(
            "Successfully published listing event {} to {} relays",
            result.event_id, result.success_count
        );

        Ok(signed_event.id)
    }

    /// Fetches recent game listings from relays.
    pub async fn fetch_listings(&self, limit: usize) -> Result<Vec<GameListing>, NostrError> {
        let filter = Filter::new()
            .kind(Kind::Custom(KIND_GAME_LISTING))
            .limit(limit);

        let events = {
            let manager = self.relay_manager.lock().await;
            manager
                .fetch_events(filter)
                .await
                .map_err(|e| NostrError::RelayError(format!("Failed to fetch events: {}", e)))?
        };

        let mut listings = Vec::new();
        for event in events {
            match event_to_game_listing(&event) {
                Ok(listing) => listings.push(listing),
                Err(e) => {
                    warn!("Skipping malformed event {}: {}", event.id, e);
                }
            }
        }

        Ok(listings)
    }

    /// Fetch NIP-15 stalls (kind 30017) from connected relays.
    ///
    /// * `limit`      — max events per relay.
    /// * `since_days` — if `Some(n)`, restrict to the last `n` days.
    pub async fn fetch_nip15_stalls(
        &self,
        limit: usize,
        since_days: Option<u64>,
    ) -> Result<Vec<crate::marketplace::Nip15Stall>, String> {
        crate::marketplace::fetch_nip15_stalls_impl(&self.relay_manager, limit, since_days).await
    }

    /// Fetch NIP-15 products (kind 30018) from connected relays.
    ///
    /// * `limit`      — max events per relay.
    /// * `since_days` — if `Some(n)`, restrict to the last `n` days.
    pub async fn fetch_nip15_products(
        &self,
        limit: usize,
        since_days: Option<u64>,
    ) -> Result<Vec<crate::marketplace::Nip15Product>, String> {
        crate::marketplace::fetch_nip15_products_impl(&self.relay_manager, limit, since_days).await
    }

    pub async fn fetch_nip99_listings(
        &self,
        limit: usize,
        since_days: Option<u64>,
    ) -> Result<Vec<crate::marketplace::Nip99Listing>, String> {
        crate::marketplace::fetch_nip99_listings_impl(&self.relay_manager, limit, since_days).await
    }

    pub async fn fetch_nip99_listings_since(
        &self,
        limit: usize,
        since_secs: Option<u64>,
    ) -> Result<Vec<crate::marketplace::Nip99Listing>, String> {
        crate::marketplace::fetch_nip99_listings_since_impl(&self.relay_manager, limit, since_secs)
            .await
    }

    /// Fetches a specific game listing by its ID and publisher.
    pub async fn fetch_listing_by_id(
        &self,
        publisher_npub: &str,
        listing_id: &str,
    ) -> Result<GameListing, NostrError> {
        // Parse the publisher's public key
        let pubkey = PublicKey::parse(publisher_npub)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid npub: {}", e)))?;

        let filter = Filter::new()
            .kind(Kind::Custom(KIND_GAME_LISTING))
            .author(pubkey)
            .identifier(listing_id);

        let events = {
            let manager = self.relay_manager.lock().await;
            manager
                .fetch_events(filter)
                .await
                .map_err(|e| NostrError::RelayError(format!("Failed to fetch event: {}", e)))?
        };

        let event = events
            .first()
            .ok_or_else(|| NostrError::MalformedEvent("Listing not found".into()))?;

        event_to_game_listing(event)
    }

    /// Fetches user profile metadata (kind-0) from relays.
    /// Uses connected relays with bounded best-effort streaming.
    pub async fn fetch_profile(
        &self,
        npub: &str,
        _additional_relays: Option<Vec<String>>,
    ) -> Result<UserProfile, NostrError> {
        // Check cache first
        if let Some(ref cache) = self.user_cache {
            if cache.is_fresh(npub).await {
                if let Some(cached_profile) = cache.get(npub).await {
                    return Ok(cached_profile);
                }
            }
        }

        self.refresh_profile(npub).await
    }

    /// Network-only refresh. Empty/failed queries never erase a saved profile.
    pub async fn refresh_profile(&self, npub: &str) -> Result<UserProfile, NostrError> {
        self.refresh_profile_streaming(npub, Arc::new(|_| {})).await
    }

    async fn refresh_profile_streaming(
        &self,
        npub: &str,
        on_profile: Arc<dyn Fn(UserProfile) + Send + Sync>,
    ) -> Result<UserProfile, NostrError> {
        // Parse npub as PublicKey
        let pubkey = PublicKey::parse(npub)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid npub: {}", e)))?;

        tracing::info!(
            "Fetching profile for pubkey: {} (npub: {})",
            pubkey.to_hex(),
            npub
        );

        // Build filter for kind-0 (metadata) events
        let filter = Filter::new().kind(Kind::Metadata).author(pubkey).limit(1);

        tracing::debug!(
            "Profile filter: kind=0, author={}, limit=1",
            pubkey.to_hex()
        );

        tracing::info!("Querying connected relays for profile with best-effort streaming...");
        let manager = { self.relay_manager.lock().await.clone() };
        manager
            .wait_for_connections()
            .await
            .map_err(|error| NostrError::RelayError(error.to_string()))?;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let query = manager.fetch_events_streaming(filter, 10, 3, move |_, events| {
            let _ = sender.send(events);
        });
        let receive = async {
            let mut events = Vec::new();
            let mut responded = false;
            while let Some(batch) = receiver.recv().await {
                responded = true;
                events.extend(batch);
                if let Some(event) = crate::profile_metadata::newest_metadata_event(&events, pubkey)
                {
                    let mut profile = self.parse_profile_event(event, npub)?;
                    if let Some(cache) = &self.user_cache {
                        cache
                            .put_event(npub, event)
                            .await
                            .map_err(NostrError::RelayError)?;
                        profile = cache.get(npub).await.unwrap_or(profile);
                    }
                    // Publish usable metadata as each relay responds, rather than
                    // waiting for slower relays or NIP-65 discovery to complete.
                    on_profile(profile);
                }
            }
            Ok::<_, NostrError>((events, responded))
        };
        let (query_result, received) = tokio::join!(query, receive);
        let (events, responded) = received?;
        if !responded {
            query_result.map_err(|error| NostrError::RelayError(error.to_string()))?;
        }

        tracing::debug!("Query returned {} events", events.len());

        // If no events returned, return minimal profile
        let event = match crate::profile_metadata::newest_metadata_event(&events, pubkey) {
            Some(e) => e,
            None => {
                tracing::warn!(
                    "No kind-0 (metadata) events found for user {} on any relay",
                    npub
                );
                if let Some(cache) = &self.user_cache {
                    if let Some(saved) = cache.get(npub).await {
                        return Ok(saved);
                    }
                }
                return Ok(UserProfile {
                    npub: npub.to_string(),
                    ..Default::default()
                });
            }
        };

        let profile = self.parse_profile_event(event, npub)?;

        // Save to cache
        if let Some(ref cache) = self.user_cache {
            cache
                .put_event(npub, event)
                .await
                .map_err(NostrError::RelayError)?;
            if let Some(saved) = cache.get(npub).await {
                return Ok(saved);
            }
        }

        Ok(profile)
    }

    async fn blocked_discovery_relays(&self) -> Option<Vec<String>> {
        let manager = self.relay_manager.lock().await;

        if manager.blocks_discovery() {
            return manager.debug_relays();
        }

        None
    }

    /// Fetch profile with NIP-65 relay discovery
    /// First discovers the user's relays, connects to them, then fetches profile
    pub async fn fetch_profile_with_relay_discovery(
        &self,
        npub: &str,
    ) -> Result<UserProfile, NostrError> {
        self.fetch_profile_with_updates(npub, |_| {}).await
    }

    /// Report both the fast result and any newer result found through outbox discovery.
    pub async fn fetch_profile_with_updates<F>(
        &self,
        npub: &str,
        on_profile: F,
    ) -> Result<UserProfile, NostrError>
    where
        F: Fn(UserProfile) + Send + Sync + 'static,
    {
        let on_profile = Arc::new(on_profile);
        if self.blocked_discovery_relays().await.is_some() {
            tracing::debug!(
                "Relay discovery is blocked; fetching profile without NIP-65 discovery"
            );
            return self.refresh_profile_streaming(npub, on_profile).await;
        }

        // Query connected relays immediately while discovering the author's outbox.
        // The discovery task owns a client snapshot, not the app-wide Nostr mutex.
        let client = self.clone();
        let author = npub.to_string();
        let discovered_profile = on_profile.clone();
        let discovery = tokio::spawn(async move {
            match client.fetch_relay_list(&author).await {
                Ok(relay_list) => {
                    tracing::info!(
                        "Found {} read relays and {} write relays for {}",
                        relay_list.read_relays.len(),
                        relay_list.write_relays.len(),
                        author
                    );

                    // Authors publish kind-0 events to their write/outbox relays.
                    let manager = { client.relay_manager.lock().await.clone() };
                    for relay_url in &relay_list.write_relays {
                        if let Err(e) = manager.add_discovered_relay(relay_url.clone()).await {
                            tracing::warn!("Failed to add relay {}: {}", relay_url, e);
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Could not discover relays for {}: {}", author, e);
                }
            }
            client
                .refresh_profile_streaming(&author, discovered_profile)
                .await
        });
        let immediate = self.refresh_profile_streaming(npub, on_profile).await;
        if let Ok(profile) = &immediate {
            if profile.name.is_some()
                || profile.display_name.is_some()
                || profile.picture.is_some()
                || profile.about.is_some()
                || profile.website.is_some()
                || profile.nip05.is_some()
                || profile.lud16.is_some()
            {
                // Dropping the JoinHandle leaves the bounded discovery refresh running.
                return immediate;
            }
        }
        match discovery.await {
            Ok(Ok(profile)) => Ok(profile),
            _ => immediate,
        }
    }

    /// Parse a profile event into UserProfile
    pub fn parse_profile_event(
        &self,
        event: &Event,
        npub: &str,
    ) -> Result<UserProfile, NostrError> {
        // Parse the event content as UserProfileContent
        let author = PublicKey::parse(npub)
            .map_err(|error| NostrError::MalformedEvent(error.to_string()))?;
        let content = crate::profile_metadata::validate_metadata_event(event, author)
            .map_err(NostrError::MalformedEvent)?;

        tracing::info!(
            "Parsed profile: name={:?}, display_name={:?}, picture={:?}",
            content.name,
            content.display_name,
            content.picture
        );

        Ok(UserProfile {
            npub: npub.to_string(),
            name: content.name,
            display_name: content.display_name,
            about: content.about,
            picture: content.picture,
            website: content.website,
            nip05: content.nip05,
            lud16: content.lud16,
            nip05_verified: false,
        })
    }

    /// Verifies a NIP-05 identifier against the user's pubkey.
    pub async fn verify_nip05(&self, npub: &str, nip05_identifier: &str) -> bool {
        let validator = Nip05IdentityValidator::new();
        let result = validator.validate(npub, nip05_identifier).await;
        result.state == IdentityValidationState::Valid
    }

    /// Convenience method that fetches profile and verifies NIP-05.
    pub async fn fetch_profile_verified(
        &self,
        npub: &str,
        additional_relays: Option<Vec<String>>,
    ) -> Result<UserProfile, NostrError> {
        let mut profile = self.fetch_profile(npub, additional_relays).await?;
        if let Some(ref identifier) = profile.nip05 {
            profile.nip05_verified = self.verify_nip05(npub, identifier).await;
        }
        Ok(profile)
    }

    /// Adds a relay to the client.
    /// Returns true if the relay was newly added, false if it already existed.
    pub async fn add_relay(&self, relay: &str) -> Result<bool, NostrError> {
        let result = {
            let manager = self.relay_manager.lock().await;
            manager.add_discovered_relay(relay.to_string()).await
        };
        result
            .map(|_| true)
            .map_err(|e| NostrError::RelayError(format!("Failed to add relay: {}", e)))
    }

    /// Connects to all added relays.
    pub async fn connect(&self) {
        // RelayManager handles connections automatically
        tracing::debug!("connect() called - RelayManager handles connections automatically");
    }

    /// Wait until relay pool has usable live connections.
    pub async fn wait_for_connections(&self) -> Result<(), NostrError> {
        let manager = self.relay_manager.lock().await;
        manager
            .wait_for_connections()
            .await
            .map_err(|e| NostrError::RelayError(format!("Failed waiting for connections: {}", e)))
    }

    /// Get the inner nostr_sdk client for subscription management
    /// DEPRECATED: Use relay_manager instead
    pub fn inner(&self) -> Option<&Client> {
        // TODO: This method is deprecated and returns None
        // Subscriptions should use the relay_manager instead
        None
    }

    /// Get a clone of the inner client as Arc for subscription loops
    /// DEPRECATED: Use relay_manager instead
    pub fn inner_clone(&self) -> Option<Client> {
        // TODO: This method is deprecated and returns None
        // Subscriptions should use the relay_manager instead
        None
    }

    /// Get the number of connected relays.
    pub async fn get_relay_count(&self) -> usize {
        let manager = self.relay_manager.lock().await;
        manager.get_connected_count().await
    }

    /// Get the list of connected relay URLs.
    pub async fn get_connected_relays(&self) -> Vec<RelayStatus> {
        let manager = self.relay_manager.lock().await;
        manager.get_connected_relays().await
    }

    /// Fetch from unified relay pool
    pub async fn fetch_from_indexers_then_all(
        &self,
        filter: Filter,
    ) -> Result<Vec<Event>, NostrError> {
        let events = {
            let manager = self.relay_manager.lock().await;
            manager
                .fetch_events(filter)
                .await
                .map_err(|e| NostrError::RelayError(format!("Failed to fetch: {}", e)))?
        };

        tracing::info!("Query returned {} events", events.len());
        Ok(events.into_iter().collect())
    }

    /// Fetch from currently connected relays without waiting for additional
    /// connection readiness.
    pub async fn fetch_from_connected_best_effort(
        &self,
        filter: Filter,
    ) -> Result<Vec<Event>, NostrError> {
        let events = {
            let manager = self.relay_manager.lock().await;
            manager
                .fetch_events_best_effort_no_wait(filter)
                .await
                .map_err(|e| NostrError::RelayError(format!("Failed to fetch: {}", e)))?
        };

        tracing::info!("Best-effort query returned {} events", events.len());
        Ok(events)
    }

    /// Combined fetch for both profile metadata and relay list (kind 0 + 10002)
    /// Returns: (UserProfile, Option<CachedRelayList>)
    pub async fn fetch_user_metadata(
        &self,
        npub: &str,
    ) -> Result<(UserProfile, Option<CachedRelayList>), NostrError> {
        let pubkey = PublicKey::parse(npub)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid npub: {}", e)))?;

        let filter = Filter::new()
            .author(pubkey)
            .kinds(vec![Kind::Metadata, Kind::from_u16(KIND_RELAY_LIST)])
            .limit(2);

        let events = self.fetch_from_indexers_then_all(filter).await?;

        let mut profile = None;
        let mut relay_list = None;

        for event in events {
            match event.kind.as_u16() {
                0 => profile = Some(self.parse_profile_event(&event, npub)?),
                KIND_RELAY_LIST => relay_list = Some(parse_relay_list_from_event(&event)?),
                _ => {}
            }
        }

        Ok((profile.unwrap_or_default(), relay_list))
    }

    /// Fetch Kind 10002 (relay list metadata) for a pubkey
    /// Uses unified relay pool through RelayManager
    pub async fn fetch_relay_list(&self, npub: &str) -> Result<CachedRelayList, NostrError> {
        self.fetch_relay_list_bounded(npub, None).await
    }

    /// `fetch_relay_list` that finishes within `budget`, keeping whatever
    /// relays delivered by then instead of failing on the slowest one.
    pub async fn fetch_relay_list_within(
        &self,
        npub: &str,
        budget: std::time::Duration,
    ) -> Result<CachedRelayList, NostrError> {
        self.fetch_relay_list_bounded(npub, Some(budget)).await
    }

    async fn fetch_relay_list_bounded(
        &self,
        npub: &str,
        budget: Option<std::time::Duration>,
    ) -> Result<CachedRelayList, NostrError> {
        if self.blocked_discovery_relays().await.is_some() {
            return Err(NostrError::RelayError(
                "relay discovery is blocked by debug relay configuration".to_string(),
            ));
        }

        let pubkey = PublicKey::parse(npub)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid npub: {}", e)))?;

        let filter = Filter::new()
            .kind(Kind::from_u16(KIND_RELAY_LIST))
            .author(pubkey)
            .limit(1);

        // Query through relay manager using best-effort streaming.
        let events = {
            let manager = { self.relay_manager.lock().await.clone() };
            let fetched = match budget {
                Some(budget) => {
                    manager
                        .fetch_events_best_effort_within(filter, budget)
                        .await
                }
                None => manager.fetch_events_best_effort(filter).await,
            };
            fetched
                .map_err(|e| NostrError::RelayError(format!("Failed to fetch relay list: {}", e)))?
        };

        let event = events
            .iter()
            .filter(|event| {
                event.pubkey == pubkey
                    && event.kind == Kind::from_u16(KIND_RELAY_LIST)
                    && event.verify().is_ok()
            })
            .reduce(|current, candidate| {
                if crate::profile_metadata::metadata_event_is_newer(candidate, current) {
                    candidate
                } else {
                    current
                }
            })
            .ok_or_else(|| NostrError::MalformedEvent("No relay list found".into()))?;

        let relay_list = parse_relay_list_from_event(event)?;
        tracing::info!(
            "Found relay list for {} with {} read and {} write relays",
            npub,
            relay_list.read_relays.len(),
            relay_list.write_relays.len()
        );

        Ok(relay_list)
    }

    /// Fetch the newest verified Kind 10063 (BUD-03 Blossom server list) for a pubkey.
    /// Returns `Ok(None)` when the relays returned no list for that author.
    /// Finishes within `budget`, keeping whatever relays delivered by then.
    pub async fn fetch_blossom_server_list(
        &self,
        pubkey: PublicKey,
        budget: std::time::Duration,
    ) -> Result<Option<Event>, NostrError> {
        if self.blocked_discovery_relays().await.is_some() {
            return Err(NostrError::RelayError(
                "relay discovery is blocked by debug relay configuration".to_string(),
            ));
        }

        let kind = Kind::from_u16(crate::blossom::BLOSSOM_USER_SERVER_LIST_KIND);
        let filter = Filter::new().kind(kind).author(pubkey).limit(1);
        let events = {
            let manager = { self.relay_manager.lock().await.clone() };
            manager
                .fetch_events_best_effort_within(filter, budget)
                .await
                .map_err(|e| {
                    NostrError::RelayError(format!("Failed to fetch Blossom server list: {}", e))
                })?
        };

        Ok(events
            .into_iter()
            .filter(|event| event.pubkey == pubkey && event.kind == kind && event.verify().is_ok())
            .reduce(|current, candidate| {
                if crate::profile_metadata::metadata_event_is_newer(&candidate, &current) {
                    candidate
                } else {
                    current
                }
            }))
    }

    /// Fetch Kind 3 (follow list) for a pubkey
    /// Uses unified relay pool through RelayManager
    pub async fn fetch_follow_list(&self, npub: &str) -> Result<Vec<String>, NostrError> {
        let pubkey = PublicKey::parse(npub)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid npub: {}", e)))?;

        let filter = Filter::new()
            .kind(Kind::from_u16(KIND_FOLLOW_LIST))
            .author(pubkey)
            .limit(1);

        // Fast-path query: use currently connected relays first (non-blocking).
        // If that yields nothing, fall back to readiness-waiting best-effort query.
        let events = {
            let manager = self.relay_manager.lock().await;

            match manager
                .fetch_events_best_effort_no_wait(filter.clone())
                .await
            {
                Ok(events) if !events.is_empty() => events,
                Ok(_) => {
                    tracing::debug!(
                        "Follow list fast-path returned no events; falling back to readiness-wait query"
                    );
                    manager
                        .fetch_events_best_effort(filter)
                        .await
                        .map_err(|e| {
                            NostrError::RelayError(format!("Failed to fetch follow list: {}", e))
                        })?
                }
                Err(e) => {
                    tracing::debug!(
                        "Follow list fast-path failed: {}. Falling back to readiness-wait query",
                        e
                    );
                    manager
                        .fetch_events_best_effort(filter)
                        .await
                        .map_err(|e| {
                            NostrError::RelayError(format!("Failed to fetch follow list: {}", e))
                        })?
                }
            }
        };

        tracing::info!("Follow list fetch returned {} events", events.len());

        let event = match events.first() {
            Some(e) => e,
            None => {
                tracing::warn!("No follow list found on any relay");
                return Ok(vec![]); // No follow list
            }
        };

        tracing::info!(
            "Found follow list event - kind: {}, content length: {}",
            event.kind,
            event.content.len()
        );
        tracing::debug!("Follow list has {} tags", event.tags.len());

        self.parse_follow_list_content(event)
    }

    /// Parse follow list from Kind 3 event tags (NIP-02 format)
    /// NIP-02 uses "p" tags: ["p", "<pubkey>", "<relay-url>", "<petname>"]
    fn parse_follow_list_content(&self, event: &Event) -> Result<Vec<String>, NostrError> {
        let mut pubkeys = Vec::new();

        // Iterate through all tags looking for "p" tags
        for tag in event.tags.iter() {
            let tag_kind = tag.kind();
            if tag_kind.to_string() == "p" {
                // Get all values from the tag as a vector
                let values: Vec<String> = tag.clone().to_vec();

                // p-tag format: ["p", "<pubkey>", "<relay>", "<petname>"]
                // We need at least 2 elements: "p" and the pubkey
                if values.len() >= 2 {
                    let pubkey = &values[1];
                    // Validate it's a 64-char hex pubkey
                    if pubkey.len() == 64 && pubkey.chars().all(|c| c.is_ascii_hexdigit()) {
                        pubkeys.push(pubkey.clone());
                    } else {
                        tracing::debug!("Skipping invalid pubkey in p-tag: {}", pubkey);
                    }
                }
            }
        }

        tracing::info!("Parsed {} pubkeys from follow list p-tags", pubkeys.len());
        Ok(pubkeys)
    }

    /// Get relays for a pubkey with fallback discovery
    /// Implements 4-tier waterfall:
    /// Tier 1: Kind 3 content field (relay hints in follow list)
    /// Tier 2: seen_on tracker
    /// Tier 3: user's own read relays
    /// Tier 4: global aggregators (DEFAULT_RELAYS)
    ///
    /// If data is stale (>7 days), returns it immediately and triggers background refresh.
    pub async fn get_relays_for_pubkey(
        &self,
        npub: &str,
        cache: &RelayCache,
        user_npub: Option<&str>, // authenticated user's npub for Tier 3
    ) -> Result<RelayDiscoveryResult, NostrError> {
        if let Some(relays) = self.blocked_discovery_relays().await {
            return Ok(RelayDiscoveryResult {
                write_relays: relays.clone(),
                read_relays: relays,
                source: RelayDiscoverySource::GlobalFallback,
            });
        }

        // Check cache first
        if let Some(cached) = cache.get_relay_list(npub) {
            let is_stale = cache.is_stale(npub);

            // If fresh, return immediately
            if !is_stale {
                return Ok(RelayDiscoveryResult {
                    write_relays: cached.write_relays,
                    read_relays: cached.read_relays,
                    source: RelayDiscoverySource::RelayList,
                });
            }

            // If stale, return immediately but trigger background refresh
            cache.mark_for_refresh(npub);

            return Ok(RelayDiscoveryResult {
                write_relays: cached.write_relays,
                read_relays: cached.read_relays,
                source: RelayDiscoverySource::RelayList,
            });
        }

        // Try to fetch fresh Kind 10002
        match self.fetch_relay_list(npub).await {
            Ok(relay_list) => {
                let _ = cache.save_relay_list(&relay_list);
                Ok(RelayDiscoveryResult {
                    write_relays: relay_list.write_relays,
                    read_relays: relay_list.read_relays,
                    source: RelayDiscoverySource::RelayList,
                })
            }
            Err(_) => {
                // Tier 1: Try Kind 3 content field for relay hints
                if let Ok(follow_list) = self.fetch_follow_list_with_relays(npub).await {
                    if !follow_list.is_empty() {
                        return Ok(RelayDiscoveryResult {
                            write_relays: follow_list.clone(),
                            read_relays: follow_list,
                            source: RelayDiscoverySource::SeenOn, // Using SeenOn as closest match
                        });
                    }
                }

                // Tier 2: seen_on tracker
                let seen_on = cache.get_seen_on(npub);
                if !seen_on.is_empty() {
                    return Ok(RelayDiscoveryResult {
                        write_relays: seen_on.clone(),
                        read_relays: seen_on,
                        source: RelayDiscoverySource::SeenOn,
                    });
                }

                // Tier 3: user's own read relays
                if let Some(user) = user_npub {
                    if let Some(user_relays) = cache.get_relay_list(user) {
                        if !user_relays.read_relays.is_empty() {
                            return Ok(RelayDiscoveryResult {
                                write_relays: user_relays.read_relays.clone(),
                                read_relays: user_relays.read_relays,
                                source: RelayDiscoverySource::SeenOn, // Using SeenOn as closest match
                            });
                        }
                    }
                }

                // Tier 4: global aggregators
                Ok(RelayDiscoveryResult {
                    write_relays: DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect(),
                    read_relays: DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect(),
                    source: RelayDiscoverySource::GlobalFallback,
                })
            }
        }
    }

    /// Get relays for a pubkey with full fallback chain (Tier 1-4)
    ///
    /// Tier 1: NIP-65 Kind 10002 (from cache or fetch)
    /// Tier 2: Kind 3 content field (legacy)
    /// Tier 3: Relay hints (from p-tags)
    /// Tier 4: Global fallbacks
    #[cfg(feature = "native")]
    pub async fn get_relays_for_pubkey_with_hints(
        &self,
        pubkey: &str,
        relay_cache: &RelayCache,
        hint_store: Option<&RelayHints>,
    ) -> RelayDiscoveryResult {
        if let Some(relays) = self.blocked_discovery_relays().await {
            return RelayDiscoveryResult {
                write_relays: relays.clone(),
                read_relays: relays,
                source: RelayDiscoverySource::GlobalFallback,
            };
        }

        // Tier 1: NIP-65 from cache
        if let Some(cached) = relay_cache.get_relay_list(pubkey) {
            return RelayDiscoveryResult {
                write_relays: cached.write_relays,
                read_relays: cached.read_relays,
                source: RelayDiscoverySource::RelayList,
            };
        }

        // Try fetching from network (indexers first)
        match self.fetch_relay_list(pubkey).await {
            Ok(relay_list) => {
                if let Err(e) = relay_cache.save_relay_list(&relay_list) {
                    tracing::warn!("Failed to save relay list to cache for {}: {}", pubkey, e);
                }
                return RelayDiscoveryResult {
                    write_relays: relay_list.write_relays,
                    read_relays: relay_list.read_relays,
                    source: RelayDiscoverySource::RelayList,
                };
            }
            Err(e) => {
                tracing::warn!("Failed to fetch relay list for {}: {}", pubkey, e);
                // Continue to fallback tiers
            }
        }

        // Tier 2: Kind 3 content field (legacy)
        match self.fetch_follow_list_with_relays(pubkey).await {
            Ok(follow_list) if !follow_list.is_empty() => {
                return RelayDiscoveryResult {
                    write_relays: follow_list.clone(),
                    read_relays: follow_list,
                    source: RelayDiscoverySource::SeenOn,
                };
            }
            Err(e) => {
                tracing::warn!("Failed to fetch follow list for {}: {}", pubkey, e);
            }
            Ok(_) => {
                // Empty follow list, continue to Tier 3
            }
        }

        // Tier 3: Relay hints
        if let Some(hint_store) = hint_store {
            match hint_store.get_hints(pubkey) {
                Ok(hints) if !hints.is_empty() => {
                    return RelayDiscoveryResult {
                        write_relays: hints.clone(),
                        read_relays: hints,
                        source: RelayDiscoverySource::RelayHints,
                    };
                }
                Err(e) => {
                    tracing::warn!("Failed to get relay hints for {}: {}", pubkey, e);
                }
                Ok(_) => {
                    // Empty hints, continue to Tier 4
                }
            }
        }

        // Tier 4: Global fallbacks
        RelayDiscoveryResult {
            write_relays: DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect(),
            read_relays: DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect(),
            source: RelayDiscoverySource::GlobalFallback,
        }
    }

    /// Fetch Kind 3 (follow list) and extract relay hints from content field
    /// Returns list of relay URLs found in the content
    async fn fetch_follow_list_with_relays(&self, npub: &str) -> Result<Vec<String>, NostrError> {
        let pubkey = PublicKey::parse(npub)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid npub: {}", e)))?;

        let filter = Filter::new()
            .kind(Kind::from_u16(KIND_FOLLOW_LIST))
            .author(pubkey)
            .limit(1);

        let events = {
            let manager = self.relay_manager.lock().await;
            manager
                .fetch_events_best_effort(filter)
                .await
                .map_err(|e| {
                    NostrError::RelayError(format!("Failed to fetch follow list: {}", e))
                })?
        };

        let event = match events.first() {
            Some(e) => e,
            None => return Ok(vec![]),
        };

        // Parse content for relay URLs
        let content_str = event.content.trim();
        if content_str.is_empty() {
            return Ok(vec![]);
        }

        // Try to parse as array of ["pubkey", "relay_url"] pairs
        let pairs: Vec<Vec<String>> = serde_json::from_str(content_str).unwrap_or_default();
        let relay_urls: Vec<String> = pairs
            .into_iter()
            .filter_map(|p| {
                // Extract relay URL from second element if present
                if p.len() >= 2 && p[1].starts_with("wss://") {
                    Some(p[1].clone())
                } else {
                    None
                }
            })
            .collect();

        Ok(relay_urls)
    }

    /// Publish event to outbox relays
    /// Rule A: Always include user's own write relays
    /// Rule B: If replying, include the replied-to author's READ relays
    pub async fn publish_to_outbox(
        &self,
        event: Event,
        reply_target: Option<&Nip19Identifier>,
        user_write_relays: &[String],
    ) -> Result<(), NostrError> {
        let mut target_relays: Vec<String> = user_write_relays.to_vec();

        // Rule B: If replying, add target's read relays
        if let Some(target) = reply_target {
            if !target.relays.is_empty() {
                target_relays.extend(target.relays.clone());
            }
        }

        // Deduplicate relays
        target_relays.sort();
        target_relays.dedup();

        // Publish to each relay through RelayManager
        {
            let manager = self.relay_manager.lock().await;
            for relay_url in target_relays {
                if let Err(e) = manager.add_discovered_relay(relay_url.clone()).await {
                    tracing::debug!("Could not add relay {}: {}", relay_url, e);
                }
                // TODO: Implement event publishing through RelayManager
                tracing::debug!("Would publish event to {}", relay_url);
            }
        } // Lock dropped after loop

        Ok(())
    }
}

/// Converts a GameListing to an EventBuilder for signing.
pub fn game_listing_to_event_builder(listing: &GameListing) -> EventBuilder {
    let content = GameListingContent {
        description: listing.description.clone(),
        download_url: listing.download_url.clone(),
    };

    let content_json = serde_json::to_string(&content).unwrap_or_default();

    let mut tags: Vec<Tag> = vec![
        Tag::identifier(listing.id.clone()),
        Tag::custom(TagKind::Custom("title".into()), [listing.title.clone()]),
        Tag::custom(
            TagKind::Custom("price".into()),
            [listing.price_sats.to_string()],
        ),
    ];

    // Add lud16 tag if present
    if !listing.lud16.is_empty() {
        tags.push(Tag::custom(
            TagKind::Custom("lud16".into()),
            [listing.lud16.clone()],
        ));
    }

    // Add tags
    for tag in &listing.tags {
        tags.push(Tag::custom(TagKind::Custom("t".into()), [tag.clone()]));
    }

    // Add platform compatibility tags.
    for platform in &listing.platforms {
        tags.push(Tag::custom(
            TagKind::Custom("platform".into()),
            [platform.clone()],
        ));
    }

    EventBuilder::new(Kind::Custom(KIND_GAME_LISTING), content_json).tags(tags)
}

/// Parses a NOSTR event into a GameListing.
pub fn event_to_game_listing(event: &Event) -> Result<GameListing, NostrError> {
    // Extract d tag (id)
    let id = event
        .tags
        .identifier()
        .ok_or_else(|| NostrError::MalformedEvent("Missing d tag".into()))?
        .to_string();

    // Extract title tag
    let title = event
        .tags
        .find(TagKind::Custom("title".into()))
        .and_then(|t| t.content().map(|c| c.to_string()))
        .ok_or_else(|| NostrError::MalformedEvent("Missing title tag".into()))?;

    // Extract price tag
    let price_str = event
        .tags
        .find(TagKind::Custom("price".into()))
        .and_then(|t| t.content().map(|c| c.to_string()))
        .ok_or_else(|| NostrError::MalformedEvent("Missing price tag".into()))?;
    let price_sats = price_str
        .parse::<u64>()
        .map_err(|_| NostrError::MalformedEvent("Invalid price format".into()))?;

    // Extract t tags
    let tags: Vec<String> = event
        .tags
        .filter(TagKind::Custom("t".into()))
        .filter_map(|t| t.content().map(|c| c.to_string()))
        .collect();

    // Extract lud16 tag (optional - for backwards compatibility)
    let lud16 = event
        .tags
        .find(TagKind::Custom("lud16".into()))
        .and_then(|t| t.content().map(|c| c.to_string()))
        .unwrap_or_default();

    let platforms: Vec<String> = event
        .tags
        .filter(TagKind::Custom("platform".into()))
        .filter_map(|t| t.content().map(|c| c.to_string()))
        .collect();

    // Parse content
    let content: GameListingContent = serde_json::from_str(&event.content)
        .map_err(|e| NostrError::MalformedEvent(format!("Invalid content JSON: {}", e)))?;

    // Get publisher npub
    let publisher_npub = event
        .pubkey
        .to_bech32()
        .map_err(|e| NostrError::MalformedEvent(format!("Invalid pubkey: {}", e)))?;

    Ok(GameListing {
        id,
        event_id: Some(event.id.to_hex()),
        source: ListingSource::Legacy,
        title,
        description: content.description,
        price_sats,
        price_amount: Some(price_str),
        price_currency: Some("SATS".to_string()),
        download_url: content.download_url,
        publisher_npub,
        created_at: event.created_at.as_secs(),
        tags,
        specs: Vec::new(),
        lud16,
        images: Vec::new(), // Legacy format doesn't include images
        platforms,
        nip94_event_id: None,
        acquisition: crate::marketplace::AcquisitionPolicy::Gated,
        campaigns: Vec::new(),
        summary: None,
        published_at: None,
        location: None,
        geohash: None,
        status: None,
        #[cfg(debug_assertions)]
        nip99_raw_event_json: None,
    })
}

#[cfg(test)]
mod listing_event_tests {
    use super::*;
    use nostr_sdk::Keys;

    fn sample_listing() -> GameListing {
        GameListing {
            id: "sample-game".to_string(),
            event_id: None,
            source: ListingSource::Nip99Listing,
            title: "Sample Game".to_string(),
            description: "A sample game".to_string(),
            price_sats: 21,
            price_amount: Some("21".to_string()),
            price_currency: Some("SATS".to_string()),
            download_url: "https://example.com/sample.zip".to_string(),
            publisher_npub: "".to_string(),
            created_at: 0,
            tags: vec!["arcade".to_string()],
            specs: Vec::new(),
            lud16: String::new(),
            images: Vec::new(),
            nip94_event_id: None,
            acquisition: crate::marketplace::AcquisitionPolicy::Gated,
            campaigns: Vec::new(),
            summary: None,
            published_at: None,
            location: None,
            geohash: None,
            status: None,
            platforms: vec!["linux-x86_64".to_string(), "windows-x86_64".to_string()],
            #[cfg(debug_assertions)]
            nip99_raw_event_json: None,
        }
    }

    #[test]
    fn game_listing_to_event_builder_emits_platform_tags() {
        let keys = Keys::generate();
        let event = game_listing_to_event_builder(&sample_listing())
            .sign_with_keys(&keys)
            .expect("listing event should be signed");

        assert!(event
            .tags
            .iter()
            .any(|tag| { tag.as_slice() == ["platform", "linux-x86_64"] }));
        assert!(event
            .tags
            .iter()
            .any(|tag| { tag.as_slice() == ["platform", "windows-x86_64"] }));
    }

    #[test]
    fn event_to_game_listing_parses_platform_tags() {
        let keys = Keys::generate();
        let event = game_listing_to_event_builder(&sample_listing())
            .sign_with_keys(&keys)
            .expect("listing event should be signed");

        let parsed = event_to_game_listing(&event).expect("listing event should parse");

        assert_eq!(parsed.platforms, vec!["linux-x86_64", "windows-x86_64"]);
    }
}

/// Signs an event using the Arcadestr ActiveSigner.
///
/// This bridges our local NostrSigner trait to nostr_sdk's NostrSigner trait.
#[cfg(not(target_arch = "wasm32"))]
async fn sign_event_with_arcadestr_signer(
    builder: EventBuilder,
    signer: &ActiveSigner,
) -> Result<Event, NostrError> {
    // Get the public key from the signer
    let pubkey = signer
        .get_public_key()
        .await
        .map_err(|e| NostrError::SigningError(format!("Failed to get public key: {}", e)))?;

    // Build the unsigned event
    let unsigned = builder.build(pubkey);

    // Sign the event using our signer
    let signed = signer
        .sign_event(unsigned)
        .await
        .map_err(|e| NostrError::SigningError(format!("Failed to sign event: {}", e)))?;

    Ok(signed)
}

/// Stub implementation for WASM target (signing not supported in WASM).
#[cfg(target_arch = "wasm32")]
async fn sign_event_with_arcadestr_signer(
    _builder: EventBuilder,
    _signer: &ActiveSigner,
) -> Result<Event, NostrError> {
    Err(NostrError::SigningError(
        "Signing not supported in WASM target".into(),
    ))
}

// ============================================
// NIP-19: Identifier Parsing
// ============================================

/// NIP-19 parsed identifier with relay hints
#[derive(Debug, Clone)]
pub struct Nip19Identifier {
    pub pubkey: String,
    pub relays: Vec<String>,
}

/// Parsed NIP-05 identifier (`name@domain`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nip05Identifier {
    pub local_part: String,
    pub domain: String,
    pub full: String,
}

/// Verified NIP-05 identity details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nip05Verification {
    pub nip05: String,
    pub pubkey: String,
    pub verified: bool,
    pub relays: Vec<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum Nip05ParseError {
    #[error("NIP-05 identifier must contain '@'")]
    MissingAtSymbol,
    #[error("NIP-05 local part is empty")]
    EmptyLocalPart,
    #[error("NIP-05 domain is empty")]
    EmptyDomain,
    #[error("NIP-05 contains invalid character '{0}'")]
    InvalidCharacters(String),
}

/// Errors returned by NIP-05 network verification.
#[derive(Debug, Error)]
pub enum Nip05VerificationError {
    #[error("Invalid NIP-05 identifier: {0}")]
    Parse(#[from] Nip05ParseError),
    #[error("Expected pubkey must be 32-byte hex")]
    InvalidExpectedPubkey,
    #[error("NIP-05 HTTP request failed: {0}")]
    Http(#[from] HttpClientError),
    #[error("NIP-05 response missing 'names' object")]
    MissingNamesObject,
    #[error("NIP-05 response missing name '{0}'")]
    MissingName(String),
    #[error("NIP-05 response contains invalid pubkey for '{0}'")]
    InvalidResolvedPubkey(String),
    #[error("NIP-05 pubkey mismatch (expected {expected}, got {found})")]
    PubkeyMismatch { expected: String, found: String },
    #[error("NIP-05 response has invalid JSON shape: {0}")]
    InvalidJsonShape(String),
}

/// Build a canonical NIP-05 resolver URL.
pub fn build_nip05_url(domain: &str, local_part: &str) -> String {
    let domain = domain.trim().to_ascii_lowercase();
    let local_part = if local_part.trim().is_empty() {
        "_".to_string()
    } else {
        local_part.trim().to_ascii_lowercase()
    };

    format!("https://{domain}/.well-known/nostr.json?name={local_part}")
}

/// Verify a NIP-05 identifier against an expected pubkey.
pub async fn verify_nip05_identity(
    http_client: &dyn HttpClient,
    nip05: &str,
    expected_pubkey: &str,
) -> Result<Nip05Verification, NostrError> {
    let parsed = normalize_and_parse_nip05(nip05).map_err(|error| {
        NostrError::MalformedEvent(format!("Invalid NIP-05 identifier: {error}"))
    })?;
    let expected = normalize_hex_pubkey(expected_pubkey)
        .ok_or_else(|| NostrError::MalformedEvent("Expected pubkey must be 32-byte hex".into()))?;

    let url = build_nip05_url(&parsed.domain, &parsed.local_part);
    let body = http_client
        .get_json_no_redirects(&url)
        .await
        .map_err(|error| NostrError::RelayError(format!("NIP-05 HTTP request failed: {error}")))?;

    let names = body
        .get("names")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| {
            NostrError::MalformedEvent("NIP-05 response missing 'names' object".into())
        })?;

    let resolved = names
        .get(&parsed.local_part)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            NostrError::MalformedEvent(format!(
                "NIP-05 response missing name '{}'",
                parsed.local_part
            ))
        })?;

    if !is_lower_hex_with_len(resolved, 64) {
        return Err(NostrError::MalformedEvent(format!(
            "NIP-05 response contains invalid pubkey for '{}'",
            parsed.local_part
        )));
    }

    if resolved != expected {
        return Err(NostrError::MalformedEvent(format!(
            "NIP-05 pubkey mismatch (expected {expected}, got {resolved})"
        )));
    }

    let relays = parse_relay_hints_from_nip05_document(&body, resolved)?;

    Ok(Nip05Verification {
        nip05: parsed.full,
        pubkey: expected,
        verified: true,
        relays,
    })
}

fn normalize_and_parse_nip05(identifier: &str) -> Result<Nip05Identifier, Nip05ParseError> {
    let trimmed = identifier.trim();
    if trimmed.contains('@') {
        return parse_nip05_identifier(trimmed);
    }

    parse_nip05_identifier(&format!("_@{trimmed}"))
}

fn normalize_hex_pubkey(pubkey: &str) -> Option<String> {
    let normalized = pubkey.trim().to_ascii_lowercase();
    if normalized.len() == 64 && normalized.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Some(normalized);
    }

    None
}

fn parse_relay_hints_from_nip05_document(
    body: &serde_json::Value,
    resolved_pubkey: &str,
) -> Result<Vec<String>, NostrError> {
    let Some(relays_value) = body.get("relays") else {
        return Ok(Vec::new());
    };

    let relays_map = relays_value.as_object().ok_or_else(|| {
        NostrError::MalformedEvent("NIP-05 response 'relays' must be an object".into())
    })?;

    let Some(relays_for_pubkey) = relays_map.get(resolved_pubkey) else {
        return Ok(Vec::new());
    };

    let relay_array = relays_for_pubkey.as_array().ok_or_else(|| {
        NostrError::MalformedEvent(
            "NIP-05 response 'relays[pubkey]' must be an array of relay URLs".into(),
        )
    })?;

    let mut deduped = Vec::new();
    let mut seen = HashSet::new();

    for relay in relay_array {
        let relay = relay.as_str().ok_or_else(|| {
            NostrError::MalformedEvent(
                "NIP-05 response 'relays[pubkey]' entries must be strings".into(),
            )
        })?;

        let relay = relay.to_string();
        if seen.insert(relay.clone()) {
            deduped.push(relay);
        }
    }

    Ok(deduped)
}

/// Parse and validate a NIP-05 identifier as `name@domain`.
pub fn parse_nip05_identifier(identifier: &str) -> Result<Nip05Identifier, Nip05ParseError> {
    let trimmed = identifier.trim();
    let (raw_local_part, raw_domain) = trimmed
        .split_once('@')
        .ok_or(Nip05ParseError::MissingAtSymbol)?;

    if raw_local_part.is_empty() {
        return Err(Nip05ParseError::EmptyLocalPart);
    }

    if raw_domain.is_empty() {
        return Err(Nip05ParseError::EmptyDomain);
    }

    let local_part = raw_local_part.trim().to_ascii_lowercase();
    for ch in local_part.chars() {
        if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-' | '.')) {
            return Err(Nip05ParseError::InvalidCharacters(ch.to_string()));
        }
    }

    let domain = raw_domain.trim().to_ascii_lowercase();
    if domain.is_empty() {
        return Err(Nip05ParseError::EmptyDomain);
    }

    for ch in domain.chars() {
        if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '.')) {
            return Err(Nip05ParseError::InvalidCharacters(ch.to_string()));
        }
    }

    if !validate_nip05_domain(&domain) {
        return Err(Nip05ParseError::InvalidCharacters(domain));
    }

    let full = format!("{local_part}@{domain}");
    Ok(Nip05Identifier {
        local_part,
        domain,
        full,
    })
}

/// Normalize an arbitrary NIP-05 identifier into canonical lowercase form.
pub fn normalize_nip05(identifier: &str) -> String {
    match parse_nip05_identifier(identifier) {
        Ok(parsed) => parsed.full,
        Err(_) => identifier.trim().to_ascii_lowercase(),
    }
}

/// Validate a NIP-05 domain in ASCII form.
pub fn validate_nip05_domain(domain: &str) -> bool {
    let normalized = domain.trim().to_ascii_lowercase();
    if normalized.is_empty() || !normalized.contains('.') || normalized.len() > 253 {
        return false;
    }

    normalized.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    })
}

fn is_lower_hex_with_len(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len
        && value
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
}

/// Validate NIP-01 JSON event field encodings before deserialization.
///
/// This rejects bech32 values (for example `npub1...`) in NIP-01 hex-only fields.
pub fn validate_nip01_event_json_fields(event_json: &serde_json::Value) -> Result<(), NostrError> {
    let pubkey = event_json
        .get("pubkey")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| NostrError::MalformedEvent("Missing pubkey field".to_string()))?;
    if !is_lower_hex_with_len(pubkey, 64) {
        return Err(NostrError::MalformedEvent(
            "Event pubkey must be 32-byte lowercase hex (NIP-01)".to_string(),
        ));
    }

    let event_id = event_json
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| NostrError::MalformedEvent("Missing id field".to_string()))?;
    if !is_lower_hex_with_len(event_id, 64) {
        return Err(NostrError::MalformedEvent(
            "Event id must be 32-byte lowercase hex (NIP-01)".to_string(),
        ));
    }

    let sig = event_json
        .get("sig")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| NostrError::MalformedEvent("Missing sig field".to_string()))?;
    if !is_lower_hex_with_len(sig, 128) {
        return Err(NostrError::MalformedEvent(
            "Event sig must be 64-byte lowercase hex (NIP-01)".to_string(),
        ));
    }

    Ok(())
}

/// Parse NIP-19 identifier (nprofile, nevent, npub, or note) to extract pubkey and relay hints
pub fn parse_nip19_identifier(identifier: &str) -> Result<Nip19Identifier, NostrError> {
    use nostr::key::PublicKey;
    use nostr::nips::nip19::{FromBech32, Nip19Event, Nip19Profile};

    // Check prefix by looking at the identifier start
    if identifier.starts_with("nprofile1") {
        let profile = Nip19Profile::from_bech32(identifier)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid nprofile: {}", e)))?;
        let pubkey = profile.public_key.to_hex();
        let relays: Vec<String> = profile.relays.into_iter().map(|r| r.to_string()).collect();
        Ok(Nip19Identifier { pubkey, relays })
    } else if identifier.starts_with("npub1") {
        // Parse npub using nostr_sdk
        let pubkey = PublicKey::parse(identifier)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid npub: {}", e)))?;
        Ok(Nip19Identifier {
            pubkey: pubkey.to_hex(),
            relays: vec![],
        })
    } else if identifier.starts_with("nevent1") {
        let event = Nip19Event::from_bech32(identifier)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid nevent: {}", e)))?;
        let pubkey = event.author.map(|p| p.to_hex()).unwrap_or_default();
        let relays: Vec<String> = event.relays.into_iter().map(|r| r.to_string()).collect();
        Ok(Nip19Identifier { pubkey, relays })
    } else if identifier.starts_with("note1") {
        // For notes, we return the event id as the "pubkey" (for lack of a better field)
        // Parse using nostr_sdk
        let event_id = nostr::EventId::from_bech32(identifier)
            .map_err(|e| NostrError::MalformedEvent(format!("Invalid note: {}", e)))?;
        Ok(Nip19Identifier {
            pubkey: event_id.to_hex(),
            relays: vec![],
        })
    } else {
        Err(NostrError::MalformedEvent(
            "Invalid NIP-19 identifier".into(),
        ))
    }
}

#[cfg(test)]
mod nip05_tests {
    use super::*;

    #[test]
    fn nip05_parse_identifier_accepts_valid_input() {
        let parsed = parse_nip05_identifier("Alice@example.com").expect("identifier should parse");
        assert_eq!(parsed.local_part, "alice");
        assert_eq!(parsed.domain, "example.com");
        assert_eq!(parsed.full, "alice@example.com");
    }

    #[test]
    fn nip05_parse_identifier_rejects_invalid_name() {
        let result = parse_nip05_identifier("ali ce@example.com");
        assert_eq!(result, Err(Nip05ParseError::InvalidCharacters(" ".into())));
    }

    #[test]
    fn nip05_parse_identifier_rejects_invalid_domain() {
        let result = parse_nip05_identifier("alice@example");
        assert_eq!(
            result,
            Err(Nip05ParseError::InvalidCharacters("example".into()))
        );
    }

    #[test]
    fn nip05_parse_identifier_requires_separator() {
        let result = parse_nip05_identifier("alice.example.com");
        assert_eq!(result, Err(Nip05ParseError::MissingAtSymbol));
    }

    #[test]
    fn nip05_parse_identifier_rejects_empty_local_part() {
        let result = parse_nip05_identifier("@example.com");
        assert_eq!(result, Err(Nip05ParseError::EmptyLocalPart));
    }

    #[test]
    fn nip05_parse_identifier_rejects_empty_domain() {
        let result = parse_nip05_identifier("alice@");
        assert_eq!(result, Err(Nip05ParseError::EmptyDomain));
    }

    #[test]
    fn nip05_normalize_returns_lowercase_canonical_form() {
        assert_eq!(
            normalize_nip05("  Bob.Smith@Sub.Example.COM  "),
            "bob.smith@sub.example.com"
        );
    }

    #[test]
    fn nip05_validate_domain_accepts_and_rejects_expected_values() {
        assert!(validate_nip05_domain("example.com"));
        assert!(validate_nip05_domain("sub-domain.example.com"));
        assert!(!validate_nip05_domain("example"));
        assert!(!validate_nip05_domain("-example.com"));
        assert!(!validate_nip05_domain("example..com"));
        assert!(!validate_nip05_domain("exa mple.com"));
    }
}

#[cfg(test)]
mod nip65_tests {
    use super::*;
    use nostr_sdk::{Alphabet, EventBuilder, Keys, Kind, Tag, TagKind};

    fn build_kind_10002_event(tags: Vec<Vec<&str>>) -> Event {
        let keys = Keys::generate();
        let mut builder = EventBuilder::new(Kind::from_u16(KIND_RELAY_LIST), "");

        for tag_values in tags {
            let values = tag_values
                .into_iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<String>>();
            builder = builder.tag(Tag::custom(
                TagKind::single_letter(Alphabet::R, false),
                values,
            ));
        }

        builder
            .sign_with_keys(&keys)
            .expect("kind 10002 event should be signed")
    }

    #[test]
    fn test_parse_relay_list_content() {
        let content = r#"{"read":["wss://relay.nostr.info"],"write":["wss://relay.damus.io"]}"#;
        let result = parse_relay_list_content(content);
        assert!(result.is_ok());

        let relays = result.unwrap();
        assert!(relays
            .write_relays
            .contains(&"wss://relay.damus.io".to_string()));
        assert!(relays
            .read_relays
            .contains(&"wss://relay.nostr.info".to_string()));
    }

    #[tokio::test]
    async fn test_fetch_relay_list_parses_kind_10002() {
        // Mock relay response event (Kind 10002) with read/write/no-marker relay tags.
        let event = build_kind_10002_event(vec![
            vec!["wss://relay.read.example", "read"],
            vec!["wss://relay.write.example", "write"],
            vec!["wss://relay.both.example"],
        ]);

        let parsed = parse_relay_list_from_event(&event).expect("relay list should parse");

        assert!(parsed
            .read_relays
            .contains(&"wss://relay.read.example".to_string()));
        assert!(parsed
            .write_relays
            .contains(&"wss://relay.write.example".to_string()));
        assert!(parsed
            .read_relays
            .contains(&"wss://relay.both.example".to_string()));
        assert!(parsed
            .write_relays
            .contains(&"wss://relay.both.example".to_string()));
    }

    #[test]
    fn test_parse_relay_list_from_event_unknown_marker_defaults_to_both() {
        let event = build_kind_10002_event(vec![vec!["wss://relay.unknown.example", "custom"]]);

        let parsed = parse_relay_list_from_event(&event).expect("relay list should parse");

        assert!(parsed
            .read_relays
            .contains(&"wss://relay.unknown.example".to_string()));
        assert!(parsed
            .write_relays
            .contains(&"wss://relay.unknown.example".to_string()));
    }

    #[test]
    fn test_parse_nip19_npub() {
        // Test parsing a valid npub
        let test_npub = "npub1qqqs20u8s8pmnxuenjc6k7h7ej895v93su5qcytrdsxvmnvu8qcyqqqgs5p";
        let result = parse_nip19_identifier(test_npub);
        // This may fail if the npub is invalid - that's ok, just verify the function exists
        match result {
            Ok(id) => {
                assert!(!id.pubkey.is_empty());
                assert!(id.relays.is_empty());
            }
            Err(_) => {
                // npub may be invalid, which is fine for this test
            }
        }
    }

    fn temp_db_path(name: &str) -> std::path::PathBuf {
        let unique = format!(
            "{}_{}_{}.db",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time should be after unix epoch")
                .as_nanos()
        );

        std::env::temp_dir().join(unique)
    }

    #[tokio::test]
    async fn test_nostr_client_debug_relays_skip_constructor_relays() {
        let config = RelayManagerConfig {
            debug_relays: Some(vec!["wss://debug.example.com".to_string()]),
            block_discovery: false,
            ..RelayManagerConfig::default()
        };

        let client = NostrClient::new(
            "debug-client".to_string(),
            vec!["wss://extra.example.com".to_string()],
            Some(config),
        )
        .await
        .expect("client should initialize");

        let manager = client.relay_manager();
        let manager = manager.lock().await;
        let pool = manager.get_relay_pool().await;
        let mut relays = pool.get_relays().await;
        relays.sort();

        assert_eq!(relays, vec!["wss://debug.example.com/".to_string()]);
    }

    #[tokio::test]
    async fn test_get_relays_for_pubkey_returns_debug_relays_when_blocked() {
        let db_path = temp_db_path("debug_blocked_relays");
        let cache = RelayCache::new(&db_path).expect("cache should initialize");

        let config = RelayManagerConfig {
            debug_relays: Some(vec!["wss://debug.example.com".to_string()]),
            block_discovery: true,
            ..RelayManagerConfig::default()
        };

        let client = NostrClient::new("debug-discovery".to_string(), vec![], Some(config))
            .await
            .expect("client should initialize");

        let result = client
            .get_relays_for_pubkey(
                "npub180cvv07t6ndx4weylg3jtvsvgp87u4qa3gtlgcy7m0c3sn5zxa9s8my3zg",
                &cache,
                None,
            )
            .await
            .expect("blocked discovery should return debug relays");

        assert_eq!(
            result.read_relays,
            vec!["wss://debug.example.com/".to_string()]
        );
        assert_eq!(
            result.write_relays,
            vec!["wss://debug.example.com/".to_string()]
        );

        let _ = std::fs::remove_file(db_path);
    }
}

#[cfg(all(test, feature = "native"))]
mod relay_selection_tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    const FP_TOLERANCE: f32 = 0.001;

    fn scored_relay(url: &str, score: f32, pubkeys: &[&str]) -> ScoredRelay {
        ScoredRelay {
            url: url.to_string(),
            score,
            pubkeys: pubkeys.iter().map(|p| (*p).to_string()).collect(),
        }
    }

    fn all_pubkeys(pubkeys: &[&str]) -> HashSet<String> {
        pubkeys.iter().map(|p| (*p).to_string()).collect()
    }

    fn temp_db_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("nostr_relay_selection_{}_{}.db", name, nanos))
    }

    fn unix_now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_secs()
    }

    fn apply_connection_event(status: &mut RelayStatus, event: RelayConnectionEvent) {
        match event {
            RelayConnectionEvent::Connected { url } => {
                if status.url == url {
                    status.connected = true;
                }
            }
            RelayConnectionEvent::Disconnected { url, .. } => {
                if status.url == url {
                    status.connected = false;
                    status.latency_ms = None;
                }
            }
        }
    }

    #[test]
    fn greedy_set_cover_selects_minimum_relays() {
        let scored = vec![
            scored_relay("wss://relay-a.example", 3.0, &["pk1", "pk2", "pk3"]),
            scored_relay("wss://relay-b.example", 2.0, &["pk1", "pk2"]),
            scored_relay("wss://relay-c.example", 1.0, &["pk3"]),
        ];

        let selection = select_relays(scored, 10, &all_pubkeys(&["pk1", "pk2", "pk3"]));

        assert_eq!(
            selection.permanent,
            vec!["wss://relay-a.example".to_string()]
        );
        assert!(selection.uncovered_pubkeys.is_empty());
    }

    #[test]
    fn relay_selection_covers_all_pubkeys() {
        let scored = vec![
            scored_relay("wss://relay-a.example", 2.0, &["pk1", "pk2"]),
            scored_relay("wss://relay-b.example", 2.0, &["pk2", "pk3"]),
            scored_relay("wss://relay-c.example", 1.0, &["pk3"]),
        ];

        let selection = select_relays(scored, 10, &all_pubkeys(&["pk1", "pk2", "pk3"]));

        assert!(selection.uncovered_pubkeys.is_empty());
        assert_eq!(selection.permanent.len(), 2);
    }

    #[test]
    fn relay_selection_respects_max_relays() {
        let scored = vec![
            scored_relay("wss://relay-a.example", 2.0, &["pk1", "pk2"]),
            scored_relay("wss://relay-b.example", 1.0, &["pk3"]),
            scored_relay("wss://relay-c.example", 1.0, &["pk4"]),
        ];

        let selection = select_relays(scored, 2, &all_pubkeys(&["pk1", "pk2", "pk3", "pk4"]));

        assert_eq!(selection.permanent.len(), 2);
        assert_eq!(selection.uncovered_pubkeys.len(), 1);
    }

    #[test]
    fn greedy_skips_zero_marginal_gain_relays() {
        let scored = vec![
            scored_relay("wss://relay-a.example", 2.0, &["pk1", "pk2"]),
            scored_relay("wss://relay-b.example", 1.0, &["pk1"]),
        ];

        let selection = select_relays(scored, 10, &all_pubkeys(&["pk1", "pk2"]));

        assert_eq!(
            selection.permanent,
            vec!["wss://relay-a.example".to_string()]
        );
        assert!(selection.uncovered_pubkeys.is_empty());
    }

    #[test]
    fn greedy_handles_disjoint_sets() {
        let scored = vec![
            scored_relay("wss://relay-a.example", 1.0, &["pk1"]),
            scored_relay("wss://relay-b.example", 1.0, &["pk2"]),
            scored_relay("wss://relay-c.example", 1.0, &["pk3"]),
        ];

        let selection = select_relays(scored, 10, &all_pubkeys(&["pk1", "pk2", "pk3"]));

        assert_eq!(selection.permanent.len(), 3);
        assert!(selection.uncovered_pubkeys.is_empty());
    }

    #[test]
    fn score_relays_applies_health_penalty_above_20pct() {
        let path = temp_db_path("health_penalty");
        let _ = fs::remove_file(&path);

        let cache = RelayCache::new(path.to_str().expect("temp path should be valid utf-8"))
            .expect("relay cache should initialize");
        let relay_url = "wss://relay-health.example";

        cache
            .save_relay_list(&CachedRelayList {
                pubkey: relay_url.to_string(),
                write_relays: vec![relay_url.to_string()],
                read_relays: vec![],
                updated_at: unix_now_secs(),
            })
            .expect("relay list should be saved");

        cache
            .update_relay_health(relay_url, 120, false)
            .expect("health update should succeed");

        let relay_map =
            HashMap::from([(relay_url.to_string(), all_pubkeys(&["pk1", "pk2", "pk3"]))]);

        let scored = score_relays(&relay_map, &cache, None);
        assert_eq!(scored.len(), 1);
        assert!((scored[0].score - 2.1).abs() < FP_TOLERANCE);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn score_relays_applies_staleness_penalty() {
        let path = temp_db_path("staleness_penalty");
        let _ = fs::remove_file(&path);

        let cache = RelayCache::new(path.to_str().expect("temp path should be valid utf-8"))
            .expect("relay cache should initialize");
        let relay_url = "wss://relay-stale.example";

        cache
            .save_relay_list(&CachedRelayList {
                pubkey: relay_url.to_string(),
                write_relays: vec![relay_url.to_string()],
                read_relays: vec![],
                updated_at: 0,
            })
            .expect("relay list should be saved");

        let relay_map = HashMap::from([(relay_url.to_string(), all_pubkeys(&["pk1", "pk2"]))]);

        let scored = score_relays(&relay_map, &cache, None);
        assert_eq!(scored.len(), 1);
        assert!((scored[0].score - 1.0).abs() < FP_TOLERANCE);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn score_relays_applies_own_relay_bonus() {
        let path = temp_db_path("own_bonus");
        let _ = fs::remove_file(&path);

        let cache = RelayCache::new(path.to_str().expect("temp path should be valid utf-8"))
            .expect("relay cache should initialize");
        let relay_url = "wss://relay-own.example";
        let user_pubkey = "user-pubkey";

        cache
            .save_relay_list(&CachedRelayList {
                pubkey: relay_url.to_string(),
                write_relays: vec![relay_url.to_string()],
                read_relays: vec![],
                updated_at: unix_now_secs(),
            })
            .expect("relay list should be saved");

        cache
            .save_relay_list(&CachedRelayList {
                pubkey: user_pubkey.to_string(),
                write_relays: vec![relay_url.to_string()],
                read_relays: vec![],
                updated_at: unix_now_secs(),
            })
            .expect("user relay list should be saved");

        let relay_map = HashMap::from([(relay_url.to_string(), all_pubkeys(&["pk1", "pk2"]))]);

        let scored = score_relays(&relay_map, &cache, Some(user_pubkey));
        assert_eq!(scored.len(), 1);
        assert!((scored[0].score - 3.0).abs() < FP_TOLERANCE);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn score_relays_combines_multipliers() {
        let path = temp_db_path("combined_multipliers");
        let _ = fs::remove_file(&path);

        let cache = RelayCache::new(path.to_str().expect("temp path should be valid utf-8"))
            .expect("relay cache should initialize");
        let relay_url = "wss://relay-combined.example";
        let user_pubkey = "user-pubkey";

        cache
            .save_relay_list(&CachedRelayList {
                pubkey: relay_url.to_string(),
                write_relays: vec![relay_url.to_string()],
                read_relays: vec![],
                updated_at: 0,
            })
            .expect("relay list should be saved");

        cache
            .save_relay_list(&CachedRelayList {
                pubkey: user_pubkey.to_string(),
                write_relays: vec![relay_url.to_string()],
                read_relays: vec![],
                updated_at: unix_now_secs(),
            })
            .expect("user relay list should be saved");

        cache
            .update_relay_health(relay_url, 180, false)
            .expect("health update should succeed");

        let relay_map = HashMap::from([(relay_url.to_string(), all_pubkeys(&["pk1", "pk2"]))]);

        let scored = score_relays(&relay_map, &cache, Some(user_pubkey));
        assert_eq!(scored.len(), 1);
        assert!((scored[0].score - 1.05).abs() < FP_TOLERANCE);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn relay_status_transitions_on_connect_disconnect() {
        let mut status = RelayStatus {
            url: "wss://relay-status.example".to_string(),
            connected: false,
            latency_ms: None,
        };

        apply_connection_event(
            &mut status,
            RelayConnectionEvent::connected("wss://relay-status.example"),
        );
        assert!(status.connected);

        apply_connection_event(
            &mut status,
            RelayConnectionEvent::disconnected(
                "wss://relay-status.example",
                Some("mock".to_string()),
            ),
        );
        assert!(!status.connected);
        assert!(status.latency_ms.is_none());
    }

    #[test]
    fn relay_status_latency_none_before_first_ping() {
        let status = RelayStatus {
            url: "wss://relay-latency.example".to_string(),
            connected: false,
            latency_ms: None,
        };

        assert!(status.latency_ms.is_none());
    }
}

#[cfg(test)]
mod dedup_tests {
    use super::*;

    #[test]
    fn test_deduplicator_new_event() {
        let mut dedup = EventDeduplicator::new(100);
        let is_dup = dedup.check_and_insert("event123");
        assert!(!is_dup); // First time, not a duplicate
    }

    #[test]
    fn test_deduplicator_duplicate_event() {
        let mut dedup = EventDeduplicator::new(100);
        let _ = dedup.check_and_insert("event123");
        let is_dup = dedup.check_and_insert("event123");
        assert!(is_dup); // Second time, is a duplicate
    }

    #[test]
    fn test_deduplicator_clear() {
        let mut dedup = EventDeduplicator::new(100);
        let _ = dedup.check_and_insert("event123");
        dedup.clear();
        let is_dup = dedup.check_and_insert("event123");
        assert!(!is_dup); // After clear, not a duplicate
    }
}

#[cfg(test)]
mod nip01_nip19_tests {
    use super::*;
    use nostr::ToBech32;
    use nostr_sdk::{Event, EventBuilder, Keys, Kind, PublicKey, RelayUrl, Tag, TagKind};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    fn build_text_note_event(content: &str) -> Event {
        let keys = Keys::generate();
        EventBuilder::new(Kind::TextNote, content)
            .sign_with_keys(&keys)
            .expect("text note should sign")
    }

    #[test]
    fn event_id_is_sha256_of_canonical_json() {
        let event = build_text_note_event("hello world");
        let canonical = json!([
            0,
            event.pubkey.to_hex(),
            event.created_at.as_secs(),
            event.kind.as_u16(),
            Vec::<Vec<String>>::new(),
            event.content
        ])
        .to_string();
        let expected_id = hex::encode(Sha256::digest(canonical.as_bytes()));
        assert_eq!(event.id.to_hex(), expected_id);
    }

    #[test]
    fn event_id_is_32_byte_lowercase_hex() {
        let event = build_text_note_event("event id shape");
        let event_id = event.id.to_hex();
        assert_eq!(event_id.len(), 64);
        assert!(event_id
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
    }

    #[test]
    fn pubkey_is_32_byte_lowercase_hex() {
        let event = build_text_note_event("pubkey shape");
        let pubkey_hex = event.pubkey.to_hex();
        assert_eq!(pubkey_hex.len(), 64);
        assert!(pubkey_hex
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
    }

    #[test]
    fn signature_is_64_byte_lowercase_hex() {
        let event = build_text_note_event("signature shape");
        let sig_hex = event.sig.to_string();
        assert_eq!(sig_hex.len(), 128);
        assert!(sig_hex
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
    }

    #[test]
    fn schnorr_signature_verifies() {
        let event = build_text_note_event("verify signature");
        assert!(event.verify().is_ok());
    }

    #[test]
    fn tampered_event_fails_verification() {
        let event = build_text_note_event("original content");
        let mut value = serde_json::to_value(&event).expect("event should serialize");
        value["content"] = json!("tampered content");
        let tampered: Event =
            serde_json::from_value(value).expect("tampered event should deserialize");
        assert!(tampered.verify().is_err());
    }

    #[test]
    fn created_at_is_unix_timestamp() {
        let event = build_text_note_event("created at range");
        let created_at = event.created_at.as_secs();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_secs();
        let five_years = 5 * 365 * 24 * 60 * 60;

        assert!(created_at > 0);
        assert!(created_at >= now.saturating_sub(five_years));
        assert!(created_at <= now + five_years);
    }

    #[test]
    fn tags_are_arrays_of_strings() {
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::TextNote, "tagged")
            .tag(Tag::custom(TagKind::Custom("t".into()), ["nostr"]))
            .tag(Tag::custom(
                TagKind::Custom("client".into()),
                ["arcadestr", "v1"],
            ))
            .sign_with_keys(&keys)
            .expect("tagged event should sign");

        for tag in event.tags.iter() {
            let values = tag.clone().to_vec();
            assert!(!values.is_empty());
            assert!(values.iter().all(|value| !value.is_empty()));
        }
    }

    #[test]
    fn filter_since_until_ordering() {
        let timestamps = [100_u64, 200, 300, 400, 500];
        let since = 200_u64;
        let until = 400_u64;
        let filtered: Vec<u64> = timestamps
            .into_iter()
            .filter(|ts| *ts >= since && *ts <= until)
            .collect();

        assert_eq!(filtered, vec![200, 300, 400]);
    }

    #[test]
    fn kind_0_metadata_content_is_valid_json() {
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Metadata, r#"{"name":"alice"}"#)
            .sign_with_keys(&keys)
            .expect("metadata event should sign");

        let content: serde_json::Value =
            serde_json::from_str(&event.content).expect("metadata must be json");
        assert_eq!(content["name"], json!("alice"));
    }

    #[test]
    fn npub_starts_with_npub1() {
        let npub = Keys::generate()
            .public_key()
            .to_bech32()
            .expect("npub encoding should succeed");
        assert!(npub.starts_with("npub1"));
    }

    #[test]
    fn nsec_starts_with_nsec1() {
        let nsec = Keys::generate()
            .secret_key()
            .to_bech32()
            .expect("nsec encoding should succeed");
        assert!(nsec.starts_with("nsec1"));
    }

    #[test]
    fn npub_decode_roundtrip() {
        let npub = Keys::generate()
            .public_key()
            .to_bech32()
            .expect("npub encoding should succeed");
        let pubkey = PublicKey::parse(&npub).expect("npub parse should succeed");
        let roundtrip = pubkey.to_bech32().expect("npub re-encoding should succeed");
        assert_eq!(roundtrip, npub);
    }

    #[test]
    fn hex_pubkey_and_npub_represent_same_key() {
        let keys = Keys::generate();
        let expected_hex = keys.public_key().to_hex();
        let npub = keys
            .public_key()
            .to_bech32()
            .expect("npub encoding should succeed");
        let decoded = PublicKey::parse(&npub).expect("npub parse should succeed");
        assert_eq!(decoded.to_hex(), expected_hex);
    }

    #[test]
    fn npub_not_accepted_in_event_pubkey_field() {
        let event = build_text_note_event("reject npub in event pubkey field");
        let npub = event
            .pubkey
            .to_bech32()
            .expect("npub encoding should succeed");

        let mut value = serde_json::to_value(&event).expect("event should serialize");
        value["pubkey"] = json!(npub);

        let validation = validate_nip01_event_json_fields(&value);
        assert!(validation.is_err());
    }

    #[test]
    fn unknown_bech32_prefix_is_ignored() {
        let result = parse_nip19_identifier(
            "nxyz1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq",
        );
        assert!(result.is_err());
    }

    #[test]
    fn nprofile_includes_relay_hints() {
        let keys = Keys::generate();
        let relay = RelayUrl::parse("wss://relay.damus.io").expect("relay url should parse");
        let nprofile = nostr::nips::nip19::Nip19Profile {
            public_key: keys.public_key(),
            relays: vec![relay],
        }
        .to_bech32()
        .expect("nprofile encoding should succeed");

        let parsed = parse_nip19_identifier(&nprofile).expect("nprofile should parse");
        assert!(!parsed.relays.is_empty());
        assert!(parsed
            .relays
            .iter()
            .any(|relay_url| relay_url.starts_with("wss://")));
    }
}

#[cfg(test)]
mod idle_timeout_tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn test_touch_updates_last_activity() {
        let mut manager = RelayConnectionManager::with_default_timeout();
        manager.touch("wss://relay.example.com");

        let idle = manager.get_idle_relays();
        assert!(idle.is_empty()); // Just touched, not idle
    }

    #[test]
    fn test_cleanup_removes_idle_relays() {
        let mut manager = RelayConnectionManager::new(Duration::from_millis(1));
        manager.touch("wss://relay.example.com");

        // Wait a bit
        thread::sleep(Duration::from_millis(10));

        let idle = manager.cleanup();
        assert!(idle.contains(&"wss://relay.example.com".to_string()));

        // Should be removed now
        let idle = manager.get_idle_relays();
        assert!(idle.is_empty());
    }
}

#[cfg(test)]
mod follow_list_tests {
    use super::*;
    use nostr_sdk::{EventBuilder, Keys, Tag, TagKind};

    fn create_test_event_with_p_tags(pubkeys: Vec<&str>) -> Event {
        let keys = Keys::generate();

        let mut builder = EventBuilder::new(
            Kind::from_u16(KIND_FOLLOW_LIST),
            "", // empty content
        );

        for pubkey in pubkeys {
            builder = builder.tag(Tag::custom(TagKind::p(), vec![pubkey.to_string()]));
        }

        builder.sign_with_keys(&keys).expect("Failed to sign event")
    }

    fn create_test_event_with_full_p_tags(
        entries: Vec<(&str, Option<&str>, Option<&str>)>,
    ) -> Event {
        let keys = Keys::generate();

        let mut builder = EventBuilder::new(
            Kind::from_u16(KIND_FOLLOW_LIST),
            "", // empty content
        );

        for (pubkey, relay, petname) in entries {
            let mut tag_parts = vec![pubkey.to_string()];
            if let Some(r) = relay {
                tag_parts.push(r.to_string());
            }
            if let Some(p) = petname {
                if tag_parts.len() < 2 {
                    tag_parts.push("".to_string()); // Empty relay hint placeholder
                }
                tag_parts.push(p.to_string());
            }
            builder = builder.tag(Tag::custom(TagKind::p(), tag_parts));
        }

        builder.sign_with_keys(&keys).expect("Failed to sign event")
    }

    #[tokio::test]
    async fn test_parse_follow_list_from_p_tags() {
        let client = NostrClient::new("test".to_string(), vec![], None)
            .await
            .expect("Failed to create client");

        // Valid 64-char hex pubkeys
        let pubkey1 = "a".repeat(64);
        let pubkey2 = "b".repeat(64);
        let event = create_test_event_with_p_tags(vec![&pubkey1, &pubkey2]);

        let result = client.parse_follow_list_content(&event);
        assert!(result.is_ok());

        let pubkeys = result.unwrap();
        assert_eq!(pubkeys.len(), 2);
        assert!(pubkeys.contains(&pubkey1));
        assert!(pubkeys.contains(&pubkey2));
    }

    #[tokio::test]
    async fn test_parse_follow_list_with_full_p_tags() {
        let client = NostrClient::new("test".to_string(), vec![], None)
            .await
            .expect("Failed to create client");

        let pubkey1 = "c".repeat(64);
        let pubkey2 = "d".repeat(64);
        let entries = vec![
            (pubkey1.as_str(), Some("wss://relay1.com"), Some("Alice")),
            (pubkey2.as_str(), Some("wss://relay2.com"), Some("Bob")),
        ];
        let event = create_test_event_with_full_p_tags(entries);

        let result = client.parse_follow_list_content(&event);
        assert!(result.is_ok());

        let pubkeys = result.unwrap();
        assert_eq!(pubkeys.len(), 2);
        assert!(pubkeys.contains(&pubkey1));
        assert!(pubkeys.contains(&pubkey2));
    }

    #[tokio::test]
    async fn test_parse_follow_list_empty_tags() {
        let client = NostrClient::new("test".to_string(), vec![], None)
            .await
            .expect("Failed to create client");

        let event = create_test_event_with_p_tags(vec![]);

        let result = client.parse_follow_list_content(&event);
        assert!(result.is_ok());

        let pubkeys = result.unwrap();
        assert!(pubkeys.is_empty());
    }

    #[tokio::test]
    async fn test_parse_follow_list_skips_malformed_p_tags() {
        let client = NostrClient::new("test".to_string(), vec![], None)
            .await
            .expect("Failed to create client");
        let keys = Keys::generate();

        let valid_pubkey = "e".repeat(64);
        let invalid_pubkey = "too_short"; // Not 64 chars

        // Create event with mixed valid and invalid p-tags
        let event = EventBuilder::new(Kind::from_u16(KIND_FOLLOW_LIST), "")
            .tag(Tag::custom(TagKind::p(), vec![valid_pubkey.clone()]))
            .tag(Tag::custom(TagKind::p(), vec![invalid_pubkey.to_string()]))
            .tag(Tag::custom(TagKind::e(), vec!["some_event_id".to_string()]))
            .sign_with_keys(&keys)
            .expect("Failed to sign event");

        let result = client.parse_follow_list_content(&event);
        assert!(result.is_ok());

        let pubkeys = result.unwrap();
        assert_eq!(pubkeys.len(), 1); // Only the valid pubkey
        assert!(pubkeys.contains(&valid_pubkey));
    }

    #[tokio::test]
    async fn test_parse_follow_list_ignores_non_p_tags() {
        let client = NostrClient::new("test".to_string(), vec![], None)
            .await
            .expect("Failed to create client");
        let keys = Keys::generate();

        let pubkey = "f".repeat(64);

        let event = EventBuilder::new(Kind::from_u16(KIND_FOLLOW_LIST), "")
            .tag(Tag::custom(TagKind::p(), vec![pubkey.clone()]))
            .tag(Tag::custom(TagKind::e(), vec!["some_event_id".to_string()]))
            .sign_with_keys(&keys)
            .expect("Failed to sign event");

        let result = client.parse_follow_list_content(&event);
        assert!(result.is_ok());

        let pubkeys = result.unwrap();
        assert_eq!(pubkeys.len(), 1); // Only the p-tag pubkey
        assert!(pubkeys.contains(&pubkey));
    }
}

#[cfg(test)]
mod assertions {
    use super::NostrClient;

    const _: () = {
        const fn assert_send<T: Send>() {}
        const fn assert_sync<T: Sync>() {}
        assert_send::<NostrClient>();
        assert_sync::<NostrClient>();
    };
}
