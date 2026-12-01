// ── app/src/models.rs ────────────────────────────────────────────────────────
//
// Replace the existing `GameListing` struct with this version.
// `UserProfile`, `ZapRequest`, and `ZapInvoice` are unchanged.
//
// What changed vs the old kind-30078 struct:
//   • `source_kind` field added (always 30018 for new events)
//   • `stall_id` / `stall_name` link the product back to its stall
//   • `images` replaces the single implicit download URL for media
//   • `currency` + `price` carry the raw NIP-15 pricing; `price_sats` is
//     kept as a best-effort display value (0 when currency ≠ SATS/SAT)
//   • `quantity` reflects NIP-15 stock info (None = unlimited / digital)
//   • `specs` exposes arbitrary key→value product attributes
//   • `lud16` is retained but always empty on initial fetch; callers fill it
//     from the merchant profile once that profile is loaded
//   • All new fields have `#[serde(default)]` so stale cached JSON from
//     old 30078 events still deserialises without error during the migration.

use serde::{Deserialize, Serialize};

// ── GameListing ───────────────────────────────────────────────────────────────

/// Identifies which NOSTR event kind was the source of this listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListingSource {
    /// NIP-15 product event (kind 30018). Current standard.
    Nip15Product,
    /// NIP-99 listing event (kind 30402/30403).
    Nip99Listing,
    /// Legacy game listing (kind 30078). Deprecated — no longer published.
    Legacy,
}

impl Default for ListingSource {
    fn default() -> Self {
        Self::Legacy
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum AcquisitionPolicy {
    #[default]
    Gated,
    Public,
    TimedAccess {
        starts_at: u64,
        ends_at: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurableAcquisitionKind {
    Purchase,
    PromotionClaim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurableCredentialStatus {
    Active,
    Disputed,
    Refunded,
    Revoked,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableAcquisitionRecord {
    pub record_type: DurableAcquisitionKind,
    pub game_coordinate: String,
    pub listing_title: Option<String>,
    pub amount: Option<u64>,
    pub currency: Option<String>,
    pub acquired_at: u64,
    pub status: DurableCredentialStatus,
    pub record_id: String,
    pub validation_error: Option<String>,
    pub campaign_id: Option<String>,
    #[serde(default)]
    pub verification: Option<arcadestr_core::receipt_sync_contract::ReceiptVerification>,
}

impl AcquisitionPolicy {
    pub fn allows_access_at(&self, now: u64) -> bool {
        match self {
            Self::Gated => false,
            Self::Public => true,
            Self::TimedAccess { starts_at, ends_at } => *starts_at <= now && now < *ends_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CampaignPointer {
    pub root_event_id: String,
    pub relay_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorePageListingRef {
    pub listing_coordinate: String,
    pub listing_event_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorePageEnrichmentRequest {
    pub generation: u64,
    pub listings: Vec<StorePageListingRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorePageCardPresentation {
    pub listing_coordinate: String,
    pub store_page_coordinate: String,
    pub event_id: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub capsule_url: Option<String>,
    pub hero_url: Option<String>,
    pub genres: Vec<String>,
    pub features: Vec<String>,
    pub release_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "presentation", rename_all = "snake_case")]
pub enum StorePageEnrichmentState {
    Enriched(StorePageCardPresentation),
    NotAssociated,
    NotFound,
    Invalid,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorePageEnrichmentResult {
    pub listing_coordinate: String,
    pub listing_event_id: String,
    pub state: StorePageEnrichmentState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorePageBatchEnrichment {
    pub generation: u64,
    pub cached: Vec<StorePageEnrichmentResult>,
    pub refreshed: Vec<StorePageEnrichmentResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeStorePageHtml(String);

impl SafeStorePageHtml {
    pub(crate) fn from_backend(value: String) -> Self {
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePageMedia {
    pub id: String,
    pub media_type: String,
    pub role: String,
    pub url: String,
    pub thumbnail_url: Option<String>,
    pub alt: Option<String>,
    pub caption: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePageDetailSection {
    pub id: String,
    pub heading: String,
    pub body_html: SafeStorePageHtml,
    pub media_id: Option<String>,
    pub layout: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePageLanguage {
    pub code: String,
    pub interface: bool,
    pub audio: bool,
    pub subtitles: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePageRequirementTier {
    pub os: Option<String>,
    pub processor: Option<String>,
    pub memory: Option<String>,
    pub graphics: Option<String>,
    pub storage: Option<String>,
    pub additional: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePagePlatformRequirements {
    pub platform: String,
    pub minimum: Option<StorePageRequirementTier>,
    pub recommended: Option<StorePageRequirementTier>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePageAccessibility {
    pub feature: String,
    pub supported: bool,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StorePageLinks {
    pub website: Option<String>,
    pub support: Option<String>,
    pub documentation: Option<String>,
    pub source: Option<String>,
    pub community: Option<String>,
    pub privacy_policy: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameDetailPresentation {
    pub listing_coordinate: String,
    pub listing_event_id: String,
    pub store_page_coordinate: String,
    pub event_id: String,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub description_html: Option<SafeStorePageHtml>,
    pub media: Vec<StorePageMedia>,
    pub sections: Vec<StorePageDetailSection>,
    pub genres: Vec<String>,
    pub features: Vec<String>,
    pub languages: Vec<StorePageLanguage>,
    pub requirements: Vec<StorePagePlatformRequirements>,
    pub accessibility: Vec<StorePageAccessibility>,
    pub links: StorePageLinks,
    pub developer: Option<String>,
    pub publisher: Option<String>,
    pub release_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorePageDetailState {
    Enriched(GameDetailPresentation),
    NotAssociated,
    NotFound,
    Invalid,
    Unsupported,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePageDetailEnrichment {
    pub generation: u64,
    pub listing_event_current: bool,
    pub cached: Option<GameDetailPresentation>,
    pub refreshed: StorePageDetailState,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GameDetailCommerce {
    pub listing_coordinate: String,
    pub price_sats: u64,
    pub acquisition: AcquisitionPolicy,
    pub owned: bool,
    pub platforms: Vec<String>,
    pub version: Option<String>,
    pub distribution_available: bool,
    /// Per-platform builds, each with its own file fingerprint.
    pub artifacts: Vec<arcadestr_core::marketplace_discovery::ListingArtifactSummary>,
}

/// A game (or any digital product) available in the marketplace.
///
/// This type is the shared currency between the Tauri backend and the Leptos
/// frontend. It is always serialised/deserialised as JSON across the IPC
/// bridge, so every field must be `serde`-compatible.
///
/// Fields that have no equivalent in the source event are left at their
/// `Default` values and may be enriched by later lookups (e.g. `lud16`
/// comes from the merchant's NIP-01 profile, not the product event itself).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GameListing {
    // ── Identity ──────────────────────────────────────────────────────────────
    /// Product UUID — the `d` tag value; uniquely identifies this listing
    /// within the publisher's event stream.
    pub id: String,

    /// Which event kind produced this listing.
    #[serde(default)]
    pub source: ListingSource,

    // ── Core metadata ─────────────────────────────────────────────────────────
    pub title: String,
    pub description: String,

    /// Image URLs for screenshots / cover art (from NIP-15 `images` array).
    #[serde(default)]
    pub images: Vec<String>,

    /// The first `images` entry, or a URL found in `specs["download_url"]`.
    /// Kept for backwards compatibility with UI components that expect a
    /// single `download_url` field. May be empty.
    #[serde(default)]
    pub download_url: String,

    // ── Pricing ───────────────────────────────────────────────────────────────
    /// Raw price in the stall's declared currency (e.g. `9.99` USD or
    /// `21000` SATS). Use this + `currency` for display.
    #[serde(default)]
    pub price: f64,

    /// Currency code as declared by the merchant (e.g. `"SATS"`, `"USD"`).
    #[serde(default)]
    pub currency: String,

    /// Best-effort satoshi equivalent, used by the existing buy/zap flow.
    /// Set to `price as u64` when `currency` is `"SATS"` or `"SAT"`;
    /// otherwise `0` until a conversion rate is available.
    #[serde(default)]
    pub price_sats: u64,

    // ── Stock ─────────────────────────────────────────────────────────────────
    /// Available units. `None` = unlimited (typical for digital downloads).
    #[serde(default)]
    pub quantity: Option<u64>,

    // ── Taxonomy ──────────────────────────────────────────────────────────────
    /// Categories from the product's `t` tags.
    #[serde(default)]
    pub tags: Vec<String>,

    // ── Specs ─────────────────────────────────────────────────────────────────
    /// Arbitrary key→value product attributes (NIP-15 `specs` array).
    /// Example: `[("os", "Linux"), ("download_url", "https://...")]`.
    #[serde(default)]
    pub specs: Vec<(String, String)>,

    // ── Publisher / stall ─────────────────────────────────────────────────────
    /// Bech32 `npub` of the merchant who published this product.
    pub publisher_npub: String,

    /// UUID of the stall this product belongs to.
    #[serde(default)]
    pub stall_id: String,

    /// Human-readable stall name, populated when the stall event is
    /// fetched alongside the product.
    #[serde(default)]
    pub stall_name: Option<String>,

    /// Lightning address for the buy flow. Empty on initial fetch;
    /// filled in from the merchant's NIP-01 kind-0 profile.
    #[serde(default)]
    pub lud16: String,

    /// Event ID (hex) - set by backend after publishing
    #[serde(default)]
    pub event_id: Option<String>,

    // ── Timestamps ────────────────────────────────────────────────────────────
    pub created_at: u64,

    /// Platform compatibility tags from ["platform", "<os>-<arch>"] event tags.
    /// Examples: "linux-x86_64", "windows-x86_64", "macos-aarch64".
    /// Empty vec means no platform restriction declared by publisher.
    #[serde(default)]
    pub platforms: Vec<String>,

    /// NIP-94 (Kind 1063) event ID if the publisher linked a verifiable
    /// file metadata event. Populated from the ["nip94", "<event-id>"] tag
    /// on the Kind 30402 event. None means no cryptographic delivery link.
    #[serde(default)]
    pub nip94_event_id: Option<String>,

    /// Explicit current access policy from the signed NIP-99 listing.
    #[serde(default)]
    pub acquisition: AcquisitionPolicy,

    /// Advisory campaign root pointers from the signed listing.
    #[serde(default)]
    pub campaigns: Vec<CampaignPointer>,

    /// True when the authenticated user holds a valid NIP-102 Kind:1020
    /// receipt for this listing. Populated server-side in fetch_marketplace;
    /// always false for unauthenticated fetches.
    #[serde(default)]
    pub is_owned: bool,

    /// Original NIP-99 event JSON for debug-only inspection.
    #[cfg(debug_assertions)]
    #[serde(default)]
    pub nip99_raw_event_json: Option<String>,
}

impl GameListing {
    pub fn is_adp_storefront_listing(&self) -> bool {
        self.source == ListingSource::Nip99Listing
            && arcadestr_core::marketplace_discovery::has_adp_distribution_metadata(&self.specs)
    }

    pub fn has_declared_price(&self) -> bool {
        self.price_sats > 0
            || (self.price.is_finite() && self.price > 0.0 && !self.currency.trim().is_empty())
    }

    /// Construct a `GameListing` from a NIP-15 product, optionally enriched
    /// with its parent stall.
    ///
    /// `lud16` is left empty here — callers should fill it once the
    /// merchant's NIP-01 profile has been fetched.
    ///
    /// This constructor lives in `app/src/models.rs` so the frontend can
    /// perform the mapping without an extra IPC round-trip if needed.
    /// On the backend (`desktop/src/main.rs`) the Tauri command calls an
    /// equivalent mapping directly on the `core` types.
    #[cfg(all(not(target_arch = "wasm32"), feature = "native"))]
    pub fn from_nip15(
        product: arcadestr_core::marketplace::Nip15Product,
        stall: Option<&arcadestr_core::marketplace::Nip15Stall>,
    ) -> Self {
        // Prefer an explicit "download_url" spec entry, then fall back to
        // the first image.
        let download_url = product
            .specs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("download_url"))
            .map(|(_, v): &(String, String)| v.clone())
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
            source: ListingSource::Nip15Product,
            title: product.name,
            description: product.description.unwrap_or_default(),
            images: product.images,
            download_url,
            price: product.price,
            currency: product.currency,
            price_sats,
            quantity: product.quantity,
            tags: product.categories,
            specs: product.specs,
            publisher_npub: product.merchant_npub,
            stall_id: product.stall_id,
            stall_name: stall.map(|s| s.name.clone()),
            lud16: String::new(),
            event_id: None,
            created_at: product.created_at,
            platforms: Vec::new(),
            nip94_event_id: None,
            acquisition: crate::models::AcquisitionPolicy::Gated,
            campaigns: Vec::new(),
            is_owned: false,
            #[cfg(debug_assertions)]
            nip99_raw_event_json: None,
        }
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "native"))]
    pub fn from_listing(listing: arcadestr_core::marketplace::Nip99Listing) -> Self {
        let download_url = listing.images.first().cloned().unwrap_or_default();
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
            specs.push((
                "fulfillment_authorization".into(),
                serde_json::json!({
                    "root_event_id": authorization.root_event_id.to_hex(),
                    "fulfillment_pubkey": authorization.fulfillment_pubkey.to_hex(),
                    "relay_hint": authorization.relay_hint,
                })
                .to_string(),
            ));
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

        let parsed_amount = listing
            .price_amount
            .as_deref()
            .and_then(|amount| amount.parse::<f64>().ok())
            .unwrap_or(0.0);

        let currency = listing.price_currency.clone().unwrap_or_default();
        let price_sats =
            if currency.eq_ignore_ascii_case("SATS") || currency.eq_ignore_ascii_case("SAT") {
                parsed_amount as u64
            } else {
                0
            };

        GameListing {
            id: listing.id,
            source: ListingSource::Nip99Listing,
            title: listing.title,
            description: listing.content,
            images: listing.images,
            download_url,
            price: parsed_amount,
            currency,
            price_sats,
            quantity: None,
            tags: listing.tags,
            specs,
            publisher_npub: listing.merchant_npub,
            stall_id: String::new(),
            stall_name: None,
            // The signed listing's own payment address; callers may still
            // fill it from the merchant profile only when the tag is absent.
            lud16: listing.lud16.unwrap_or_default(),
            event_id: Some(listing.event_id),
            created_at: listing.created_at,
            platforms: listing.platforms,
            nip94_event_id: listing.nip94_event_id,
            acquisition: match listing.acquisition {
                arcadestr_core::marketplace::AcquisitionPolicy::Gated => AcquisitionPolicy::Gated,
                arcadestr_core::marketplace::AcquisitionPolicy::Public => AcquisitionPolicy::Public,
                arcadestr_core::marketplace::AcquisitionPolicy::TimedAccess {
                    starts_at,
                    ends_at,
                } => AcquisitionPolicy::TimedAccess { starts_at, ends_at },
            },
            campaigns: listing
                .campaigns
                .into_iter()
                .map(|pointer| CampaignPointer {
                    root_event_id: pointer.root_event_id.to_hex(),
                    relay_hint: pointer.relay_hint,
                })
                .collect(),
            is_owned: false,
            #[cfg(debug_assertions)]
            nip99_raw_event_json: listing.raw_event_json,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformInfo {
    pub os: String,
    pub arch: String,
}

impl PlatformInfo {
    pub fn tag(&self) -> String {
        format!("{}-{}", self.os, self.arch)
    }
}

// ── UserProfile ───────────────────────────────────────────────────────────────
// (unchanged from original)

pub fn npub_fallback_label(npub: &str) -> String {
    let char_count = npub.chars().count();
    if char_count <= 24 {
        return npub.to_string();
    }

    let prefix = npub.chars().take(12).collect::<String>();
    let suffix = npub
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();
    format!("{prefix}...{suffix}")
}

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

impl UserProfile {
    /// Returns true when the profile has user-visible metadata.
    pub fn has_metadata(&self) -> bool {
        self.display_name.is_some()
            || self.name.is_some()
            || self.picture.is_some()
            || self.about.is_some()
            || self.website.is_some()
            || self.nip05.is_some()
            || self.lud16.is_some()
    }

    /// Returns the best available display name, falling back to truncated npub.
    pub fn display(&self) -> String {
        self.display_name
            .clone()
            .or_else(|| self.name.clone())
            .unwrap_or_else(|| npub_fallback_label(&self.npub))
    }
}

// ── ZapRequest / ZapInvoice ───────────────────────────────────────────────────
// (unchanged from original — shown here for context)

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZapRequest {
    /// Backwards compatibility: maps to recipient_npub
    #[serde(alias = "recipient_npub")]
    pub seller_npub: String,
    /// Backwards compatibility: maps to lud16
    #[serde(alias = "lud16")]
    pub seller_lud16: String,
    /// Backwards compatibility: maps to listing_id
    #[serde(alias = "listing_id")]
    pub listing_event_id: String,
    pub amount_sats: u64,
    /// The buyer's npub (from AuthState)
    pub buyer_npub: String,
    /// Relays to include in zap request event
    pub relays: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZapInvoice {
    pub bolt11: String,
    pub amount_sats: u64,
    pub seller_npub: String,
    pub listing_event_id: String,
    pub zap_request_event_id: String,
}

// ── NIP-49 / NIP-05 IPC Models ───────────────────────────────────────────────

/// Request payload for desktop `nip49_import` command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Nip49ImportRequest {
    pub ncryptsec: String,
    pub password: String,
}

/// Response payload for desktop `nip49_export` command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Nip49ExportResult {
    pub npub: String,
    pub ncryptsec: String,
    pub deferred: bool,
    pub message: String,
}

/// Response payload for desktop `verify_nip05` command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Nip05Status {
    pub identifier: String,
    pub normalized_identifier: String,
    pub local_part: String,
    pub domain: String,
    pub verified: bool,
    pub status: String,
    pub message: String,
}

/// Badge definition metadata for NIP-58 display.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BadgeDefinition {
    pub coordinate: String,
    pub issuer_pubkey: String,
    pub badge_id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub image_url: Option<String>,
    pub image_dimensions: Option<String>,
    pub thumb_url: Option<String>,
    pub thumb_dimensions: Option<String>,
    pub relay_url: Option<String>,
    pub event_id: String,
    pub created_at: u64,
}

/// Award event metadata for a badge earned by a profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BadgeAward {
    pub event_id: String,
    pub issuer_pubkey: String,
    pub recipient_pubkey: String,
    pub badge_coordinate: String,
    pub relay_url: Option<String>,
    pub created_at: u64,
}

/// Profile showcase entry linking a badge definition and award.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileBadgeEntry {
    pub definition: BadgeDefinition,
    pub award: BadgeAward,
    pub display_order: usize,
    pub visible: bool,
}

/// Earned badge summary for achievements lists.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EarnedBadgeSummary {
    pub definition: BadgeDefinition,
    pub award: BadgeAward,
    pub visible_on_profile: bool,
}

/// Marketplace view state for navigation.
#[derive(Clone, PartialEq)]
pub enum MarketplaceView {
    Browse,
    Publish,
    Detail(GameListing),
    Profile,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_info_tag_joins_os_and_arch() {
        let platform = PlatformInfo {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
        };

        assert_eq!(platform.tag(), "linux-x86_64");
    }

    #[test]
    fn game_listing_deserializes_missing_platform_metadata_as_defaults() {
        let json = serde_json::json!({
            "id": "listing-id",
            "title": "Listing",
            "description": "Description",
            "publisher_npub": "npub1publisher",
            "created_at": 1
        });

        let listing: GameListing = serde_json::from_value(json)
            .expect("missing platform metadata must deserialize with defaults");

        assert!(listing.platforms.is_empty());
        assert_eq!(listing.nip94_event_id, None);
        assert!(!listing.is_owned);
    }

    #[test]
    fn user_profile_has_metadata_when_identity_fields_are_present() {
        let empty = UserProfile {
            npub: "npub1example".to_string(),
            ..Default::default()
        };
        let named = UserProfile {
            npub: "npub1example".to_string(),
            display_name: Some("Alice".to_string()),
            ..Default::default()
        };
        let pictured = UserProfile {
            npub: "npub1example".to_string(),
            picture: Some("https://example.com/alice.png".to_string()),
            ..Default::default()
        };

        assert!(!empty.has_metadata());
        assert!(named.has_metadata());
        assert!(pictured.has_metadata());
    }

    #[test]
    fn user_profile_display_falls_back_to_abbreviated_npub() {
        let profile = UserProfile {
            npub: "npub1vcq8nv3l2wcjdecvyk0xhqacdwa505fqn6zpqwmwpd6syj3d9l".to_string(),
            ..Default::default()
        };

        assert_eq!(profile.display(), "npub1vcq8nv3...6syj3d9l");
    }

    #[test]
    fn npub_fallback_label_keeps_short_values_unchanged() {
        assert_eq!(npub_fallback_label("npub1short"), "npub1short");
    }

    #[test]
    fn earned_badge_summary_serializes_expected_field_names() {
        let summary = EarnedBadgeSummary {
            definition: BadgeDefinition {
                coordinate: "30009:issuer:badge-id".to_string(),
                issuer_pubkey: "issuer".to_string(),
                badge_id: "badge-id".to_string(),
                name: Some("Badge Name".to_string()),
                description: Some("Badge Description".to_string()),
                image_url: Some("https://example.com/image.png".to_string()),
                image_dimensions: Some("1024x1024".to_string()),
                thumb_url: Some("https://example.com/thumb.png".to_string()),
                thumb_dimensions: Some("128x128".to_string()),
                relay_url: Some("wss://relay.example.com".to_string()),
                event_id: "event-id".to_string(),
                created_at: 1,
            },
            award: BadgeAward {
                event_id: "award-event-id".to_string(),
                issuer_pubkey: "issuer".to_string(),
                recipient_pubkey: "recipient".to_string(),
                badge_coordinate: "30009:issuer:badge-id".to_string(),
                relay_url: Some("wss://relay.example.com".to_string()),
                created_at: 2,
            },
            visible_on_profile: true,
        };

        let value = serde_json::to_value(summary).expect("earned badge summary must serialize");
        assert!(value.get("visible_on_profile").is_some());
        assert!(value.get("definition").is_some());
        assert!(value.get("award").is_some());
    }

    #[cfg(feature = "native")]
    #[test]
    fn backend_nip99_listing_deserializes_with_nip99_source() {
        // Arrange
        let backend_listing = arcadestr_core::nostr::GameListing::from_listing(
            arcadestr_core::marketplace::Nip99Listing {
                event_id: "event-id".to_string(),
                id: "listing-source".to_string(),
                title: "Source Listing".to_string(),
                content: "Listing content".to_string(),
                summary: Some("Short summary".to_string()),
                published_at: Some(1_710_000_000),
                location: Some("Remote".to_string()),
                price_amount: Some("2100".to_string()),
                price_currency: Some("SATS".to_string()),
                price_frequency: None,
                images: vec!["https://example.com/image.png".to_string()],
                geohash: None,
                tags: vec!["game".to_string()],
                platforms: Vec::new(),
                nip94_event_id: None,
                servers: vec!["https://dist.example.com".to_string()],
                accepted_terms: Vec::new(),
                malformed_accepted_terms_tags: Vec::new(),
                file_hash: Some("abc123".to_string()),
                version: Some("1.4.2".to_string()),
                fulfillment_authorizations: Vec::new(),
                malformed_fulfillment_authorization_tags: Vec::new(),
                acquisition: arcadestr_core::marketplace::AcquisitionPolicy::Gated,
                campaigns: Vec::new(),
                status: Some("active".to_string()),
                lud16: None,
                #[cfg(debug_assertions)]
                raw_event_json: Some(r#"{"kind":30402}"#.to_string()),
                merchant_npub: "npub1seller".to_string(),
                created_at: 1_710_000_001,
            },
        );
        let ipc_value = serde_json::to_value(backend_listing).expect("backend listing serializes");

        // Act
        let frontend_listing: GameListing =
            serde_json::from_value(ipc_value).expect("frontend listing deserializes");

        // Assert
        assert_eq!(frontend_listing.source, ListingSource::Nip99Listing);
        assert_eq!(frontend_listing.event_id.as_deref(), Some("event-id"));
        assert!(frontend_listing
            .specs
            .contains(&("version".to_string(), "1.4.2".to_string())));
        assert!(frontend_listing
            .specs
            .contains(&("server".to_string(), "https://dist.example.com".to_string())));
    }

    #[cfg(feature = "native")]
    #[test]
    fn native_listing_mapping_preserves_split_terms() {
        let operator = "a".repeat(64);
        let terms = "b".repeat(64);
        let source:arcadestr_core::marketplace::Nip99Listing=serde_json::from_value(serde_json::json!({
            "event_id":"event","id":"split","title":"Split checkout","content":"", "images":[],"tags":[],
            "merchant_npub":"npub1seller","created_at":100,
            "accepted_terms":[{"operator_pubkey":operator,"terms_event_id":terms}],
            "malformed_accepted_terms_tags":[["adp_terms","invalid"]]
        })).expect("test listing");
        let mapped = GameListing::from_listing(source);
        assert!(mapped
            .specs
            .contains(&(format!("adp_terms:{}", operator), terms)));
        assert!(mapped
            .specs
            .contains(&("malformed_adp_terms".into(), "1".into())));
    }

    #[cfg(feature = "native")]
    #[test]
    fn native_listing_mapping_keeps_the_signed_lud16() {
        let source: arcadestr_core::marketplace::Nip99Listing =
            serde_json::from_value(serde_json::json!({
                "event_id":"event","id":"paid","title":"Paid","content":"","images":[],"tags":[],
                "merchant_npub":"npub1seller","created_at":100,"lud16":"dev@example.com"
            }))
            .expect("test listing");
        assert_eq!(GameListing::from_listing(source).lud16, "dev@example.com");
    }
}
