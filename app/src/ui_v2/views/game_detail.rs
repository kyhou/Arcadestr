use std::cell::RefCell;
use std::rc::Rc;

use arcadestr_core::install_contract::InstallCommandError;
use leptos::prelude::*;
use send_wrapper::SendWrapper;
use wasm_bindgen_futures::spawn_local;

use crate::models::{
    npub_fallback_label, AcquisitionPolicy, GameDetailCommerce, GameDetailPresentation,
    GameListing, ListingSource, PlatformInfo, StorePageDetailState, StorePageListingRef,
    UserProfile,
};
use crate::store::try_use_profile_store;
use crate::tauri_bridge::{
    invoke_add_game_to_library, invoke_check_game_updates, invoke_claim_entitlement,
    invoke_discover_campaigns, invoke_enrich_store_page_detail, invoke_get_installed_games,
    invoke_get_listing_ownership, invoke_get_platform_info, invoke_install_game,
    invoke_is_game_in_library, invoke_list_retained_packages, invoke_next_split_invoice,
    invoke_pay_purchase_leg, invoke_settlement_history, invoke_start_split_purchase,
    invoke_submit_split_payment, listen_install_progress, GameUpdateStatus,
};
use crate::tauri_bridge::{
    CampaignPointerInput, ClaimEntitlementRequest, DiscoverCampaignsRequest, DiscoveredCampaign,
    InstallProgressPayload, InstallProgressPhase, InstalledGame, PayPurchaseLegRequest,
    SplitQuoteRequest, StartSplitPurchaseRequest, SubmitSplitPaymentRequest,
};
use crate::ui_v2::components::{
    artwork_state_from_url, ArtworkRole, Dialog, DialogCloseAction, DialogCloseButtonPolicy,
    DialogClosePolicy, DialogCloseRequest, DialogDismissal, DialogSourcePolicy, DialogWidth,
    GameArtwork, InstallationLauncher, StatusChip, StatusChipSize, StatusChipVariant,
    StorePageRichDetail,
};
use crate::ui_v2::views::browse_games::listing_categories;
use crate::ui_v2::views::use_fallback_cover;
use crate::{invoke_fetch_profile, AuthContext};

type InstallProgressCleanup = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
enum InstallFlowState {
    Preparing,
    Downloading { bytes: u64, total: Option<u64> },
    Verifying,
    Installing,
    Completing,
    Installed,
    Failed(InstallFailurePresentation),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InstallFailurePresentation {
    title: &'static str,
    message: &'static str,
    retryable: bool,
}

/// The declared dismissal contract for the install dialog.
///
/// The current installer offers no cancellation, so while an attempt is active
/// nothing dismisses the dialog and the close control says why.
fn install_close_contract() -> (DialogClosePolicy, DialogDismissal) {
    (
        DialogClosePolicy::BlockedWhileBusy,
        DialogDismissal {
            escape: DialogSourcePolicy::Allowed,
            backdrop: DialogSourcePolicy::Ignored,
            close_button: DialogCloseButtonPolicy::DisabledWhileBusy,
        },
    )
}

impl InstallFlowState {
    /// Overline shown above the dialog title.
    fn kicker(&self) -> &'static str {
        match self {
            Self::Preparing => "Install preparation",
            Self::Downloading { .. } => "Package download",
            Self::Verifying => "Integrity check",
            Self::Installing | Self::Completing => "Local installation",
            Self::Installed => "Installation complete",
            Self::Failed(_) => "Installation failed",
        }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::Preparing => "Preparing download",
            Self::Downloading { .. } => "Downloading artifact",
            Self::Verifying => "Verifying package integrity",
            Self::Installing => "Installing game",
            Self::Completing => "Completing installation",
            Self::Installed => "Game installed",
            Self::Failed(failure) => failure.title,
        }
    }
}

fn install_flow_from_progress(payload: &InstallProgressPayload) -> InstallFlowState {
    match payload.phase {
        InstallProgressPhase::Preparing => InstallFlowState::Preparing,
        InstallProgressPhase::Downloading => InstallFlowState::Downloading {
            bytes: payload.bytes,
            total: payload.total,
        },
        InstallProgressPhase::Verifying => InstallFlowState::Verifying,
        InstallProgressPhase::Installing => InstallFlowState::Installing,
        // The command result, not this advisory event, authoritatively marks
        // the game installed and refreshes device state.
        InstallProgressPhase::Complete => InstallFlowState::Completing,
    }
}

fn download_progress_percent(bytes: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|total| *total > 0)?;
    Some(((bytes.min(total) as u128 * 100) / total as u128) as u8)
}

fn format_download_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let bytes = bytes as f64;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes / GIB)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes / KIB)
    } else {
        format!("{} B", bytes as u64)
    }
}

fn install_command_failure_presentation(error: &InstallCommandError) -> InstallFailurePresentation {
    match error {
        InstallCommandError::CompressionRatioExceeded => InstallFailurePresentation {
            title: "Package rejected for safety",
            message: "The package was rejected because its decompression ratio exceeds safety limits. It was not installed.",
            retryable: false,
        },
        InstallCommandError::Other { message } => install_failure_presentation(message),
    }
}

/// Download failures carry a stable `code:` prefix from the desktop installer.
/// They are classified before the free-text heuristics below, whose keywords
/// also occur inside these messages.
fn download_failure_presentation(normalized: &str) -> Option<InstallFailurePresentation> {
    let (code, _) = normalized.split_once(':')?;
    let (title, message, retryable) = match code {
        "download_signer" => (
            "Signer did not respond",
            "Your signer did not respond, so no download request was sent. Reconnect your remote signer, then retry.",
            true,
        ),
        "download_auth_rejected" => (
            "Download authentication rejected",
            "The download server rejected this account's authentication proof, so installation did not begin.",
            true,
        ),
        "download_forbidden" => (
            "Installation authorization failed",
            "The download server found no current access for this account, so installation did not begin.",
            true,
        ),
        "download_distribution" => (
            "Server no longer distributes this game",
            "The download server is not named by the current listing. Refresh the store page, then retry.",
            true,
        ),
        "download_not_found" => (
            "Package not found on the server",
            "The download server does not host the artifact this listing declares. Contact the publisher if this persists.",
            true,
        ),
        "download_unavailable" => (
            "Download source unavailable",
            "The download server could not confirm the current listing right now. Retry in a moment.",
            true,
        ),
        "download_transport" => (
            "Download source unreachable",
            "The download server could not be reached or the transfer was interrupted. Check the connection, then retry.",
            true,
        ),
        "download_server_error" => (
            "Download server error",
            "The download server returned an unexpected response. Retry later or contact the server operator.",
            true,
        ),
        _ => return None,
    };
    Some(InstallFailurePresentation {
        title,
        message,
        retryable,
    })
}

fn install_failure_presentation(error: &str) -> InstallFailurePresentation {
    let normalized = error.to_lowercase();
    if let Some(presentation) = download_failure_presentation(&normalized) {
        return presentation;
    }
    if normalized.starts_with("archive_policy:") {
        InstallFailurePresentation {
            title: "Package exceeds safety limits",
            message: "The package was rejected because it exceeds archive safety or size limits. It was not installed. Contact the publisher for a compatible package.",
            retryable: false,
        }
    } else if normalized.contains("insufficient_storage")
        || normalized.contains("insufficient storage")
        || normalized.contains("no space left")
    {
        InstallFailurePresentation {
            title: "Not enough storage",
            message: "Free device storage, then retry the installation. No successful installation was recorded.",
            retryable: true,
        }
    } else if normalized.contains("too many open files")
        || normalized.contains("file descriptor limit")
    {
        InstallFailurePresentation {
            title: "Installer resource limit reached",
            message: "This Arcadestr build ran out of local file handles while unpacking the package. Update Arcadestr before retrying.",
            retryable: false,
        }
    } else if normalized.contains("hash")
        || normalized.contains("integrity")
        || normalized.contains("mismatch")
        || normalized.contains("quarantine")
    {
        InstallFailurePresentation {
            title: "Integrity verification failed",
            message: "The downloaded artifact was rejected and is not installed.",
            retryable: true,
        }
    } else if normalized.contains("not authenticated")
        || normalized.contains("authorization")
        || normalized.contains("ownership")
        || normalized.contains("entitlement")
        || normalized.contains("unauthorized")
    {
        InstallFailurePresentation {
            title: "Installation authorization failed",
            message: "Current access could not be verified, so installation did not begin.",
            retryable: true,
        }
    } else if normalized.contains("platform") || normalized.contains("unsupported") {
        InstallFailurePresentation {
            title: "Artifact is not compatible",
            message: "The available artifact does not support this device.",
            retryable: false,
        }
    } else {
        InstallFailurePresentation {
            title: "Installation could not finish",
            message: "The game was not installed successfully. Retry when the source is available.",
            retryable: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DetailOperation {
    #[default]
    Idle,
    RequestingInvoice,
    PayingWallet,
    ConfirmingPurchase,
    Claiming,
    AddingToLibrary,
    Installing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrimaryAction {
    CheckingOwnership,
    CheckingInstallation,
    Buy,
    Claim,
    Download,
    Install,
    PlayGame,
    Installed,
    Incompatible,
    UnsupportedWeb,
    TimedUpcoming,
    TimedExpired,
    SignIn,
    NoPaymentAddress,
    Unavailable,
    LocalStateUnavailable,
    Busy(DetailOperation),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalGameState {
    Loading,
    Unavailable,
    NotInstalled { exact_package_cached: bool },
    Installed { launchable: bool },
}

impl LocalGameState {
    /// For acquisition decisions an installed copy counts as already present
    /// on the device (no download is needed), never as account access.
    fn filter_installed(self, needs_acquisition: bool) -> Self {
        match self {
            LocalGameState::Installed { .. } if needs_acquisition => LocalGameState::NotInstalled {
                exact_package_cached: false,
            },
            state => state,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DetailCompatibility {
    Compatible,
    Incompatible,
    /// The listing carries no `platform` tag. Core refuses to resolve an
    /// install plan for it, so no amount of platform detection can help.
    NoPlatformDeclared,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PrimaryActionDecision {
    action: PrimaryAction,
    label: &'static str,
    explanation: &'static str,
    enabled: bool,
}

fn operation_blocks_dispatch(operation: DetailOperation) -> bool {
    operation != DetailOperation::Idle
}

fn install_retry_allowed(action: PrimaryAction) -> bool {
    matches!(action, PrimaryAction::Download | PrimaryAction::Install)
}

/// Check & Update is offered only where the installed copy needs no further
/// acquisition by the active account (owned, public or active timed access).
fn update_requires_no_acquisition(action: PrimaryAction) -> bool {
    matches!(action, PrimaryAction::PlayGame | PrimaryAction::Installed)
}

fn account_response_is_current(active_account: Option<&str>, initiating_account: &str) -> bool {
    active_account == Some(initiating_account)
}

fn active_campaign(campaigns: &[DiscoveredCampaign]) -> Option<DiscoveredCampaign> {
    campaigns
        .iter()
        .find(|campaign| campaign.classification == "active")
        .cloned()
}

fn split_settlement_enabled(listing: &GameListing) -> bool {
    listing
        .specs
        .iter()
        .any(|(key, _)| key.starts_with("adp_terms:"))
}

fn missing_legacy_payment_address(listing: &GameListing) -> bool {
    !split_settlement_enabled(listing)
}

fn select_primary_action(
    listing: &GameListing,
    owned: bool,
    local_state: LocalGameState,
    ownership_loading: bool,
    campaigns: &[DiscoveredCampaign],
    campaign_pending: bool,
    compatibility: DetailCompatibility,
    operation: DetailOperation,
    standalone_web: bool,
    authenticated: bool,
    now: u64,
) -> PrimaryActionDecision {
    if operation_blocks_dispatch(operation) {
        let label = match operation {
            DetailOperation::RequestingInvoice => "Requesting invoice...",
            DetailOperation::PayingWallet => "Paying invoice...",
            DetailOperation::ConfirmingPurchase => "Recording ownership...",
            DetailOperation::Claiming => "Claiming access...",
            DetailOperation::AddingToLibrary => "Adding to library...",
            DetailOperation::Installing => "Preparing installation...",
            DetailOperation::Idle => "Working...",
        };
        return PrimaryActionDecision {
            action: PrimaryAction::Busy(operation),
            label,
            explanation: "Please wait for the current operation to finish.",
            enabled: false,
        };
    }
    // Installation is device-local; access is per account. An installed copy
    // only replaces the acquisition action when this account needs none.
    let needs_acquisition = !owned
        && match listing.acquisition {
            AcquisitionPolicy::Public => false,
            AcquisitionPolicy::TimedAccess { starts_at, ends_at } => {
                now < starts_at || now >= ends_at
            }
            AcquisitionPolicy::Gated => true,
        };
    if matches!(local_state, LocalGameState::Installed { .. })
        && needs_acquisition
        && ownership_loading
    {
        return PrimaryActionDecision {
            action: PrimaryAction::CheckingOwnership,
            label: "Checking ownership...",
            explanation: "Checking durable access for the active account.",
            enabled: false,
        };
    }
    if let LocalGameState::Installed { launchable } =
        local_state.filter_installed(needs_acquisition)
    {
        return if launchable {
            PrimaryActionDecision {
                action: PrimaryAction::PlayGame,
                label: "Play Game",
                explanation: "Launch the installed game on this device.",
                enabled: true,
            }
        } else {
            PrimaryActionDecision {
                action: PrimaryAction::Installed,
                label: "Installed, unavailable",
                explanation: "No installed game launch profile is available on this device.",
                enabled: false,
            }
        };
    }
    if local_state == LocalGameState::Loading {
        return PrimaryActionDecision {
            action: PrimaryAction::CheckingInstallation,
            label: "Checking this device...",
            explanation: "Reading local package and installation state.",
            enabled: false,
        };
    }
    if local_state == LocalGameState::Unavailable {
        return PrimaryActionDecision {
            action: PrimaryAction::LocalStateUnavailable,
            label: "Installation status unavailable",
            explanation: "Retry the local device-state lookup before continuing.",
            enabled: false,
        };
    }
    if ownership_loading {
        return PrimaryActionDecision {
            action: PrimaryAction::CheckingOwnership,
            label: "Checking ownership...",
            explanation: "Checking durable access for the active account.",
            enabled: false,
        };
    }
    if standalone_web {
        return PrimaryActionDecision {
            action: PrimaryAction::UnsupportedWeb,
            label: "Desktop app required",
            explanation:
                "Purchases, claims, and native installation are available in the desktop app.",
            enabled: false,
        };
    }
    if compatibility == DetailCompatibility::Incompatible {
        return PrimaryActionDecision {
            action: PrimaryAction::Incompatible,
            label: "Not compatible",
            explanation: "This build does not support the detected platform.",
            enabled: false,
        };
    }
    if compatibility == DetailCompatibility::NoPlatformDeclared {
        return PrimaryActionDecision {
            action: PrimaryAction::Incompatible,
            label: "Not installable",
            explanation: "The publisher has not declared a platform for this build, so it cannot be installed.",
            enabled: false,
        };
    }
    if compatibility == DetailCompatibility::Unknown {
        return PrimaryActionDecision {
            action: PrimaryAction::Incompatible,
            label: "Compatibility unknown",
            explanation: "Platform detection must complete before this build can be installed.",
            enabled: false,
        };
    }
    if !owned && campaign_pending {
        return PrimaryActionDecision {
            action: PrimaryAction::Unavailable,
            label: "Checking offers...",
            explanation: "Checking signed campaign events before choosing an access path.",
            enabled: false,
        };
    }
    if !owned
        && matches!(listing.acquisition, AcquisitionPolicy::Gated)
        && listing.has_declared_price()
        && listing.price_sats == 0
    {
        return PrimaryActionDecision {
            action: PrimaryAction::Unavailable,
            label: "Purchase unavailable",
            explanation: "This checkout supports SATS-priced listings only.",
            enabled: false,
        };
    }

    let exact_package_cached = matches!(
        local_state,
        LocalGameState::NotInstalled {
            exact_package_cached: true
        }
    );
    let acquisition_action = if exact_package_cached {
        PrimaryAction::Install
    } else {
        PrimaryAction::Download
    };
    let desired = if owned {
        acquisition_action
    } else if active_campaign(campaigns).is_some() {
        PrimaryAction::Claim
    } else {
        match listing.acquisition {
            AcquisitionPolicy::Public => acquisition_action,
            AcquisitionPolicy::TimedAccess { starts_at, .. } if now < starts_at => {
                PrimaryAction::TimedUpcoming
            }
            AcquisitionPolicy::TimedAccess { ends_at, .. } if now >= ends_at => {
                PrimaryAction::TimedExpired
            }
            AcquisitionPolicy::TimedAccess { .. } => acquisition_action,
            AcquisitionPolicy::Gated
                if listing.price_sats > 0 && missing_legacy_payment_address(listing) =>
            {
                PrimaryAction::NoPaymentAddress
            }
            AcquisitionPolicy::Gated if listing.price_sats > 0 => PrimaryAction::Buy,
            AcquisitionPolicy::Gated => PrimaryAction::Unavailable,
        }
    };

    if !authenticated
        && matches!(
            desired,
            PrimaryAction::Buy
                | PrimaryAction::Claim
                | PrimaryAction::Download
                | PrimaryAction::Install
        )
    {
        return PrimaryActionDecision {
            action: PrimaryAction::SignIn,
            label: "Sign in required",
            explanation: "Sign in before purchasing, claiming, or installing this game.",
            enabled: false,
        };
    }

    match desired {
        PrimaryAction::Buy => PrimaryActionDecision {
            action: desired,
            label: "Buy with Lightning",
            explanation: "Payment is confirmed before durable ownership is recorded.",
            enabled: true,
        },
        PrimaryAction::Claim => PrimaryActionDecision {
            action: desired,
            label: "Claim and keep",
            explanation:
                "Claim during the active promotion to add permanent access to this account.",
            enabled: true,
        },
        PrimaryAction::Download | PrimaryAction::Install => PrimaryActionDecision {
            action: desired,
            label: if matches!(listing.acquisition, AcquisitionPolicy::TimedAccess { .. }) && !owned
            {
                if desired == PrimaryAction::Download {
                    "Download while available"
                } else {
                    "Install while available"
                }
            } else if desired == PrimaryAction::Download {
                "Download"
            } else {
                "Install"
            },
            explanation: if desired == PrimaryAction::Install {
                "Verifies and installs the package already downloaded on this device."
            } else if matches!(listing.acquisition, AcquisitionPolicy::Public) {
                "Downloads, verifies, and installs the current package on this device."
            } else if owned {
                "Ownership is confirmed before the package is downloaded, verified, and installed."
            } else {
                "Access depends on the listing's current public or timed policy."
            },
            enabled: true,
        },
        PrimaryAction::TimedUpcoming => PrimaryActionDecision {
            action: desired,
            label: "Access not started",
            explanation: "Timed access begins at the publisher's configured start time.",
            enabled: false,
        },
        PrimaryAction::TimedExpired => PrimaryActionDecision {
            action: desired,
            label: "Access ended",
            explanation: "The timed-access interval has expired and did not create ownership.",
            enabled: false,
        },
        PrimaryAction::NoPaymentAddress => PrimaryActionDecision {
            action: desired,
            label: "Purchase unavailable",
            explanation: "This listing does not offer managed paid checkout.",
            enabled: false,
        },
        PrimaryAction::Unavailable => PrimaryActionDecision {
            action: desired,
            label: "Access unavailable",
            explanation: "This listing has no current purchase or ungated access path.",
            enabled: false,
        },
        action => PrimaryActionDecision {
            action,
            label: "Unavailable",
            explanation: "No action is currently available.",
            enabled: false,
        },
    }
}

/// Resume the loaded quote only while it can still be paid. An expired quote
/// goes back through purchase creation, where the backend supersedes it only
/// if nothing was dispatched and otherwise requires recovery first.
fn should_resume_split_quote(payment_expires_at: Option<u64>, now: u64) -> bool {
    payment_expires_at.is_none_or(|expires_at| now < expires_at)
}

fn current_unix_secs() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        (js_sys::Date::now() / 1000.0) as u64
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default()
    }
}

fn game_coordinate(listing: &GameListing) -> Option<String> {
    use nostr::nips::nip19::FromBech32;

    nostr::PublicKey::from_bech32(&listing.publisher_npub)
        .ok()
        .map(|publisher| format!("30402:{}:{}", publisher.to_hex(), listing.id))
}

fn show_add_to_library(
    listing: &GameListing,
    authenticated: bool,
    standalone_web: bool,
    has_coordinate: bool,
    loading: bool,
    saved: bool,
    owned: bool,
) -> bool {
    matches!(listing.acquisition, AcquisitionPolicy::Public)
        && authenticated
        && !standalone_web
        && has_coordinate
        && !loading
        && !saved
        && !owned
}

fn format_date(ts: u64) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let date = js_sys::Date::new(&(ts as f64 * 1000.0).into());
        let year = date.get_full_year();
        let month = date.get_month() + 1;
        let day = date.get_date();
        format!("{month:02}/{day:02}/{year}")
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let years_since_epoch = ts / 31_556_952;
        let year = 1970 + years_since_epoch;
        year.to_string()
    }
}

fn format_timestamp(ts: u64) -> String {
    format!("Release date: {}", format_date(ts))
}

fn valid_image_urls(images: &[String]) -> Vec<String> {
    let mut valid = Vec::new();
    for candidate in images {
        let trimmed = candidate.trim();
        let Some(parsed) = url::Url::parse(trimmed).ok() else {
            continue;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            continue;
        }
        let Some(host) = parsed.host_str() else {
            continue;
        };
        if host == "example"
            || host.ends_with(".example")
            || host == "example.com"
            || host.ends_with(".example.com")
        {
            continue;
        }
        if !valid.iter().any(|url| url == trimmed) {
            valid.push(trimmed.to_string());
        }
    }
    valid
}

fn seller_display(profile: Option<&UserProfile>, listing: &GameListing) -> String {
    profile
        .map(UserProfile::display)
        .filter(|display| !display.trim().is_empty())
        .or_else(|| {
            listing
                .stall_name
                .clone()
                .filter(|name| !name.trim().is_empty())
        })
        .unwrap_or_else(|| npub_fallback_label(&listing.publisher_npub))
}

fn listing_compatibility(
    listing: &GameListing,
    platform: Option<&PlatformInfo>,
) -> DetailCompatibility {
    if listing.platforms.is_empty() {
        DetailCompatibility::NoPlatformDeclared
    } else if let Some(platform) = platform {
        let host = arcadestr_core::distribution::PlatformTarget {
            os: arcadestr_core::distribution::normalize_os(&platform.os)
                .unwrap_or_else(|| platform.os.clone()),
            arch: arcadestr_core::distribution::normalize_arch(&platform.arch)
                .unwrap_or_else(|| platform.arch.clone()),
        };
        if listing.platforms.iter().any(|tag| {
            arcadestr_core::distribution::parse_platform_tag(tag).as_ref() == Some(&host)
        }) {
            DetailCompatibility::Compatible
        } else {
            DetailCompatibility::Incompatible
        }
    } else {
        DetailCompatibility::Unknown
    }
}

fn technical_fields(listing: &GameListing) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    if !listing.platforms.is_empty() {
        fields.push((
            "Supported platforms".to_string(),
            listing.platforms.join(", "),
        ));
    }
    for artifact in arcadestr_core::marketplace_discovery::artifacts_from_specs(&listing.specs) {
        let targets = if artifact.targets.is_empty() {
            artifact.id.clone()
        } else {
            artifact.targets.join(", ")
        };
        fields.push((
            format!("Build for {targets}"),
            format!("{} · SHA-256 {}", artifact.format, artifact.digest),
        ));
    }
    for (key, label) in [("version", "Version"), ("server", "Distribution provider")] {
        if let Some((_, value)) = listing.specs.iter().find(|(spec_key, value)| {
            spec_key.eq_ignore_ascii_case(key) && !value.trim().is_empty()
        }) {
            if !fields.iter().any(|(existing, _)| existing == label) {
                fields.push((label.to_string(), value.clone()));
            }
        }
    }
    if let Some(event_id) = listing
        .event_id
        .as_ref()
        .filter(|value| !value.trim().is_empty())
    {
        fields.push(("Listing event".to_string(), event_id.clone()));
    }
    if let Some(event_id) = listing
        .nip94_event_id
        .as_ref()
        .filter(|value| !value.trim().is_empty())
    {
        fields.push(("File metadata event".to_string(), event_id.clone()));
    }
    fields.push(("Listing identifier".to_string(), listing.id.clone()));
    fields.push((
        "Published".to_string(),
        format_timestamp(listing.created_at),
    ));
    fields
}

fn operation_status(operation: DetailOperation) -> &'static str {
    match operation {
        DetailOperation::Idle => "Ready",
        DetailOperation::RequestingInvoice => "Requesting a Lightning invoice...",
        DetailOperation::PayingWallet => "Sending the Lightning payment...",
        DetailOperation::ConfirmingPurchase => "Confirming payment and recording ownership...",
        DetailOperation::Claiming => "Claiming permanent access...",
        DetailOperation::AddingToLibrary => "Adding the game to your library...",
        DetailOperation::Installing => "Downloading and verifying the game artifact...",
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn adp_server_url_from_download_url(download_url: &str) -> Option<String> {
    let marker = "/game/";
    download_url
        .find(marker)
        .and_then(|index| normalize_adp_server_url(&download_url[..index]))
}

fn normalize_adp_server_url(value: &str) -> Option<String> {
    let value = value.trim().trim_end_matches('/');
    let parsed = url::Url::parse(value).ok()?;
    matches!(parsed.scheme(), "http" | "https")
        .then(|| parsed.host_str())
        .flatten()
        .map(|_| value.to_string())
}

fn adp_server_url(specs: &[(String, String)], download_url: &str) -> Option<String> {
    specs
        .iter()
        .filter(|(key, _)| key == "server")
        .find_map(|(_, url)| normalize_adp_server_url(url))
        .or_else(|| adp_server_url_from_download_url(download_url))
}

fn detail_commerce(listing: &GameListing) -> Option<GameDetailCommerce> {
    Some(GameDetailCommerce {
        listing_coordinate: game_coordinate(listing)?,
        price_sats: listing.price_sats,
        acquisition: listing.acquisition.clone(),
        owned: listing.is_owned,
        platforms: listing.platforms.clone(),
        version: listing
            .specs
            .iter()
            .find(|(key, _)| key == "version")
            .map(|(_, value)| value.clone()),
        distribution_available: listing.specs.iter().any(|(key, _)| key == "server"),
        artifacts: arcadestr_core::marketplace_discovery::artifacts_from_specs(&listing.specs),
    })
}

fn detail_response_is_current(
    current_generation: u64,
    requested_generation: u64,
    response_generation: u64,
    coordinate: &str,
    event_id: &str,
    presentation: &GameDetailPresentation,
) -> bool {
    current_generation == requested_generation
        && response_generation == requested_generation
        && presentation.listing_coordinate == coordinate
        && presentation.listing_event_id == event_id
}

/// One line telling the buyer where refunds go; the address itself is
/// managed in Settings.
fn refund_notice(status: &crate::ui_v2::refund_address::RefundAddressStatus) -> String {
    use crate::ui_v2::refund_address::RefundAddressStatus;
    match status {
        RefundAddressStatus::Loading => "Checking your refund address…".into(),
        RefundAddressStatus::Unavailable => {
            "Your saved refund address could not be read. Open Settings to retry.".into()
        }
        RefundAddressStatus::Missing => "Add a refund address in Settings to buy this game.".into(),
        RefundAddressStatus::Ready(address) => format!(
            "Refunds go to {} ({}).",
            address.address,
            address.source.label()
        ),
    }
}

/// Outcome of the latest share action.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ShareState {
    Idle,
    Working,
    /// Copied; the trigger briefly confirms it.
    Copied,
    /// The clipboard refused; the menu shows the text to copy by hand.
    CopyFailed(String),
    Failed(String),
}

/// Which form of the link to copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShareTarget {
    /// `https://arcadestr.com/game/…`, opens Arcadestr.
    Link,
    /// `nostr:naddr…`, opens in whatever Nostr client the OS prefers.
    Nostr,
}

const SHARE_WRAP_ID: &str = "detail-share-wrap";
const SHARE_TRIGGER_ID: &str = "detail-share-trigger";
const SHARE_CONFIRM_MS: u64 = 2000;

fn share_trigger_label(state: &ShareState) -> (&'static str, &'static str) {
    match state {
        ShareState::Working => ("hourglass_empty", "Copying…"),
        ShareState::Copied => ("check", "Copied"),
        _ => ("share", "Share"),
    }
}

/// Starts a clipboard write. Call synchronously from the click handler:
/// WebKit refuses writes that start after the click has been handled.
fn start_clipboard_write(text: &str) -> Option<wasm_bindgen_futures::JsFuture> {
    let window = web_sys::window()?;
    Some(wasm_bindgen_futures::JsFuture::from(
        window.navigator().clipboard().write_text(text),
    ))
}

async fn finish_clipboard_write(write: Option<wasm_bindgen_futures::JsFuture>) -> bool {
    match write {
        Some(write) => write.await.is_ok(),
        None => false,
    }
}

fn share_text(link: arcadestr_core::share_link::ShareLink, target: ShareTarget) -> String {
    match target {
        ShareTarget::Link => link.web_url,
        ShareTarget::Nostr => link.nostr_uri,
    }
}

/// One "Share" control: a small menu offering the Arcadestr link (default) or
/// the `nostr:` address for other clients. Success is confirmed on the trigger
/// itself; the raw text only appears when the clipboard refuses it.
#[component]
fn ShareListingControls(listing: GameListing) -> impl IntoView {
    use crate::ui_v2::components::{
        close_transient_on_outside_pointer, close_transient_when_modal_opens,
        focus_transient_invoker,
    };

    let state = RwSignal::new(ShareState::Idle);
    let menu_open = RwSignal::new(false);
    let confirm_generation = StoredValue::new(0_u64);
    close_transient_on_outside_pointer(menu_open, format!("#{SHARE_WRAP_ID}"));
    close_transient_when_modal_opens(menu_open);

    // Built ahead of time so the clipboard write can start inside the click;
    // the publisher relay lookup behind it can take seconds.
    let prepared = RwSignal::new(None::<arcadestr_core::share_link::ShareLink>);
    let publisher = listing.publisher_npub;
    let listing_id = listing.id;
    {
        let publisher = publisher.clone();
        let listing_id = listing_id.clone();
        spawn_local(async move {
            if let Ok(link) = crate::invoke_listing_share_link(publisher, listing_id).await {
                let _ = prepared.try_set(Some(link));
            }
        });
    }
    let share = Callback::new(move |target: ShareTarget| {
        if state.get_untracked() == ShareState::Working {
            return;
        }
        state.set(ShareState::Working);
        // Ready link: start the write now, inside the click.
        let started = prepared.get_untracked().map(|link| {
            let text = share_text(link, target);
            let write = start_clipboard_write(&text);
            (text, write)
        });
        let publisher = publisher.clone();
        let listing_id = listing_id.clone();
        spawn_local(async move {
            let next = match started {
                Some((text, write)) => {
                    if finish_clipboard_write(write).await {
                        ShareState::Copied
                    } else {
                        ShareState::CopyFailed(text)
                    }
                }
                // Not ready yet: a late write may be refused, in which case
                // the menu offers the text to copy by hand.
                None => match crate::invoke_listing_share_link(publisher, listing_id).await {
                    Ok(link) => {
                        let _ = prepared.try_set(Some(link.clone()));
                        let text = share_text(link, target);
                        if finish_clipboard_write(start_clipboard_write(&text)).await {
                            ShareState::Copied
                        } else {
                            ShareState::CopyFailed(text)
                        }
                    }
                    Err(error) => ShareState::Failed(error),
                },
            };
            if next == ShareState::Copied {
                menu_open.set(false);
                focus_transient_invoker(SHARE_TRIGGER_ID);
                let generation = confirm_generation.get_value().wrapping_add(1);
                confirm_generation.set_value(generation);
                set_timeout(
                    move || {
                        if confirm_generation.try_get_value() == Some(generation)
                            && state.try_get_untracked() == Some(ShareState::Copied)
                        {
                            state.set(ShareState::Idle);
                        }
                    },
                    std::time::Duration::from_millis(SHARE_CONFIRM_MS),
                );
            }
            state.set(next);
        });
    });
    let working = move || state.get() == ShareState::Working;
    let close_menu = move || {
        menu_open.set(false);
        focus_transient_invoker(SHARE_TRIGGER_ID);
    };

    view! {
        <div id=SHARE_WRAP_ID class="arc-topbar-menu-wrap v2-detail-share">
            <button
                id=SHARE_TRIGGER_ID
                type="button"
                class="v2-btn-ghost v2-detail-share-trigger"
                aria-haspopup="true"
                aria-expanded=move || if menu_open.get() { "true" } else { "false" }
                aria-controls="detail-share-menu"
                on:click=move |_| {
                    if !menu_open.get_untracked() && matches!(state.get_untracked(), ShareState::Failed(_) | ShareState::CopyFailed(_)) {
                        state.set(ShareState::Idle);
                    }
                    menu_open.update(|open| *open = !*open);
                }
                on:keydown=move |event| {
                    if event.key() == "Escape" && menu_open.get_untracked() {
                        event.prevent_default();
                        menu_open.set(false);
                    }
                }
            >
                <span class="material-symbols-outlined" aria-hidden="true">{move || share_trigger_label(&state.get()).0}</span>
                <span role="status" aria-live="polite">{move || share_trigger_label(&state.get()).1}</span>
            </button>

            <Show when=move || menu_open.get()>
                <div
                    id="detail-share-menu"
                    class="arc-topbar-menu arc-account-menu v2-detail-share-menu"
                    role="group"
                    aria-label="Share this game"
                    on:keydown=move |event| {
                        if event.key() == "Escape" {
                            event.prevent_default();
                            close_menu();
                        }
                    }
                >
                    <button type="button" disabled=working on:click=move |_| share.run(ShareTarget::Link)>
                        <strong>"Copy link"</strong>
                        <span>"Opens this page in Arcadestr"</span>
                    </button>
                    <button type="button" disabled=working on:click=move |_| share.run(ShareTarget::Nostr)>
                        <strong>"Copy for Nostr clients"</strong>
                        <span>"nostr: address for other apps"</span>
                    </button>
                    {move || match state.get() {
                        ShareState::CopyFailed(text) => Some(view! {
                            <label class="v2-detail-share-fallback">
                                <span>"Copy failed. Select and copy:"</span>
                                <input
                                    type="text"
                                    readonly=true
                                    prop:value=text
                                    on:focus=move |event| {
                                        use wasm_bindgen::JsCast;
                                        if let Some(input) = event
                                            .target()
                                            .and_then(|target| target.dyn_into::<web_sys::HtmlInputElement>().ok())
                                        {
                                            input.select();
                                        }
                                    }
                                />
                            </label>
                        }.into_any()),
                        ShareState::Failed(error) => Some(view! {
                            <p class="v2-detail-share-error" role="alert">{format!("Could not create a link: {error}")}</p>
                        }.into_any()),
                        _ => None,
                    }}
                </div>
            </Show>
        </div>
    }
}

#[component]
pub fn GameDetailView(
    listing: GameListing,
    on_back: Callback<()>,
    /// Opens Settings, where the refund address is managed.
    #[prop(optional)]
    on_open_settings: Option<Callback<()>>,
) -> impl IntoView {
    let payment_activation = crate::ui_v2::payment_activation::use_payment_activation();
    let media = valid_image_urls(&listing.images);
    let hero_image = media.first().cloned();
    let gallery_images = media.into_iter().skip(1).collect::<Vec<_>>();
    let categories = listing_categories(&listing)
        .into_iter()
        .map(|category| category.label)
        .collect::<Vec<_>>();
    let release_label = format_timestamp(listing.created_at);
    let protocol_label = match listing.source {
        ListingSource::Nip15Product => "NIP-15",
        ListingSource::Nip99Listing => "NIP-99",
        ListingSource::Legacy => "NIP-01",
    };
    let technical = technical_fields(&listing);
    let publisher_npub = listing.publisher_npub.clone();
    let title = listing.title.clone();
    let description = listing.description.clone();

    let auth = use_context::<AuthContext>().expect("AuthContext not provided");

    // Buy flow state.
    let invoice: RwSignal<Option<String>> = RwSignal::new(None);
    let buy_error: RwSignal<Option<String>> = RwSignal::new(None);
    let success_message: RwSignal<Option<String>> = RwSignal::new(None);
    let show_invoice: RwSignal<bool> = RwSignal::new(false);
    let wallet = use_context::<crate::ui_v2::nwc_wallet::NwcWalletContext>()
        .expect("NwcWalletContext not provided");
    let manual_preimage = RwSignal::new(String::new());
    let split_enabled = split_settlement_enabled(&listing);
    // Managed in Settings; split purchases commit it as the refund destination.
    let refund_status = crate::ui_v2::refund_address::use_refund_address_status();
    if split_enabled && !cfg!(feature = "web") {
        if let Some(refund) = use_context::<crate::ui_v2::refund_address::RefundAddressContext>() {
            spawn_local(async move { refund.refresh().await });
        }
    }
    let split_quote_id = RwSignal::new(None::<String>);
    let split_attempt_id = RwSignal::new(None::<String>);
    let split_leg_label = RwSignal::new(None::<String>);
    let split_history_ready = RwSignal::new(!split_enabled);
    let split_plan = RwSignal::new(None::<crate::tauri_bridge::PurchasePlanReview>);
    let plan_refresh = RwSignal::new(0_u64);
    let ownership_refresh = RwSignal::new(0_u64);
    if let Some(receipts) = use_context::<crate::ui_v2::receipt_sync::ReceiptSyncContext>() {
        Effect::new(move |_| {
            let _ = receipts.revision.get();
            ownership_refresh.update(|v| *v = v.wrapping_add(1));
        });
    }

    if split_enabled {
        let resume_auth = auth.clone();
        let listing_event_id = listing.event_id.clone();
        let expected_server = adp_server_url(&listing.specs, &listing.download_url);
        Effect::new(move |_| {
            let auth_epoch = resume_auth.current_auth_flow();
            split_history_ready.set(false);
            let Some(initiating_account) = resume_auth.npub.get() else {
                split_quote_id.set(None);
                split_attempt_id.set(None);
                return;
            };
            split_quote_id.set(None);
            split_attempt_id.set(None);
            show_invoice.set(false);
            let resume_auth = resume_auth.clone();
            let listing_event_id = listing_event_id.clone();
            let expected_server = expected_server.clone();
            spawn_local(async move {
                let result = invoke_settlement_history().await;
                if !resume_auth.is_current_auth_flow(auth_epoch)
                    || !account_response_is_current(
                        resume_auth.npub.get_untracked().as_deref(),
                        &initiating_account,
                    )
                {
                    return;
                }
                let Ok(records) = result else {
                    buy_error.set(Some("Existing purchase history is unavailable. No new purchase will be created until it can be checked.".into()));
                    return;
                };
                if !account_response_is_current(
                    resume_auth.npub.get_untracked().as_deref(),
                    &initiating_account,
                ) {
                    return;
                }
                split_history_ready.set(true);
                if let Some(record) = records.into_iter().find(|record| {
                    record.state == "active"
                        && listing_event_id.as_deref() == Some(record.listing_event_id.as_str())
                        && expected_server.as_deref() == Some(record.processor_url.as_str())
                }) {
                    split_quote_id.set(Some(record.quote_id));
                    success_message.set(Some(
                        "Resumable split settlement found for this account.".into(),
                    ));
                }
            });
        });
    }
    let purchase_confirmed: RwSignal<bool> = RwSignal::new(listing.is_owned);
    let ownership_loading: RwSignal<bool> = RwSignal::new(!cfg!(feature = "web"));
    let library_added: RwSignal<bool> = RwSignal::new(false);
    let library_loading: RwSignal<bool> = RwSignal::new(!cfg!(feature = "web"));
    let install_complete: RwSignal<bool> = RwSignal::new(false);
    let installation_launchable: RwSignal<Option<bool>> = RwSignal::new(None);
    let installed_game = RwSignal::new(None::<InstalledGame>);
    let update_available = RwSignal::new(false);
    let install_state_loading: RwSignal<bool> = RwSignal::new(!cfg!(feature = "web"));
    let install_state_error = RwSignal::new(false);
    let install_state_refresh = RwSignal::new(0_u64);
    let exact_package_cached = RwSignal::new(false);
    let retained_state_loading: RwSignal<bool> = RwSignal::new(!cfg!(feature = "web"));
    let retained_state_error = RwSignal::new(false);
    let operation = RwSignal::new(DetailOperation::Idle);
    let pending_claim: RwSignal<Option<DiscoveredCampaign>> = RwSignal::new(None);
    let checkout_account = RwSignal::new(auth.npub.get_untracked());
    let checkout_flow = RwSignal::new(auth.current_auth_flow());
    let checkout_auth = auth.clone();
    Effect::new(move |_| {
        let active = checkout_auth.npub.get();
        let epoch = checkout_auth.current_auth_flow();
        if checkout_account.get_untracked() != active || checkout_flow.get_untracked() != epoch {
            checkout_flow.set(epoch);
            checkout_account.set(active);
            show_invoice.set(false);
            manual_preimage.set(String::new());
            split_plan.set(None);
            buy_error.set(None);
            success_message.set(None);
            pending_claim.set(None);
            if matches!(
                operation.get_untracked(),
                DetailOperation::RequestingInvoice
                    | DetailOperation::PayingWallet
                    | DetailOperation::ConfirmingPurchase
                    | DetailOperation::Claiming
            ) {
                operation.set(DetailOperation::Idle);
            }
        }
    });
    let install_flow = RwSignal::new(None::<InstallFlowState>);
    let install_attempt_active = RwSignal::new(false);
    let install_attempt_account = RwSignal::new(None::<String>);
    let campaigns: RwSignal<Vec<DiscoveredCampaign>> = RwSignal::new(Vec::new());
    let campaign_loading: RwSignal<bool> = RwSignal::new(true);
    let campaign_error: RwSignal<Option<String>> = RwSignal::new(None);
    let campaign_refresh = RwSignal::new(0_u64);
    let platform_info: RwSignal<Option<PlatformInfo>> = RwSignal::new(None);
    let platform_loading = RwSignal::new(!cfg!(feature = "web"));
    let platform_error = RwSignal::new(false);
    let platform_refresh = RwSignal::new(0_u64);
    let decision_time = RwSignal::new(current_unix_secs());

    #[cfg(target_arch = "wasm32")]
    {
        let clock = SendWrapper::new(gloo_timers::callback::Interval::new(30_000, move || {
            decision_time.set(current_unix_secs());
        }));
        on_cleanup(move || drop(clock));
    }

    // Seller profile state.
    let seller_profile: RwSignal<Option<UserProfile>> = RwSignal::new(None);
    let profile_loading: RwSignal<bool> = RwSignal::new(true);
    let profile_error: RwSignal<bool> = RwSignal::new(false);

    let detail_presentation = RwSignal::new(None::<GameDetailPresentation>);
    let detail_generation = RwSignal::new(0_u64);
    let listing_event_current = RwSignal::new(cfg!(feature = "web"));
    let listing_validation_loading = RwSignal::new(!cfg!(feature = "web"));
    let listing_validation_error = RwSignal::new(false);
    let listing_validation_refresh = RwSignal::new(0_u64);
    let detail_coordinate = game_coordinate(&listing);
    let detail_event_id = listing.event_id.clone();
    let _commerce = detail_commerce(&listing);

    let install_auth = auth.clone();
    Effect::new(move |_| {
        let active_account = install_auth.npub.get();
        if install_attempt_active.get_untracked()
            && install_attempt_account.get_untracked() != active_account
        {
            install_attempt_active.set(false);
            install_flow.set(None);
            operation.set(DetailOperation::Idle);
        }
    });

    Effect::new(move |_| {
        let _account = auth.npub.get();
        let _ = listing_validation_refresh.get();
        detail_generation.update(|value| *value = value.wrapping_add(1));
        listing_event_current.set(cfg!(feature = "web"));
        listing_validation_loading.set(!cfg!(feature = "web"));
        listing_validation_error.set(false);
        let requested_generation = detail_generation.get_untracked();
        let (Some(coordinate), Some(event_id)) =
            (detail_coordinate.clone(), detail_event_id.clone())
        else {
            detail_presentation.set(None);
            listing_validation_loading.set(false);
            listing_validation_error.set(true);
            return;
        };
        spawn_local(async move {
            let show_presentation = |presentation| {
                detail_presentation.maybe_update(|current| {
                    if *current == presentation {
                        return false;
                    }
                    *current = presentation;
                    true
                });
            };
            let listing = StorePageListingRef {
                listing_coordinate: coordinate.clone(),
                listing_event_id: event_id.clone(),
            };
            let cached =
                invoke_enrich_store_page_detail(requested_generation, listing.clone(), true).await;
            if detail_generation.try_get_untracked() != Some(requested_generation) {
                return;
            }
            if let Ok(response) = cached {
                if let Some(cached) = response.cached {
                    if detail_response_is_current(
                        requested_generation,
                        requested_generation,
                        response.generation,
                        &coordinate,
                        &event_id,
                        &cached,
                    ) {
                        show_presentation(Some(cached));
                    }
                }
            }

            let response =
                invoke_enrich_store_page_detail(requested_generation, listing, false).await;
            let Some(current_generation) = detail_generation.try_get_untracked() else {
                return;
            };
            let Ok(response) = response else {
                if current_generation == requested_generation {
                    listing_validation_loading.set(false);
                    listing_validation_error.set(true);
                }
                return;
            };
            if current_generation != requested_generation
                || response.generation != requested_generation
            {
                return;
            }
            listing_event_current.set(response.listing_event_current);
            listing_validation_error.set(!response.listing_event_current);
            listing_validation_loading.set(false);
            if !response.listing_event_current {
                show_presentation(None);
                return;
            }
            let matches_listing = |presentation: &GameDetailPresentation| {
                detail_response_is_current(
                    current_generation,
                    requested_generation,
                    response.generation,
                    &coordinate,
                    &event_id,
                    presentation,
                )
            };
            match response.refreshed {
                StorePageDetailState::Enriched(presentation) if matches_listing(&presentation) => {
                    show_presentation(Some(presentation));
                }
                StorePageDetailState::Unavailable | StorePageDetailState::Enriched(_) => {
                    if let Some(cached) = response.cached.filter(matches_listing) {
                        show_presentation(Some(cached));
                    }
                }
                StorePageDetailState::NotAssociated
                | StorePageDetailState::NotFound
                | StorePageDetailState::Invalid
                | StorePageDetailState::Unsupported => show_presentation(None),
            }
        });
    });
    on_cleanup(move || detail_generation.update(|value| *value = value.wrapping_add(1)));

    Effect::new(move |_| {
        let requested_refresh = platform_refresh.get();
        platform_loading.set(!cfg!(feature = "web"));
        platform_error.set(false);
        spawn_local(async move {
            let result = invoke_get_platform_info().await;
            if platform_refresh.try_get_untracked() != Some(requested_refresh) {
                return;
            }
            match result {
                Ok(info) => platform_info.set(Some(info)),
                Err(_) => platform_error.set(true),
            }
            platform_loading.set(false);
        });
    });

    let ownership_publisher = listing.publisher_npub.clone();
    let ownership_listing_id = listing.id.clone();
    let ownership_auth = auth.clone();
    Effect::new(move |_| {
        let requested_account = ownership_auth.npub.get();
        let refresh_epoch = ownership_refresh.get();
        let auth_epoch = ownership_auth.current_auth_flow();
        purchase_confirmed.set(false);
        buy_error.set(None);

        let Some(requested_account) = requested_account else {
            ownership_loading.set(false);
            return;
        };

        ownership_loading.set(true);
        let publisher_npub = ownership_publisher.clone();
        let listing_id = ownership_listing_id.clone();
        let auth_for_response = ownership_auth.clone();
        spawn_local(async move {
            let result =
                invoke_get_listing_ownership(requested_account.clone(), publisher_npub, listing_id)
                    .await;
            if ownership_refresh.try_get_untracked() != Some(refresh_epoch)
                || auth_for_response.npub.get_untracked().as_deref()
                    != Some(requested_account.as_str())
                || !auth_for_response.is_current_auth_flow(auth_epoch)
            {
                return;
            }

            match result {
                Ok(is_owned) => purchase_confirmed.set(is_owned),
                Err(error) => buy_error.set(Some(format!("Ownership lookup failed: {error}"))),
            }
            ownership_loading.set(false);
        });
    });

    let install_game_coordinate = game_coordinate(&listing);
    let library_coordinate = install_game_coordinate.clone();
    let library_auth = auth.clone();
    Effect::new(move |_| {
        let requested_account = library_auth.npub.get();
        library_added.set(false);

        let (Some(requested_account), Some(coordinate)) =
            (requested_account, library_coordinate.clone())
        else {
            library_loading.set(false);
            return;
        };

        library_loading.set(true);
        let auth_for_response = library_auth.clone();
        spawn_local(async move {
            let result = invoke_is_game_in_library(coordinate).await;
            if library_loading.is_disposed()
                || auth_for_response.npub.get_untracked().as_deref()
                    != Some(requested_account.as_str())
            {
                return;
            }
            match result {
                Ok(in_library) => library_added.set(in_library),
                Err(error) => buy_error.set(Some(format!("Library lookup failed: {error}"))),
            }
            library_loading.set(false);
        });
    });

    if let Some(coordinate) = install_game_coordinate.clone() {
        Effect::new(move |_| {
            let requested_refresh = install_state_refresh.get();
            let coordinate = coordinate.clone();
            install_state_loading.set(true);
            install_state_error.set(false);
            spawn_local(async move {
                let result = invoke_get_installed_games().await;
                if install_state_refresh.try_get_untracked() != Some(requested_refresh) {
                    return;
                }
                match result {
                    Ok(installed_games) => {
                        let installed = installed_games
                            .into_iter()
                            .find(|game| game.game_coordinate == coordinate);
                        install_complete.set(installed.is_some());
                        installation_launchable.set(installed.as_ref().map(|game| game.launchable));
                        installed_game.set(installed);
                    }
                    Err(_) => {
                        installed_game.set(None);
                        installation_launchable.set(None);
                        install_state_error.set(true);
                    }
                }
                install_state_loading.set(false);
            });
        });
    } else {
        install_state_loading.set(false);
    }

    // Re-checked whenever the installed copy changes (including after an
    // update), so the indicator clears once the new build is installed.
    Effect::new(move |_| {
        let installed = installed_game.with(|game| {
            game.as_ref()
                .map(|game| (game.game_coordinate.clone(), game.package_digest.clone()))
        });
        update_available.set(false);
        let Some((coordinate, digest)) = installed else {
            return;
        };
        spawn_local(async move {
            let result = invoke_check_game_updates(vec![coordinate.clone()]).await;
            let still_current = installed_game
                .try_with_untracked(|game| {
                    game.as_ref().is_some_and(|game| {
                        game.game_coordinate == coordinate && game.package_digest == digest
                    })
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }
            update_available.set(result.is_ok_and(|checks| {
                checks.iter().any(|check| {
                    check.game_coordinate == coordinate
                        && check.status == GameUpdateStatus::UpdateAvailable
                })
            }));
        });
    });

    if let Some(coordinate) = install_game_coordinate.clone() {
        let listing_event_id = listing.event_id.clone();
        Effect::new(move |_| {
            let requested_refresh = install_state_refresh.get();
            let coordinate = coordinate.clone();
            let listing_event_id = listing_event_id.clone();
            retained_state_loading.set(true);
            retained_state_error.set(false);
            spawn_local(async move {
                let result = invoke_list_retained_packages().await;
                if install_state_refresh.try_get_untracked() != Some(requested_refresh) {
                    return;
                }
                match result {
                    Ok(packages) => exact_package_cached.set(packages.iter().any(|package| {
                        package.game_coordinate == coordinate
                            && listing_event_id.as_deref().is_some_and(|event_id| {
                                package.listing_event_id.as_deref() == Some(event_id)
                            })
                    })),
                    Err(_) => {
                        exact_package_cached.set(false);
                        retained_state_error.set(true);
                    }
                }
                retained_state_loading.set(false);
            });
        });
    } else {
        retained_state_loading.set(false);
    }

    let on_buy = {
        let listing = listing.clone();
        let buy_auth = auth.clone();

        Callback::new(move |()| {
            if split_enabled && !split_history_ready.get_untracked() {
                buy_error.set(Some(
                    "Checking existing purchases first. No payment was sent.".into(),
                ));
                return;
            }
            if operation_blocks_dispatch(operation.get_untracked()) {
                return;
            }
            let Some(initiating_account) = buy_auth.npub.get() else {
                buy_error.set(Some("Not authenticated".to_string()));
                return;
            };
            if listing.price_sats == 0 {
                buy_error.set(Some("Free downloads are handled by Install.".to_string()));
                return;
            }
            if missing_legacy_payment_address(&listing) {
                buy_error.set(Some(
                    "This listing does not offer managed paid checkout.".into(),
                ));
                return;
            }
            if !payment_activation.buyer_enabled() {
                buy_error.set(Some(
                    payment_activation
                        .buyer_label()
                        .unwrap_or("DISABLED IN THIS BUILD")
                        .into(),
                ));
                return;
            }

            operation.set(DetailOperation::RequestingInvoice);
            buy_error.set(None);
            success_message.set(None);
            show_invoice.set(false);

            let publisher_npub = listing.publisher_npub.clone();
            let listing_id = listing.id.clone();
            let server_url = adp_server_url(&listing.specs, &listing.download_url);
            let refund_address = refund_status
                .get_untracked()
                .address()
                .map(|address| address.address.clone())
                .unwrap_or_default();
            let auth_for_response = buy_auth.clone();
            let auth_epoch = buy_auth.current_auth_flow();
            spawn_local(async move {
                let result = if split_enabled {
                    let server_url = server_url
                        .ok_or_else(|| "Listing does not include an ADP server URL".to_string());
                    match server_url {
                        Ok(server_url) => {
                            if let Some(quote_id) = split_quote_id.get_untracked().filter(|_| {
                                should_resume_split_quote(
                                    split_plan
                                        .get_untracked()
                                        .map(|plan| plan.quote.payment_expires_at),
                                    current_unix_secs(),
                                )
                            }) {
                                invoke_next_split_invoice(SplitQuoteRequest {
                                    server_url,
                                    quote_id,
                                })
                                .await
                                .and_then(|next| {
                                    if !auth_for_response.is_current_auth_flow(auth_epoch)
                                        || !account_response_is_current(
                                            auth_for_response.npub.get_untracked().as_deref(),
                                            &initiating_account,
                                        )
                                    {
                                        return Err(
                                            "Account changed; invoice response discarded".into()
                                        );
                                    }
                                    split_attempt_id.set(Some(next.attempt_id));
                                    split_leg_label.set(Some(format!(
                                        "{} · {}",
                                        crate::ui_v2::components::purchase_plan::payment_recipient_label(&next.leg_id),
                                        crate::ui_v2::components::purchase_plan::msat_label(next.amount_msat)
                                    )));
                                    plan_refresh.update(|v| *v = v.wrapping_add(1));
                                    Ok(())
                                })
                            } else if refund_address.trim().is_empty() {
                                Err("Add a refund address in Settings before buying. No payment was sent.".to_string())
                            } else {
                                match invoke_start_split_purchase(StartSplitPurchaseRequest {
                                    publisher_npub,
                                    listing_id,
                                    server_url: server_url.clone(),
                                    refund_lud16: refund_address,
                                    purchase_id: None,
                                })
                                .await
                                {
                                    Ok(started) => {
                                        if !auth_for_response.is_current_auth_flow(auth_epoch)
                                            || !account_response_is_current(
                                                auth_for_response.npub.get_untracked().as_deref(),
                                                &initiating_account,
                                            )
                                        {
                                            return;
                                        }
                                        split_quote_id.set(Some(started.quote_id.clone()));
                                        invoke_next_split_invoice(SplitQuoteRequest {
                                            server_url,
                                            quote_id: started.quote_id,
                                        })
                                        .await
                                        .and_then(|next| {
                                            if !auth_for_response.is_current_auth_flow(auth_epoch) || !account_response_is_current(auth_for_response.npub.get_untracked().as_deref(), &initiating_account) { return Err("Account changed; invoice response discarded".into()); }
                                            split_attempt_id.set(Some(next.attempt_id));
                                            split_leg_label.set(Some(format!(
                                                "{} · {}",
                                                crate::ui_v2::components::purchase_plan::payment_recipient_label(&next.leg_id),
                                                crate::ui_v2::components::purchase_plan::msat_label(next.amount_msat)
                                            )));
                                            plan_refresh.update(|v| *v = v.wrapping_add(1));
                                            Ok(())
                                        })
                                    }
                                    Err(error) => Err(error),
                                }
                            }
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    Err("This listing does not support managed paid checkout.".into())
                };
                if !account_response_is_current(
                    auth_for_response.npub.get_untracked().as_deref(),
                    &initiating_account,
                ) || !auth_for_response.is_current_auth_flow(auth_epoch)
                {
                    return;
                }
                match result {
                    Ok(()) => {
                        show_invoice.set(true);
                        operation.set(DetailOperation::Idle);
                    }
                    Err(error) => {
                        buy_error.set(Some(error));
                        operation.set(DetailOperation::Idle);
                    }
                }
            });
        })
    };

    let on_safe_recovery = {
        let recovery_auth = auth.clone();
        Callback::new(move |()| {
            let Some(account) = recovery_auth.npub.get_untracked() else {
                return;
            };
            let auth = recovery_auth.clone();
            let auth_epoch = recovery_auth.current_auth_flow();
            operation.set(DetailOperation::ConfirmingPurchase);
            buy_error.set(None);
            spawn_local(async move {
                let result = crate::tauri_bridge::invoke_reconcile_pending_settlements().await;
                if auth.npub.get_untracked().as_deref() != Some(account.as_str())
                    || !auth.is_current_auth_flow(auth_epoch)
                {
                    return;
                }
                operation.set(DetailOperation::Idle);
                match result {
                    Ok(report) => {
                        plan_refresh.update(|v| *v = v.wrapping_add(1));
                        success_message.set(Some(report.message));
                        if let Ok(rows) = invoke_settlement_history().await {
                            if auth.npub.get_untracked().as_deref() != Some(account.as_str())
                                || !auth.is_current_auth_flow(auth_epoch)
                            {
                                return;
                            }
                            if rows.iter().any(|r| {
                                Some(&r.quote_id) == split_quote_id.get_untracked().as_ref()
                                    && r.state == "settled"
                                    && r.receipt.is_some()
                            }) {
                                ownership_refresh.update(|v| *v = v.wrapping_add(1));
                                show_invoice.set(false);
                            }
                        }
                    }
                    Err(error) => buy_error.set(Some(error)),
                }
            });
        })
    };
    let plan_server_url = adp_server_url(&listing.specs, &listing.download_url).unwrap_or_default();
    let refresh_after_payment = Callback::new(
        move |response: crate::tauri_bridge::SplitSettlementResponse| {
            plan_refresh.update(|v| *v = v.wrapping_add(1));
            manual_preimage.set(String::new());
            split_attempt_id.set(None);
            show_invoice.set(false);
            if response.acquisition_complete() {
                purchase_confirmed.set(true);
                ownership_refresh.update(|v| *v = v.wrapping_add(1));
                success_message.set(Some(
                    "All payment legs settled. Durable ownership is ready for installation.".into(),
                ));
            } else if response.state == "settled" {
                buy_error.set(Some("Payments settled, but a validated receipt is not available. Recover the original purchase; do not pay again.".into()));
            } else {
                success_message.set(Some("Payment leg verified. Continue checkout to review the next committed leg, if available.".into()));
            }
        },
    );

    let confirm_auth = auth.clone();
    let confirm_with_preimage = {
        let confirm_auth = confirm_auth.clone();
        let server_url = plan_server_url.clone();
        move |preimage: String| {
            let Some(initiating_account) = confirm_auth.npub.get_untracked() else {
                return;
            };
            let (Some(quote_id), Some(attempt_id)) = (
                split_quote_id.get_untracked(),
                split_attempt_id.get_untracked(),
            ) else {
                buy_error.set(Some(
                    "Open the original purchase attempt before submitting proof.".into(),
                ));
                return;
            };
            operation.set(DetailOperation::ConfirmingPurchase);
            buy_error.set(None);
            success_message.set(None);
            let server_url = server_url.clone();
            let auth = confirm_auth.clone();
            let epoch = auth.current_auth_flow();
            spawn_local(async move {
                let result = invoke_submit_split_payment(SubmitSplitPaymentRequest {
                    server_url,
                    quote_id,
                    attempt_id,
                    preimage,
                })
                .await;
                if !auth.is_current_auth_flow(epoch)
                    || !account_response_is_current(
                        auth.npub.get_untracked().as_deref(),
                        &initiating_account,
                    )
                {
                    return;
                }
                operation.set(DetailOperation::Idle);
                match result {
                    Ok(response) => refresh_after_payment.run(response),
                    Err(error) => buy_error.set(Some(error)),
                }
            });
        }
    };

    let on_pay_nwc = {
        let pay_auth = auth.clone();
        Callback::new(move |()| {
            if operation_blocks_dispatch(operation.get_untracked()) {
                return;
            }
            if !wallet.payment_available() {
                buy_error.set(Some(
                    "Configure a wallet or wait for the wallet operation to finish.".into(),
                ));
                return;
            }
            if !payment_activation.buyer_enabled() {
                return;
            }
            let (Some(quote_id), Some(attempt_id)) = (
                split_quote_id.get_untracked(),
                split_attempt_id.get_untracked(),
            ) else {
                buy_error.set(Some(
                    "Continue checkout to prepare the next committed leg.".into(),
                ));
                return;
            };
            let Some(initiating_account) = pay_auth.npub.get() else {
                buy_error.set(Some("Not authenticated".to_string()));
                return;
            };
            let Some(expected_account_pubkey) =
                crate::ui_v2::components::blossom_media_upload::publisher_hex(&initiating_account)
            else {
                return;
            };
            let Some(wallet_generation) = wallet.begin_payment(&expected_account_pubkey) else {
                return;
            };
            operation.set(DetailOperation::PayingWallet);
            buy_error.set(None);
            let auth_for_response = pay_auth.clone();
            spawn_local(async move {
                let payment = invoke_pay_purchase_leg(PayPurchaseLegRequest {
                    expected_account_pubkey,
                    quote_id,
                    attempt_id,
                })
                .await;
                if !wallet.finish_payment(wallet_generation) {
                    return;
                }
                if !account_response_is_current(
                    auth_for_response.npub.get_untracked().as_deref(),
                    &initiating_account,
                ) {
                    operation.set(DetailOperation::Idle);
                    return;
                }
                match payment {
                    Ok(response) => {
                        operation.set(DetailOperation::Idle);
                        refresh_after_payment.run(response);
                    }
                    Err(err) => {
                        buy_error.set(Some(err));
                        operation.set(DetailOperation::Idle);
                        wallet.refresh().await;
                    }
                }
            });
        })
    };

    let on_confirm_manual = {
        let confirm_with_preimage = confirm_with_preimage.clone();
        Callback::new(move |()| {
            if operation_blocks_dispatch(operation.get_untracked()) {
                return;
            }
            let preimage = manual_preimage.get();
            if preimage.trim().is_empty() {
                buy_error.set(Some("Paste the payment preimage first".to_string()));
                return;
            }
            confirm_with_preimage(preimage);
        })
    };

    let on_download = {
        let listing = listing.clone();
        let coordinate = install_game_coordinate.clone();
        let play_auth = auth.clone();
        Callback::new(move |()| {
            if operation_blocks_dispatch(operation.get_untracked()) {
                return;
            }
            let initiating_account = play_auth.npub.get_untracked();
            install_attempt_account.set(initiating_account.clone());
            install_attempt_active.set(true);
            install_flow.set(Some(InstallFlowState::Preparing));
            operation.set(DetailOperation::Installing);
            buy_error.set(None);
            success_message.set(None);
            let listing = listing.clone();
            let coordinate = coordinate.clone();
            let auth_for_response = play_auth.clone();
            spawn_local(async move {
                if matches!(listing.acquisition, AcquisitionPolicy::Public) {
                    let Some(coordinate) = coordinate else {
                        let failure = InstallFailurePresentation {
                            title: "Installation unavailable",
                            message: "The signed listing coordinate is invalid, so the game cannot be installed.",
                            retryable: false,
                        };
                        buy_error.set(Some(failure.message.to_string()));
                        install_flow.set(Some(InstallFlowState::Failed(failure)));
                        install_attempt_active.set(false);
                        operation.set(DetailOperation::Idle);
                        return;
                    };
                    let Some(expected_buyer_npub) = initiating_account.clone() else {
                        let failure = InstallFailurePresentation {
                            title: "Sign in required",
                            message: "Sign in before adding this public game to your Library.",
                            retryable: true,
                        };
                        buy_error.set(Some(failure.message.to_string()));
                        install_flow.set(Some(InstallFlowState::Failed(failure)));
                        install_attempt_active.set(false);
                        operation.set(DetailOperation::Idle);
                        return;
                    };
                    if let Err(error) =
                        invoke_add_game_to_library(coordinate, expected_buyer_npub).await
                    {
                        let failure = install_failure_presentation(&error);
                        buy_error.set(Some(failure.message.to_string()));
                        install_flow.set(Some(InstallFlowState::Failed(failure)));
                        install_attempt_active.set(false);
                        operation.set(DetailOperation::Idle);
                        return;
                    }
                    if auth_for_response.npub.get_untracked() != initiating_account {
                        install_attempt_active.set(false);
                        install_flow.set(None);
                        operation.set(DetailOperation::Idle);
                        return;
                    }
                    library_added.set(true);
                }
                match invoke_install_game(&listing).await {
                    Ok(()) => {
                        // The completed command is authoritative. The progress
                        // listener only describes intermediate presentation.
                        install_complete.set(true);
                        installation_launchable.set(None);
                        install_state_error.set(false);
                        install_state_loading.set(false);
                        install_state_refresh
                            .update(|generation| *generation = generation.wrapping_add(1));
                        install_attempt_active.set(false);
                        operation.set(DetailOperation::Idle);
                        if auth_for_response.npub.get_untracked() != initiating_account {
                            install_flow.set(None);
                            return;
                        }
                        install_flow.set(Some(InstallFlowState::Installed));
                        success_message.set(Some("Game installed on this device.".to_string()));
                    }
                    Err(err) => {
                        let attempt_was_active = install_attempt_active.get_untracked();
                        install_attempt_active.set(false);
                        operation.set(DetailOperation::Idle);
                        install_state_refresh
                            .update(|generation| *generation = generation.wrapping_add(1));
                        if !attempt_was_active
                            || auth_for_response.npub.get_untracked() != initiating_account
                        {
                            install_flow.set(None);
                            return;
                        }
                        let failure = install_command_failure_presentation(&err);
                        install_flow.set(Some(InstallFlowState::Failed(failure.clone())));
                        buy_error.set(Some(failure.message.to_string()));
                    }
                }
            });
        })
    };

    let on_add_to_library = {
        let coordinate = install_game_coordinate.clone();
        let add_auth = auth.clone();
        Callback::new(move |()| {
            if operation_blocks_dispatch(operation.get_untracked()) || library_added.get_untracked()
            {
                return;
            }
            let Some(coordinate) = coordinate.clone() else {
                buy_error.set(Some("Game listing coordinate is invalid.".to_string()));
                return;
            };
            let initiating_account = add_auth.npub.get_untracked();
            operation.set(DetailOperation::AddingToLibrary);
            buy_error.set(None);
            success_message.set(None);
            let auth_for_response = add_auth.clone();
            spawn_local(async move {
                let Some(expected_buyer_npub) = initiating_account.clone() else {
                    buy_error.set(Some(
                        "Sign in before adding a game to your Library.".to_string(),
                    ));
                    operation.set(DetailOperation::Idle);
                    return;
                };
                let result = invoke_add_game_to_library(coordinate, expected_buyer_npub).await;
                if auth_for_response.npub.get_untracked() != initiating_account {
                    operation.set(DetailOperation::Idle);
                    return;
                }
                match result {
                    Ok(()) => {
                        library_added.set(true);
                        success_message.set(Some("Game added to your library.".to_string()));
                    }
                    Err(error) => {
                        buy_error.set(Some(format!("Could not add game to library: {error}")));
                    }
                }
                operation.set(DetailOperation::Idle);
            });
        })
    };

    let expected_progress_coordinate = install_game_coordinate.clone();
    let download_progress_cleanup: InstallProgressCleanup = Rc::new(RefCell::new(None));
    let download_progress_disposed = Rc::new(RefCell::new(false));
    let download_progress_registration_started = Rc::new(RefCell::new(false));
    let download_progress_cleanup_for_effect = Rc::clone(&download_progress_cleanup);
    let download_progress_disposed_for_effect = Rc::clone(&download_progress_disposed);
    let download_progress_registration_started_for_effect =
        Rc::clone(&download_progress_registration_started);
    Effect::new(move |_| {
        if *download_progress_registration_started_for_effect.borrow() {
            return;
        }
        *download_progress_registration_started_for_effect.borrow_mut() = true;

        let expected_coordinate = expected_progress_coordinate.clone();
        let cleanup_handle = Rc::clone(&download_progress_cleanup_for_effect);
        let disposed = Rc::clone(&download_progress_disposed_for_effect);
        spawn_local(async move {
            if let Ok(listener) = listen_install_progress(move |payload| {
                if expected_coordinate.as_deref() == Some(payload.game_coordinate.as_str())
                    && install_attempt_active.get_untracked()
                {
                    install_flow.set(Some(install_flow_from_progress(&payload)));
                }
            })
            .await
            {
                if *disposed.borrow() {
                    listener();
                } else {
                    *cleanup_handle.borrow_mut() = Some(listener);
                }
            }
        });
    });

    let download_progress_cleanup_for_teardown =
        SendWrapper::new(Rc::clone(&download_progress_cleanup));
    let download_progress_disposed_for_teardown =
        SendWrapper::new(Rc::clone(&download_progress_disposed));
    on_cleanup(move || {
        *download_progress_disposed_for_teardown.borrow_mut() = true;
        if let Some(cleanup) = download_progress_cleanup_for_teardown.borrow_mut().take() {
            cleanup();
        }
    });

    let campaign_publisher = listing.publisher_npub.clone();
    let campaign_listing_id = listing.id.clone();
    let campaign_pointers = listing
        .campaigns
        .iter()
        .map(|pointer| CampaignPointerInput {
            root_event_id: pointer.root_event_id.clone(),
            relay_hint: pointer.relay_hint.clone(),
        })
        .collect::<Vec<_>>();
    Effect::new(move |_| {
        let _ = campaign_refresh.get();
        let request = DiscoverCampaignsRequest {
            publisher_npub: campaign_publisher.clone(),
            listing_id: campaign_listing_id.clone(),
            pointers: campaign_pointers.clone(),
        };
        spawn_local(async move {
            campaign_loading.set(true);
            campaign_error.set(None);
            match invoke_discover_campaigns(request).await {
                Ok(discovered) => campaigns.set(discovered),
                Err(error) => campaign_error.set(Some(error)),
            }
            campaign_loading.set(false);
        });
    });

    let claim_listing = listing.clone();
    let claim_auth = auth.clone();
    let on_claim = Callback::new(move |campaign: DiscoveredCampaign| {
        if operation_blocks_dispatch(operation.get_untracked()) {
            return;
        }
        let Some(initiating_account) = claim_auth.npub.get() else {
            buy_error.set(Some("Not authenticated".to_string()));
            return;
        };
        let Some(expected_account_pubkey) =
            crate::ui_v2::components::blossom_media_upload::publisher_hex(&initiating_account)
        else {
            buy_error.set(Some("Invalid claim account".into()));
            return;
        };
        let auth_epoch = claim_auth.current_auth_flow();
        let Some(server_url) = adp_server_url(&claim_listing.specs, &claim_listing.download_url)
        else {
            buy_error.set(Some(
                "Listing does not include an ADP server URL".to_string(),
            ));
            return;
        };
        operation.set(DetailOperation::Claiming);
        buy_error.set(None);
        success_message.set(None);
        pending_claim.set(None);
        let request = ClaimEntitlementRequest {
            expected_account_pubkey,
            publisher_npub: claim_listing.publisher_npub.clone(),
            listing_id: claim_listing.id.clone(),
            campaign_event_id: campaign.root_event_id,
            server_url,
        };
        let auth_for_response = claim_auth.clone();
        spawn_local(async move {
            if !auth_for_response.is_current_auth_flow(auth_epoch)
                || !account_response_is_current(
                    auth_for_response.npub.get_untracked().as_deref(),
                    &initiating_account,
                )
            {
                return;
            }
            let result = invoke_claim_entitlement(request).await;
            if !auth_for_response.is_current_auth_flow(auth_epoch)
                || !account_response_is_current(
                    auth_for_response.npub.get_untracked().as_deref(),
                    &initiating_account,
                )
            {
                return;
            }
            match result {
                Ok(response) => {
                    purchase_confirmed.set(true);
                    success_message.set(Some(if response.already_claimed {
                        "Permanent access was already present for this account.".to_string()
                    } else {
                        "Permanent access was added to this account.".to_string()
                    }));
                }
                Err(error) => buy_error.set(Some(error)),
            }
            operation.set(DetailOperation::Idle);
        });
    });

    let publisher_npub_for_fetch = publisher_npub.clone();
    let profile_store_for_fetch = try_use_profile_store();

    Effect::new(move |_| {
        let npub = publisher_npub_for_fetch.clone();
        let store = profile_store_for_fetch.clone();
        spawn_local(async move {
            profile_loading.set(true);
            profile_error.set(false);

            let cached = store.as_ref().and_then(|s| s.get_untracked(&npub));
            if let Some(profile) = cached {
                seller_profile.set(Some(profile));
                profile_loading.set(false);
                return;
            }

            match invoke_fetch_profile(npub, None).await {
                Ok(profile) => {
                    if let Some(s) = &store {
                        s.put(profile.clone());
                    }
                    seller_profile.set(Some(profile));
                }
                Err(_) => {
                    seller_profile.set(None);
                    profile_error.set(true);
                }
            }
            profile_loading.set(false);
        });
    });

    let decision_auth = auth.clone();
    let primary_decision = {
        let listing = listing.clone();
        let decision_auth = decision_auth.clone();
        move || {
            let discovered = campaigns.get();
            if listing_validation_error.get() && installed_game.get().is_none() {
                return PrimaryActionDecision {
                    action: PrimaryAction::Unavailable,
                    label: "Listing validation unavailable",
                    explanation: "Retry validation before acquiring or downloading this listing.",
                    enabled: false,
                };
            }
            let local_state = if let Some(installed) = installed_game.get() {
                LocalGameState::Installed {
                    launchable: installed.launchable,
                }
            } else if install_state_loading.get() || retained_state_loading.get() {
                LocalGameState::Loading
            } else if install_state_error.get() || retained_state_error.get() {
                LocalGameState::Unavailable
            } else {
                LocalGameState::NotInstalled {
                    exact_package_cached: exact_package_cached.get(),
                }
            };
            select_primary_action(
                &listing,
                purchase_confirmed.get(),
                local_state,
                ownership_loading.get() || listing_validation_loading.get(),
                &discovered,
                campaign_loading.get() || campaign_error.get().is_some(),
                listing_compatibility(&listing, platform_info.get().as_ref()),
                operation.get(),
                cfg!(all(target_arch = "wasm32", feature = "web")),
                decision_auth.npub.get().is_some(),
                decision_time.get(),
            )
        }
    };
    let on_primary = {
        let decision = primary_decision.clone();
        let on_buy = on_buy.clone();
        let on_download = on_download.clone();
        Callback::new(move |()| match decision().action {
            PrimaryAction::Buy => on_buy.run(()),
            PrimaryAction::Download | PrimaryAction::Install => on_download.run(()),
            PrimaryAction::Claim => {
                let discovered = campaigns.get_untracked();
                pending_claim.set(active_campaign(&discovered));
            }
            PrimaryAction::CheckingOwnership
            | PrimaryAction::CheckingInstallation
            | PrimaryAction::Busy(_)
            | PrimaryAction::PlayGame
            | PrimaryAction::Installed
            | PrimaryAction::Incompatible
            | PrimaryAction::UnsupportedWeb
            | PrimaryAction::TimedUpcoming
            | PrimaryAction::TimedExpired
            | PrimaryAction::SignIn
            | PrimaryAction::NoPaymentAddress
            | PrimaryAction::Unavailable
            | PrimaryAction::LocalStateUnavailable => {}
        })
    };
    let retry_primary = on_primary.clone();
    let decision_for_retry = primary_decision.clone();
    let decision_for_label = primary_decision.clone();
    let decision_for_disabled = primary_decision.clone();
    let decision_for_explanation = primary_decision.clone();
    let decision_for_action = primary_decision.clone();
    let primary_action = Signal::derive(move || decision_for_action().action);
    let primary_label = Signal::derive(move || decision_for_label().label);
    let primary_enabled = Signal::derive(move || {
        let decision = decision_for_disabled();
        let buying = decision.action == PrimaryAction::Buy;
        decision.enabled
            && (!buying || payment_activation.buyer_enabled())
            && (!buying
                || !split_enabled
                || split_quote_id.get().is_some()
                || refund_status.get().address().is_some())
    });
    let primary_explanation = Signal::derive(move || decision_for_explanation().explanation);
    let can_pay_checkout = Signal::derive(move || {
        show_invoice.get()
            && split_plan
                .get()
                .is_some_and(|plan| plan.dispatch_ready(decision_time.get()))
    });
    let show_store_action = move || {
        if !split_enabled || primary_action.get() != PrimaryAction::Buy {
            return true;
        }
        !split_plan.get().is_some_and(|plan| {
            !plan.purchase_completed
                && plan.settlement_state == "active"
                && decision_time.get() < plan.quote.payment_expires_at
                && (!plan.approved || can_pay_checkout.get())
        })
    };
    let unowned_access_label = match &listing.acquisition {
        AcquisitionPolicy::Public => "Public access".to_string(),
        AcquisitionPolicy::TimedAccess { .. } => "Timed access".to_string(),
        AcquisitionPolicy::Gated if listing.price_sats > 0 => {
            format!("{} sats", listing.price_sats)
        }
        AcquisitionPolicy::Gated if listing.has_declared_price() => {
            format!("{} {}", listing.price, listing.currency)
        }
        AcquisitionPolicy::Gated => "Restricted".to_string(),
    };
    let (access_variant, access_icon) = match listing.acquisition {
        AcquisitionPolicy::Public => (StatusChipVariant::Public, Some("public")),
        AcquisitionPolicy::TimedAccess { .. } => (StatusChipVariant::TimedAccess, Some("schedule")),
        AcquisitionPolicy::Gated if listing.has_declared_price() => {
            (StatusChipVariant::Active, Some("bolt"))
        }
        AcquisitionPolicy::Gated => (StatusChipVariant::Gated, Some("lock")),
    };
    let listing_platforms = listing.platforms.clone();
    let listing_version = listing
        .specs
        .iter()
        .find(|(key, value)| key == "version" && !value.trim().is_empty())
        .map(|(_, value)| value.clone());
    let listing_release_date = format_date(listing.created_at);
    let platform_detection_required = !listing.platforms.is_empty();
    let listing_for_compatibility = listing.clone();
    let listing_for_seller = listing.clone();
    let listing_title_for_header = title.clone();
    let listing_description_for_header = description.clone();
    let listing_hero_for_header = hero_image.clone();
    let artwork_title = title.clone();

    let shareable_listing =
        (listing.source == ListingSource::Nip99Listing).then(|| listing.clone());

    view! {
        <section class="v2-detail-wrap">
            <div class="v2-detail-topline">
                <button class="v2-btn-ghost v2-detail-back" on:click=move |_| on_back.run(())>
                    <span aria-hidden="true">"<"</span>
                    "Back to browse"
                </button>
                {shareable_listing.map(|listing| view! { <ShareListingControls listing=listing /> })}
            </div>

            <div class="v2-detail-layout">
                <main class="v2-detail-main-column">
                    <header class="v2-detail-hero">
                        {move || {
                            let artwork_url = detail_presentation
                                .get()
                                .and_then(|page| {
                                    page.media
                                        .iter()
                                        .find(|item| item.role == "hero")
                                        .or_else(|| page.media.iter().find(|item| item.role == "capsule"))
                                        .map(|item| item.url.clone())
                                })
                                .or_else(|| listing_hero_for_header.clone());
                            view! {
                                <GameArtwork
                                    title=artwork_title.clone()
                                    state=artwork_state_from_url(artwork_url)
                                    role=ArtworkRole::Hero
                                />
                            }
                        }}
                        <div class="v2-detail-hero-shade" aria-hidden="true"></div>
                        <h1 class="v2-detail-title">{move || detail_presentation.get().and_then(|page| page.title).unwrap_or_else(|| listing_title_for_header.clone())}</h1>
                    </header>

                    <section class="v2-detail-section v2-detail-about" aria-labelledby="detail-about-title">
                        <p class="v2-store-kicker">"About"</p>
                        <h2 id="detail-about-title" class="sr-only">"About this game"</h2>
                        <p>{move || detail_presentation.get().and_then(|page| page.summary).filter(|value| !value.trim().is_empty()).unwrap_or_else(|| listing_description_for_header.clone())}</p>
                        <div class="v2-detail-tags">
                            {move || {
                                let values = detail_presentation
                                    .get()
                                    .map(|page| page.genres.into_iter().chain(page.features).take(8).collect::<Vec<_>>())
                                    .filter(|values| !values.is_empty())
                                    .unwrap_or_else(|| categories.clone());
                                values.into_iter().map(|category| view! { <span class="v2-chip">{category}</span> }).collect_view()
                            }}
                        </div>
                    </section>

                    <section class="v2-detail-section" aria-labelledby="detail-compatibility-title">
                        <p id="detail-compatibility-title" class="v2-store-kicker">"Compatibility"</p>
                        <div class="v2-detail-compatibility">
                            {if listing_platforms.is_empty() {
                                view! { <span class="v2-chip">"No platform declared"</span> }.into_any()
                            } else {
                                listing_platforms.iter().map(|platform| view! { <span class="v2-chip">{platform.clone()}</span> }).collect_view().into_any()
                            }}
                            <span class="v2-detail-compatibility-state" role="status" aria-live="polite">
                                {move || match listing_compatibility(&listing_for_compatibility, platform_info.get().as_ref()) {
                                    DetailCompatibility::Compatible => "Compatible with this device",
                                    DetailCompatibility::Incompatible => "Not available for this device",
                                    DetailCompatibility::NoPlatformDeclared => "Not installable on any device",
                                    DetailCompatibility::Unknown if platform_error.get() => "Device compatibility unavailable",
                                    DetailCompatibility::Unknown => "Checking this device",
                                }}
                            </span>
                        </div>
                    </section>

                    <section class="v2-detail-section" aria-labelledby="detail-release-title">
                        <p id="detail-release-title" class="v2-store-kicker">"Release info"</p>
                        <p class="v2-detail-release-info">
                            {move || {
                                let mut values = vec![detail_presentation.get().and_then(|page| page.release_date).filter(|value| !value.trim().is_empty()).unwrap_or_else(|| listing_release_date.clone())];
                                if let Some(version) = listing_version.clone() {
                                    values.push(format!("Version {version}"));
                                }
                                values.join(" · ")
                            }}
                        </p>
                    </section>

                    <section class="v2-detail-section" aria-labelledby="detail-developer-title">
                        <p id="detail-developer-title" class="v2-store-kicker">"Developer"</p>
                        {move || if profile_loading.get() {
                            view! { <p class="v2-social-meta">"Loading publisher profile..."</p> }.into_any()
                        } else {
                            let profile = seller_profile.get();
                            let store_identity = detail_presentation.get().and_then(|page| page.developer.or(page.publisher)).filter(|value| !value.trim().is_empty());
                            let display = store_identity.unwrap_or_else(|| seller_display(profile.as_ref(), &listing_for_seller));
                            let avatar = profile
                                .as_ref()
                                .and_then(|item| item.picture.as_ref())
                                .and_then(|url| valid_image_urls(std::slice::from_ref(url)).into_iter().next())
                                .unwrap_or_default();
                            let nip05 = profile.as_ref().and_then(|item| item.nip05.clone());
                            view! {
                                <div class="v2-detail-seller-identity">
                                    {if avatar.is_empty() {
                                        view! { <div class="v2-detail-seller-avatar">{display.chars().next().unwrap_or('?').to_string()}</div> }.into_any()
                                    } else {
                                        view! { <img class="v2-detail-seller-avatar" src=avatar alt="Publisher avatar" on:error=use_fallback_cover /> }.into_any()
                                    }}
                                    <div>
                                        <h3>{display}</h3>
                                        {nip05.map(|value| view! { <p class="v2-detail-publisher-verification">{value}</p> })}
                                        <p class="v2-social-meta">{truncate_chars(&publisher_npub, 28)}</p>
                                    </div>
                                </div>
                                {if profile_error.get() {
                                    view! { <p class="v2-social-meta">"Relay profile unavailable; showing the published listing identity."</p> }.into_any()
                                } else {
                                    view! { <></> }.into_any()
                                }}
                            }.into_any()
                        }}
                    </section>

                    {if !gallery_images.is_empty() {
                        view! {
                            <section class="v2-detail-media" aria-label="Game media">
                                {gallery_images.iter().map(|url| view! {
                                    <img src=url.clone() alt=format!("{title} screenshot") loading="lazy" on:error=use_fallback_cover />
                                }).collect::<Vec<_>>()}
                            </section>
                        }.into_any()
                    } else {
                        view! { <></> }.into_any()
                    }}

                    {move || detail_presentation.get().map(|presentation| view! { <StorePageRichDetail presentation=presentation /> })}

                    <section class="v2-detail-section v2-detail-description-block" aria-labelledby="detail-promotions-title">
                        <h2 id="detail-promotions-title" class="v2-store-kicker">"Promotions"</h2>
                        {move || if campaign_loading.get() {
                            view! { <p class="v2-social-meta">"Checking available promotions..."</p> }.into_any()
                        } else if let Some(error) = campaign_error.get() {
                            view! {
                                <div class="v2-detail-alert v2-detail-alert-error">
                                    <p>{format!("Could not load promotions: {error}")}</p>
                                    <button class="v2-btn-secondary" on:click=move |_| campaign_refresh.update(|generation| *generation = generation.wrapping_add(1))>
                                        "Try again"
                                    </button>
                                </div>
                            }.into_any()
                        } else if campaigns.get().is_empty() {
                            view! { <p class="v2-social-meta">"No promotions were found for this game."</p> }.into_any()
                        } else {
                            let cards = campaigns.get().into_iter().map(|campaign| view! {
                                <article class="v2-detail-campaign-card">
                                    <div>
                                        <strong>{campaign.campaign_id}</strong>
                                        <p class="v2-social-meta">
                                            {format!("{} to {}", format_date(campaign.starts_at), format_date(campaign.ends_at))}
                                        </p>
                                    </div>
                                    <span class="v2-chip">{campaign.classification}</span>
                                </article>
                            }).collect::<Vec<_>>();
                            view! { <div class="v2-detail-campaign-list">{cards}</div> }.into_any()
                        }}
                    </section>

                    <crate::ui_v2::components::AdvancedOptions title="TECHNICAL DETAILS">
                        <div class="v2-spec-grid">
                            {technical.iter().flat_map(|(label, value)| vec![
                                view! { <span>{label.clone()}</span> }.into_any(),
                                view! { <span class="v2-detail-technical-value">{value.clone()}</span> }.into_any(),
                            ]).collect::<Vec<_>>()}
                        </div>
                    </crate::ui_v2::components::AdvancedOptions>
                </main>

                <aside class="v2-detail-sidebar" style=move || {
                    if split_quote_id.get().is_some() && !purchase_confirmed.get() {
                        "position:static;max-height:none;overflow:visible"
                    } else {
                        ""
                    }
                }>
                    <section class="v2-detail-buy-panel" aria-labelledby="detail-access-title">
                    <p class="v2-store-kicker">"Access"</p>
                    <h2 id="detail-access-title" class="sr-only">"Access options"</h2>
                    <div class="v2-detail-access-states">
                        <StatusChip
                            label=unowned_access_label
                            variant=access_variant
                            icon=access_icon
                            size=StatusChipSize::Standard
                        />
                        {move || if install_complete.get() {
                            if installation_launchable.get() == Some(false) {
                                view! { <StatusChip label="Installed, not launchable" variant=StatusChipVariant::Warning icon=Some("warning") size=StatusChipSize::Compact /> }.into_any()
                            } else {
                                view! { <StatusChip label="Installed" variant=StatusChipVariant::Installed icon=Some("download_done") size=StatusChipSize::Compact /> }.into_any()
                            }
                        } else if purchase_confirmed.get() {
                            view! { <StatusChip label="Owned" variant=StatusChipVariant::Owned icon=Some("verified_user") size=StatusChipSize::Compact /> }.into_any()
                        } else if active_campaign(&campaigns.get()).is_some() {
                            view! { <StatusChip label="Free claim available" variant=StatusChipVariant::Success icon=Some("redeem") size=StatusChipSize::Compact /> }.into_any()
                        } else {
                            view! { <></> }.into_any()
                        }}
                        <Show when=move || install_complete.get() && update_available.get()>
                            <StatusChip label="Update available" variant=StatusChipVariant::UpdateAvailable icon=Some("system_update") size=StatusChipSize::Compact />
                        </Show>
                    </div>
                    <Show when=move || install_complete.get() && installation_launchable.get() == Some(false)>
                        <p class="v2-detail-access-note" role="status">"No recorded launch profile resolves to this installation. The verified files remain installed and can be uninstalled or reinstalled from Library."</p>
                    </Show>
                    <Show when=move || split_quote_id.get().is_none() || purchase_confirmed.get()>
                        <p class="v2-detail-access-note">{move || primary_explanation.get()}</p>
                    </Show>
                    {move || payment_activation.test_build_label().map(|label| view! { <p class="v2-detail-access-note" role="note" data-testid="payment-test-build-banner" style="color:oklch(0.8 0.16 60);font-weight:800">{label}</p> })}
                    <Show
                        when=move || installed_game.get().is_some_and(|game| game.launchable) && primary_action.get() == PrimaryAction::PlayGame
                        fallback=move || view! {
                            <Show when=move || split_enabled && !purchase_confirmed.get() && split_quote_id.get().is_none() && primary_action.get() == PrimaryAction::Buy>
                                <p class="v2-detail-access-note" role="note" data-testid="refund-address-notice" style="overflow-wrap:anywhere">
                                    {move || refund_notice(&refund_status.get())}
                                    {on_open_settings.map(|open| view! {
                                        " "
                                        <button type="button" class="v2-detail-inline-link" on:click=move |_| open.run(())>
                                            {move || if refund_status.get().address().is_some() { "Change in Settings" } else { "Open Settings" }}
                                        </button>
                                    })}
                                </p>
                            </Show>
                            <Show when=show_store_action><button
                                class="v2-btn-primary"
                                on:click=move |_| on_primary.run(())
                                disabled=move || !primary_enabled.get()
                            >
                                {move || if primary_action.get() == PrimaryAction::Buy && split_quote_id.get().is_some() { "Continue checkout" } else { primary_label.get() }}
                            </button></Show>
                        }
                    >
                        {move || installed_game.get().map(|installed| view! {
                            <InstallationLauncher
                                installation_id=installed.installation_id
                            />
                        })}
                    </Show>
                    // Device-local Play remains available for an installed copy even
                    // when this account must first buy or claim access.
                    <Show when=move || installed_game.get().is_some_and(|game| game.launchable) && primary_action.get() != PrimaryAction::PlayGame>
                        <Show when=move || matches!(primary_action.get(), PrimaryAction::Buy | PrimaryAction::Claim)>
                            <p class="v2-detail-access-note" role="note">"Installed on this device. The active account does not hold access to this game."</p>
                        </Show>
                        {move || installed_game.get().map(|installed| view! { <InstallationLauncher installation_id=installed.installation_id /> })}
                    </Show>
                    // Updating downloads a new build, which requires this account's
                    // access; a device-local copy alone does not grant it.
                    <Show when=move || installed_game.get().is_some() && update_requires_no_acquisition(primary_action.get()) && !cfg!(all(target_arch = "wasm32", feature = "web"))>
                        <button
                            style="margin-top:10px;padding:11px 20px;background:transparent;border:1px solid oklch(0.5 0.13 210);color:oklch(0.8 0.13 210);font:800 13px ui-monospace,monospace;border-radius:5px"
                            disabled=move || operation_blocks_dispatch(operation.get()) || listing_validation_loading.get() || listing_validation_error.get() || auth.npub.get().is_none()
                            on:click=move |_| on_download.run(())
                        >{move || if update_available.get() { "UPDATE NOW" } else { "CHECK & UPDATE" }}</button>
                        <p style="color:oklch(0.68 0.01 60);font:400 12.5px/1.6 ui-monospace,monospace">{move || if update_available.get() {
                            "The publisher released a new build. Your current version stays intact until the replacement is verified and installed."
                        } else {
                            "Installs the latest signed build if it changed. Your current version stays intact until the replacement is verified and installed."
                        }}</p>
                    </Show>
                    <Show when=move || install_state_error.get() || retained_state_error.get()>
                        <button class="v2-btn-secondary" disabled=move || install_state_loading.get() || retained_state_loading.get() on:click=move |_| install_state_refresh.update(|generation| *generation = generation.wrapping_add(1))>
                            {move || if install_state_loading.get() || retained_state_loading.get() { "Checking..." } else { "Retry device status" }}
                        </button>
                    </Show>
                    <Show when=move || listing_validation_error.get()>
                        <button class="v2-btn-secondary" disabled=move || listing_validation_loading.get() on:click=move |_| listing_validation_refresh.update(|generation| *generation = generation.wrapping_add(1))>
                            {move || if listing_validation_loading.get() { "Validating..." } else { "Retry listing validation" }}
                        </button>
                    </Show>
                    <Show when=move || platform_detection_required && platform_error.get() && !cfg!(feature = "web")>
                        <button class="v2-btn-secondary" disabled=move || platform_loading.get() on:click=move |_| platform_refresh.update(|generation| *generation = generation.wrapping_add(1))>
                            {move || if platform_loading.get() { "Checking..." } else { "Retry compatibility check" }}
                        </button>
                    </Show>
                    <Show when=move || {
                        show_add_to_library(
                            &listing,
                            auth.npub.get().is_some(),
                            cfg!(all(target_arch = "wasm32", feature = "web")),
                            install_game_coordinate.is_some(),
                            library_loading.get() || ownership_loading.get(),
                            library_added.get(),
                            purchase_confirmed.get(),
                        )
                    }>
                        <button
                            class="v2-btn-secondary"
                            on:click=move |_| on_add_to_library.run(())
                            disabled=move || operation_blocks_dispatch(operation.get())
                        >
                            "Add to Library"
                        </button>
                    </Show>
                    <Show when=move || !cfg!(feature = "web") && split_quote_id.get().is_some() && !purchase_confirmed.get() && wallet.metadata.get().is_none()>
                        <crate::ui_v2::nwc_wallet::NwcWalletPanel checkout=true />
                    </Show>
                    <Show when=move|| split_enabled && !purchase_confirmed.get()>
                        {move || payment_activation.buyer_label().map(|label| view! { <p class="v2-social-meta">{label}</p> })}
                    </Show>
                    {move || if operation.get() != DetailOperation::Idle {
                        view! { <p class="v2-detail-status">{operation_status(operation.get())}</p> }.into_any()
                    } else {
                        view! { <></> }.into_any()
                    }}
                    {move || buy_error.get().map(|error| view! {
                        <p class="v2-detail-alert v2-detail-alert-error">{error}</p>
                    })}
                    {move || success_message.get().map(|message| view! {
                        <p class="v2-detail-alert v2-detail-alert-success">{message}</p>
                    })}

                    {move || pending_claim.get().map(|campaign| {
                        let claim_campaign = campaign.clone();
                        let on_claim = on_claim.clone();
                        view! {
                            <div class="v2-detail-confirm">
                                <strong>"Confirm permanent access claim"</strong>
                                <p class="v2-social-meta">
                                    {format!("Campaign {} is active until {}.", campaign.campaign_id, format_date(campaign.ends_at))}
                                </p>
                                <button class="v2-btn-primary" on:click=move |_| on_claim.run(claim_campaign.clone())>
                                    "Confirm claim"
                                </button>
                                <button class="v2-btn-ghost" on:click=move |_| pending_claim.set(None)>
                                    "Cancel"
                                </button>
                            </div>
                        }
                    })}

                    {move || split_quote_id.get().map(|quote_id|view!{
                        <crate::ui_v2::components::PurchasePlanPanel quote_id=quote_id server_url=plan_server_url.clone()
                            external_refresh=plan_refresh
                            on_review=Callback::new(move |plan:Option<crate::tauri_bridge::PurchasePlanReview>| {
                                if plan.as_ref().is_some_and(|p|p.purchase_completed) { ownership_refresh.update(|v| *v = v.wrapping_add(1)); }
                                split_plan.set(plan);
                            })
                            on_recovered=Callback::new(move |()| ownership_refresh.update(|v| *v = v.wrapping_add(1)))/>
                    })}
                    <Show when=move || !purchase_confirmed.get() && can_pay_checkout.get()>
                        <button class="v2-btn-primary"
                            on:click=move |_| on_pay_nwc.run(())
                            disabled=move || !wallet.payment_available() || operation_blocks_dispatch(operation.get()) || !payment_activation.buyer_enabled()
                        >{move || split_leg_label.get().map(|label| format!("PAY {}",label.to_uppercase())).unwrap_or_else(|| "PAY NEXT INVOICE".into())}</button>
                    </Show>
                    <Show when=move||split_enabled && split_quote_id.get().is_some() && !purchase_confirmed.get()>
                        <crate::ui_v2::components::AdvancedOptions title="PAYMENT HELP">
                            <button data-testid="detail-safe-recovery" style="padding:10px 14px;border:1px solid oklch(0.5 0.13 210);background:transparent;color:oklch(0.8 0.14 195);font:800 11px ui-monospace,monospace;border-radius:4px" disabled=move||operation_blocks_dispatch(operation.get()) on:click=move |_|on_safe_recovery.run(())>"CHECK EXISTING PAYMENT"</button>
                            <Show when=move || show_invoice.get() || split_plan.get().is_some_and(|p| p.legs.iter().any(|leg| leg.attempt_id.is_some()))>
                                <crate::ui_v2::components::AdvancedOptions title="CONFIRM PAYMENT MANUALLY" description="Use this only if your wallet provides a payment proof (preimage) and automatic confirmation has not worked. Paste the proof below; do not pay the invoice again.">
                                <label for="manual-payment-attempt">"Original payment attempt"</label>
                                <select id="manual-payment-attempt" class="v2-input"
                                    prop:value=move || split_attempt_id.get().unwrap_or_default()
                                    on:change:target=move |event| {
                                        let value = event.target().value();
                                        split_attempt_id.set((!value.is_empty()).then_some(value));
                                        show_invoice.set(false);
                                    }>
                                    <option value="">"Select the original attempt"</option>
                                    {move || split_plan.get().into_iter().flat_map(|plan| plan.legs)
                                        .filter_map(|leg| leg.attempt_id.map(|id| view! { <option value=id>{crate::ui_v2::components::purchase_plan::payment_recipient_label(&leg.leg_id)}</option> }))
                                        .collect_view()}
                                </select>
                                <label for="manual-payment-proof">"Payment proof (preimage)"</label>
                                <input
                                    id="manual-payment-proof"
                                    class="v2-input"
                                    type="text"
                                    aria-label="Payment preimage"
                                    placeholder="Payment preimage"
                                    prop:value=move || manual_preimage.get()
                                    on:input:target=move |event| manual_preimage.set(event.target().value())
                                />
                                <button class="v2-btn-secondary" on:click=move |_| on_confirm_manual.run(())>
                                    "Confirm manual payment"
                                </button>
                                </crate::ui_v2::components::AdvancedOptions>
                            </Show>
                        </crate::ui_v2::components::AdvancedOptions>
                    </Show>

                    <div class="v2-detail-buy-meta">
                        <span>{release_label.clone()}</span>
                        <crate::ui_v2::components::AdvancedOptions title="PROTOCOL DETAILS">
                            <span>{format!("Protocol: {protocol_label}")}</span>
                        </crate::ui_v2::components::AdvancedOptions>
                    </div>
                    </section>

                    <Show when=move || purchase_confirmed.get()>
                        <section class="v2-detail-ownership-panel" aria-labelledby="detail-ownership-title">
                            <p id="detail-ownership-title" class="v2-store-kicker">"Ownership status"</p>
                            <p>"Permanent access is recorded for the active account."</p>
                        </section>
                    </Show>
                </aside>
            </div>

            <Dialog
                id="install-dialog"
                open=Signal::derive(move || install_flow.get().is_some())
                title=Signal::derive(move || install_flow.get().map(|flow| flow.title().to_string()).unwrap_or_default())
                kicker=Signal::derive(move || install_flow.get().map(|flow| flow.kicker().to_string()).unwrap_or_default())
                title_live=true
                width=DialogWidth::Standard
                // An install attempt cannot be cancelled by the current
                // installer, so the dialog refuses dismissal while one runs
                // rather than leaving the operation orphaned.
                policy=install_close_contract().0
                dismissal=install_close_contract().1
                busy=Signal::derive(move || install_attempt_active.get())
                close_label="Close installation status"
                close_blocked_hint="Cancellation is unavailable in the current installer, so this window stays open until the active operation finishes."
                on_close=UnsyncCallback::new(move |request: DialogCloseRequest| {
                    // While an attempt is active this resolves to Ignore, so
                    // Escape and the close control do nothing at all.
                    if request.action == DialogCloseAction::Dismiss {
                        install_flow.set(None);
                    }
                })
                actions={
                    let retry_primary = StoredValue::new_local(retry_primary.clone());
                    let decision_for_retry = StoredValue::new_local(decision_for_retry.clone());
                    move || view! {
                        {move || install_flow.get().map(|flow| {
                            let retry_primary = retry_primary.get_value();
                            let retry_allowed = install_retry_allowed(
                                (decision_for_retry.get_value())().action,
                            );
                            match flow {
                                InstallFlowState::Installed => view! {
                                    <button class="v2-btn-primary" on:click=move |_| install_flow.set(None)>"Close"</button>
                                }.into_any(),
                                InstallFlowState::Failed(failure) => view! {
                                    // Retry and close stay distinct actions.
                                    {(failure.retryable && retry_allowed).then(|| view! {
                                        <button class="v2-btn-primary" disabled=move || operation_blocks_dispatch(operation.get()) on:click=move |_| retry_primary.run(())>"Retry installation"</button>
                                    })}
                                    <button class="v2-btn-secondary" disabled=move || operation_blocks_dispatch(operation.get()) on:click=move |_| install_flow.set(None)>"Close"</button>
                                }.into_any(),
                                _ => view! { <></> }.into_any(),
                            }
                        })}
                    }
                }
            >
                {move || install_flow.get().map(|flow| {
                    match flow {
                        InstallFlowState::Preparing => view! {
                            <p>"Resolving current access and the signed artifact source."</p>
                            <div class="v2-install-progress v2-install-progress-indeterminate" role="progressbar" aria-label="Preparing installation"></div>
                            <p class="arc-dialog-note">"This window stays open while the active operation is running."</p>
                        }.into_any(),
                        InstallFlowState::Downloading { bytes, total } => {
                            let percent = download_progress_percent(bytes, total);
                            let transferred = total.map(|total| format!("{} of {}", format_download_bytes(bytes.min(total)), format_download_bytes(total)));
                            view! {
                                {if let Some(percent) = percent {
                                    view! {
                                        <div class="v2-install-progress" role="progressbar" aria-label="Artifact download progress" aria-valuemin="0" aria-valuemax="100" aria-valuenow=percent.to_string()>
                                            <span style=format!("width: {percent}%")></span>
                                        </div>
                                        <div class="v2-install-progress-copy"><strong>{format!("{percent}%")}</strong><span>{transferred.unwrap_or_default()}</span></div>
                                    }.into_any()
                                } else {
                                    view! {
                                        <div class="v2-install-progress v2-install-progress-indeterminate" role="progressbar" aria-label="Artifact download progress"></div>
                                        <div class="v2-install-progress-copy">
                                            <strong>{if bytes == 0 { "Connecting".to_string() } else { format_download_bytes(bytes) }}</strong>
                                            <span>{if bytes == 0 { "Waiting for the download server" } else { "Total size not reported by the server" }}</span>
                                        </div>
                                    }.into_any()
                                }}
                            }.into_any()
                        }
                        InstallFlowState::Verifying => view! {
                            <p>"The download finished. Arcadestr is verifying the exact package hash."</p>
                            <div class="v2-install-progress v2-install-progress-indeterminate" role="progressbar" aria-label="Verifying artifact integrity"></div>
                            <p class="arc-dialog-note">"Installation begins only after integrity verification succeeds."</p>
                        }.into_any(),
                        InstallFlowState::Installing => view! {
                            <p>"The verified package is being extracted into Arcadestr's managed installation directory."</p>
                            <div class="v2-install-progress v2-install-progress-indeterminate" role="progressbar" aria-label="Installing game"></div>
                            <p class="arc-dialog-note">"Cancellation is unavailable while installation is active."</p>
                        }.into_any(),
                        InstallFlowState::Completing => view! {
                            <p>"The installer reported completion. Arcadestr is waiting for the command result and local registry commit."</p>
                            <div class="v2-install-progress v2-install-progress-indeterminate" role="progressbar" aria-label="Completing installation"></div>
                        }.into_any(),
                        InstallFlowState::Installed => view! {
                            <p role="status">"The game is installed and recorded on this device."</p>
                        }.into_any(),
                        InstallFlowState::Failed(failure) => view! {
                            <p role="alert">{failure.message}</p>
                        }.into_any(),
                    }
                })}
            </Dialog>
        </section>
    }
}

/// Isolated real-component fixture. Production builds contain no synthetic account controls.
#[cfg(all(debug_assertions, not(feature = "web")))]
#[component]
pub fn ClaimSessionPreview() -> impl IntoView {
    use nostr::nips::nip19::ToBech32;
    let auth = AuthContext::new();
    let alice = nostr::PublicKey::from_hex(
        "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
    )
    .expect("synthetic public key")
    .to_bech32()
    .expect("synthetic npub");
    let bob = nostr::PublicKey::from_hex(
        "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
    )
    .expect("synthetic public key")
    .to_bech32()
    .expect("synthetic npub");
    auth.npub.set(Some(alice.clone()));
    provide_context(auth.clone());
    provide_context(crate::ui_v2::nwc_wallet::NwcWalletContext::new());
    crate::ui_v2::payment_activation::provide_payment_activation();
    let listing = GameListing {
        id: "claim-session".into(),
        source: ListingSource::Nip99Listing,
        title: "Isolated claim session fixture".into(),
        description: "Mock IPC only".into(),
        images: vec![],
        download_url: String::new(),
        price: 1.0,
        currency: "SATS".into(),
        price_sats: 1,
        quantity: None,
        tags: vec![],
        specs: vec![("server".into(), "https://claim.example.test".into())],
        publisher_npub: alice.clone(),
        stall_id: String::new(),
        stall_name: None,
        lud16: "fixture@example.test".into(),
        event_id: Some("11".repeat(32)),
        created_at: 100,
        platforms: vec!["linux-x86_64".into()],
        nip94_event_id: None,
        acquisition: AcquisitionPolicy::Gated,
        campaigns: vec![],
        is_owned: false,
        nip99_raw_event_json: None,
    };
    let reset_auth = auth.clone();
    let switch_auth = auth.clone();
    let logout_auth = auth.clone();
    let reconnect_auth = auth.clone();
    view! {
        <main style="max-width:1440px;margin:0 auto;background:#0b0b0d;color:#fff;font-family:ui-monospace,monospace">
            <div style="display:flex;gap:12px;padding:16px;flex-wrap:wrap">
                <button data-testid="claim-switch" style="padding:9px 14px;border:1px solid oklch(0.5 0.13 210);background:transparent;color:oklch(0.8 0.13 210);font:800 11px ui-monospace,monospace;border-radius:4px" on:click=move |_| {switch_auth.begin_auth_flow();switch_auth.npub.set(Some(bob.clone()));}>"SWITCH ACCOUNT"</button>
                <button data-testid="claim-return" style="padding:9px 14px;border:1px solid oklch(0.5 0.13 210);background:transparent;color:oklch(0.8 0.13 210);font:800 11px ui-monospace,monospace;border-radius:4px" on:click=move |_| {reset_auth.begin_auth_flow();reset_auth.npub.set(Some(alice.clone()));}>"RETURN TO BUYER"</button>
                <button data-testid="claim-logout" style="padding:9px 14px;border:1px solid oklch(0.5 0.13 210);background:transparent;color:oklch(0.8 0.13 210);font:800 11px ui-monospace,monospace;border-radius:4px" on:click=move |_| {logout_auth.begin_auth_flow();logout_auth.npub.set(None);}>"LOG OUT"</button>
                <button data-testid="claim-reconnect" style="padding:9px 14px;border:1px solid oklch(0.5 0.13 210);background:transparent;color:oklch(0.8 0.13 210);font:800 11px ui-monospace,monospace;border-radius:4px" on:click=move |_| {reconnect_auth.begin_auth_flow();}>"REPLACE SESSION"</button>
            </div>
            <GameDetailView listing=listing on_back=Callback::new(|()| {})/>
        </main>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_active_install_attempt_cannot_be_dismissed() {
        use crate::ui_v2::components::{resolve_close, DialogCloseAction, DialogCloseSource};

        let (policy, dismissal) = install_close_contract();
        for source in [
            DialogCloseSource::Escape,
            DialogCloseSource::Backdrop,
            DialogCloseSource::CloseButton,
            DialogCloseSource::Cancel,
        ] {
            assert_eq!(
                resolve_close(policy, dismissal, true, source),
                DialogCloseAction::Ignore,
                "{source:?} must not interrupt an active install"
            );
        }
    }

    #[test]
    fn a_finished_install_dialog_can_be_closed() {
        use crate::ui_v2::components::{resolve_close, DialogCloseAction, DialogCloseSource};

        let (policy, dismissal) = install_close_contract();
        assert_eq!(
            resolve_close(policy, dismissal, false, DialogCloseSource::Escape),
            DialogCloseAction::Dismiss
        );
        assert_eq!(
            resolve_close(policy, dismissal, false, DialogCloseSource::CloseButton),
            DialogCloseAction::Dismiss
        );
    }

    #[test]
    fn the_install_dialog_never_offers_an_unsupported_cancellation() {
        use crate::ui_v2::components::{resolve_close, DialogCloseAction, DialogCloseSource};

        let (policy, dismissal) = install_close_contract();
        // No confirmation prompt: there is no installer cancellation to
        // confirm, and offering one would be a lie.
        assert_ne!(
            resolve_close(policy, dismissal, true, DialogCloseSource::Escape),
            DialogCloseAction::RequestConfirmation
        );
        let source = include_str!("game_detail.rs");
        assert!(source.contains("Cancellation is unavailable in the current installer"));
    }

    #[test]
    fn retry_and_close_remain_distinct_install_actions() {
        let source = include_str!("game_detail.rs");
        assert!(source.contains(r#">"Retry installation"</button>"#));
        assert!(source.contains(r#">"Close"</button>"#));
    }

    fn listing(acquisition: AcquisitionPolicy) -> GameListing {
        GameListing {
            id: "game-id".to_string(),
            source: ListingSource::Nip99Listing,
            title: "Game".to_string(),
            description: "Description".to_string(),
            images: Vec::new(),
            download_url: String::new(),
            price: 1000.0,
            currency: "SATS".to_string(),
            price_sats: 1000,
            quantity: None,
            tags: Vec::new(),
            specs: Vec::new(),
            publisher_npub: "npub1publisher".to_string(),
            stall_id: String::new(),
            stall_name: None,
            lud16: "seller@example.org".to_string(),
            event_id: None,
            created_at: 100,
            platforms: Vec::new(),
            nip94_event_id: None,
            acquisition,
            campaigns: Vec::new(),
            is_owned: false,
            #[cfg(debug_assertions)]
            nip99_raw_event_json: None,
        }
    }

    #[test]
    fn installation_compatibility_requires_a_normalized_platform_claim() {
        let mut value = listing(AcquisitionPolicy::Public);
        let windows = PlatformInfo {
            os: "windows".to_string(),
            arch: "amd64".to_string(),
        };
        assert_eq!(
            listing_compatibility(&value, Some(&windows)),
            DetailCompatibility::NoPlatformDeclared
        );
        assert_eq!(
            listing_compatibility(&value, None),
            DetailCompatibility::NoPlatformDeclared
        );
        value.platforms = vec!["WIN64-X64".to_string()];
        assert_eq!(
            listing_compatibility(&value, Some(&windows)),
            DetailCompatibility::Compatible
        );
    }

    fn campaign(classification: &str) -> DiscoveredCampaign {
        DiscoveredCampaign {
            root_event_id: "root".to_string(),
            campaign_id: "launch".to_string(),
            starts_at: 50,
            ends_at: 150,
            classification: classification.to_string(),
            event_id: Some("current".to_string()),
            predecessor_event_id: None,
            mode: "claim".to_string(),
        }
    }

    fn decision(
        listing: &GameListing,
        owned: bool,
        installed: bool,
        campaigns: &[DiscoveredCampaign],
        campaign_loading: bool,
        compatibility: DetailCompatibility,
        operation: DetailOperation,
        standalone_web: bool,
        now: u64,
    ) -> PrimaryActionDecision {
        select_primary_action(
            listing,
            owned,
            if installed {
                LocalGameState::Installed { launchable: true }
            } else {
                LocalGameState::NotInstalled {
                    exact_package_cached: false,
                }
            },
            false,
            campaigns,
            campaign_loading,
            compatibility,
            operation,
            standalone_web,
            true,
            now,
        )
    }

    #[test]
    fn split_checkout_uses_signed_quote_not_legacy_profile_payment_address() {
        let mut value = listing(AcquisitionPolicy::Gated);
        value.lud16.clear();
        value
            .specs
            .push((format!("adp_terms:{}", "a".repeat(64)), "b".repeat(64)));
        value
            .specs
            .push(("server".into(), "https://distribution.example".into()));
        let result = decision(
            &value,
            false,
            false,
            &[],
            false,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            100,
        );
        assert_eq!(result.action, PrimaryAction::Buy);
        assert!(result.enabled);
        value.specs.clear();
        let legacy = decision(
            &value,
            false,
            false,
            &[],
            false,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            100,
        );
        assert_eq!(legacy.action, PrimaryAction::NoPaymentAddress);
        assert!(!legacy.enabled);
    }

    #[test]
    fn adp_server_url_prefers_listing_server_metadata() {
        let specs = vec![("server".to_string(), "http://localhost:9099/".to_string())];

        assert_eq!(
            adp_server_url(&specs, ""),
            Some("http://localhost:9099".to_string())
        );
    }

    #[test]
    fn adp_server_url_falls_back_to_legacy_download_url() {
        assert_eq!(
            adp_server_url(&[], "https://dist.example.com/game/publisher/game-v1"),
            Some("https://dist.example.com".to_string())
        );
    }

    #[test]
    fn adp_server_url_skips_malformed_server_metadata() {
        let specs = vec![
            ("server".to_string(), "https://?missing-host".to_string()),
            (
                "server".to_string(),
                "https://dist.example.com/".to_string(),
            ),
        ];

        assert_eq!(
            adp_server_url(&specs, ""),
            Some("https://dist.example.com".to_string())
        );
        assert_eq!(
            adp_server_url(
                &[("server".to_string(), "https://?missing-host".to_string(),)],
                "https://legacy.example.com/game/publisher/game-v1",
            ),
            Some("https://legacy.example.com".to_string())
        );
    }

    #[test]
    fn durable_ownership_precedes_campaign_and_purchase() {
        let listing = listing(AcquisitionPolicy::Gated);
        let campaigns = vec![campaign("active")];

        assert_eq!(
            decision(
                &listing,
                true,
                false,
                &campaigns,
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                false,
                100,
            )
            .action,
            PrimaryAction::Download
        );
    }

    #[test]
    fn active_campaign_precedes_paid_purchase() {
        let listing = listing(AcquisitionPolicy::Gated);

        assert_eq!(
            decision(
                &listing,
                false,
                false,
                &[campaign("active")],
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                false,
                100,
            )
            .action,
            PrimaryAction::Claim
        );
    }

    #[test]
    fn campaign_lookup_blocks_purchase_until_precedence_is_known() {
        let listing = listing(AcquisitionPolicy::Gated);
        let result = decision(
            &listing,
            false,
            false,
            &[],
            true,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            100,
        );

        assert_eq!(result.action, PrimaryAction::Unavailable);
        assert!(!result.enabled);
    }

    #[test]
    fn timed_access_respects_both_boundaries_without_creating_ownership() {
        let listing = listing(AcquisitionPolicy::TimedAccess {
            starts_at: 100,
            ends_at: 200,
        });
        let action_at = |now| {
            decision(
                &listing,
                false,
                false,
                &[],
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                false,
                now,
            )
            .action
        };

        assert_eq!(action_at(99), PrimaryAction::TimedUpcoming);
        assert_eq!(action_at(100), PrimaryAction::Download);
        assert_eq!(action_at(199), PrimaryAction::Download);
        assert_eq!(action_at(200), PrimaryAction::TimedExpired);
    }

    #[test]
    fn owned_listing_without_platform_tag_is_not_installable_rather_than_pending() {
        let listing = listing(AcquisitionPolicy::Gated);
        let result = decision(
            &listing,
            true,
            false,
            &[],
            false,
            DetailCompatibility::NoPlatformDeclared,
            DetailOperation::Idle,
            false,
            100,
        );
        assert_eq!(result.label, "Not installable");
        assert!(!result.enabled);
        assert!(!result.explanation.contains("detection"));
    }

    #[test]
    fn local_installation_never_hides_acquisition_for_an_unentitled_account() {
        let mut paid = listing(AcquisitionPolicy::Gated);
        paid.specs
            .push(("adp_terms:operator".into(), "terms".into()));
        let run = |owned, installed, campaigns: &[DiscoveredCampaign]| {
            decision(
                &paid,
                owned,
                installed,
                campaigns,
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                false,
                100,
            )
            .action
        };
        // Account A owns and installed it; account B shares the device.
        assert_eq!(run(true, true, &[]), PrimaryAction::PlayGame);
        assert_eq!(run(false, true, &[]), PrimaryAction::Buy);
        assert_eq!(
            run(false, true, &[campaign("active")]),
            PrimaryAction::Claim
        );
        assert_eq!(run(true, false, &[]), PrimaryAction::Download);
        assert_eq!(run(false, false, &[]), PrimaryAction::Buy);
        // Public and active timed listings need no acquisition: Play stays.
        let public = listing(AcquisitionPolicy::Public);
        assert_eq!(
            decision(
                &public,
                false,
                true,
                &[],
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                false,
                100
            )
            .action,
            PrimaryAction::PlayGame
        );
        let ended = listing(AcquisitionPolicy::TimedAccess {
            starts_at: 10,
            ends_at: 50,
        });
        assert_eq!(
            decision(
                &ended,
                false,
                true,
                &[],
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                false,
                100
            )
            .action,
            PrimaryAction::TimedExpired
        );
        assert!(update_requires_no_acquisition(run(true, true, &[])));
        assert!(!update_requires_no_acquisition(run(false, true, &[])));
        assert!(!update_requires_no_acquisition(run(
            false,
            true,
            &[campaign("active")]
        )));
        // While a switched account's ownership is unresolved, never show Play.
        let checking = select_primary_action(
            &paid,
            false,
            LocalGameState::Installed { launchable: true },
            true,
            &[],
            false,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            true,
            100,
        );
        assert_eq!(checking.action, PrimaryAction::CheckingOwnership);
    }

    #[test]
    fn installed_game_precedes_compatibility_and_launches() {
        let listing = listing(AcquisitionPolicy::Public);
        assert_eq!(
            decision(
                &listing,
                false,
                true,
                &[],
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                false,
                100,
            )
            .action,
            PrimaryAction::PlayGame
        );
        assert_eq!(
            decision(
                &listing,
                false,
                false,
                &[],
                false,
                DetailCompatibility::Incompatible,
                DetailOperation::Idle,
                false,
                100,
            )
            .action,
            PrimaryAction::Incompatible
        );
    }

    #[test]
    fn gated_listing_requires_price_and_payment_address() {
        let mut listing = listing(AcquisitionPolicy::Gated);
        listing.lud16.clear();
        assert_eq!(
            decision(
                &listing,
                false,
                false,
                &[],
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                false,
                100,
            )
            .action,
            PrimaryAction::NoPaymentAddress
        );

        listing.price_sats = 0;
        assert_eq!(
            decision(
                &listing,
                false,
                false,
                &[],
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                false,
                100,
            )
            .action,
            PrimaryAction::Unavailable
        );

        listing.price = 9.99;
        listing.currency = "USD".to_string();
        let unsupported_currency = decision(
            &listing,
            false,
            false,
            &[],
            false,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            100,
        );
        assert_eq!(unsupported_currency.action, PrimaryAction::Unavailable);
        assert_eq!(unsupported_currency.label, "Purchase unavailable");
    }

    #[test]
    fn payment_response_must_match_initiating_account() {
        assert!(account_response_is_current(Some("npub-a"), "npub-a"));
        assert!(!account_response_is_current(Some("npub-b"), "npub-a"));
        assert!(!account_response_is_current(None, "npub-a"));
    }

    #[test]
    fn managed_checkout_has_no_invoice_export_or_generic_payment_route() {
        let source = include_str!("game_detail.rs");
        let payment = source
            .split("let on_pay_nwc =")
            .nth(1)
            .expect("NWC callback")
            .split("let on_confirm_manual =")
            .next()
            .expect("NWC body");
        assert!(payment.contains("wallet.payment_available()"));
        assert!(payment.contains("invoke_pay_purchase_leg(PayPurchaseLegRequest"));
        assert!(payment.contains("expected_account_pubkey"));
        assert!(payment.contains("wallet.finish_payment(wallet_generation)"));
        assert!(payment.contains("refresh_after_payment.run(response)"));
        assert!(!payment.contains("connection_string"));
        for forbidden in [
            "bolt11",
            "on_copy_invoice",
            "on_open_wallet",
            "invoke_request_lnurl_invoice",
        ] {
            assert!(!source
                .lines()
                .take_while(|line| *line != "#[cfg(test)]")
                .any(|line| line.contains(forbidden)));
        }
        let confirmation = source
            .split("let confirm_with_preimage =")
            .nth(1)
            .expect("shared confirmation")
            .split("let on_pay_nwc =")
            .next()
            .expect("confirmation body");
        assert!(confirmation.contains("invoke_submit_split_payment(SubmitSplitPaymentRequest"));
        let manual = source
            .split("let on_confirm_manual =")
            .nth(1)
            .expect("manual confirmation")
            .split("let on_download =")
            .next()
            .expect("manual body");
        assert!(manual.contains("confirm_with_preimage(preimage)"));
    }

    #[test]
    fn standalone_web_and_busy_operations_are_non_interactive() {
        let listing = listing(AcquisitionPolicy::Public);
        assert_eq!(
            decision(
                &listing,
                false,
                false,
                &[],
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Idle,
                true,
                100,
            )
            .action,
            PrimaryAction::UnsupportedWeb
        );
        assert_eq!(
            decision(
                &listing,
                false,
                false,
                &[],
                false,
                DetailCompatibility::Compatible,
                DetailOperation::Installing,
                false,
                100,
            )
            .action,
            PrimaryAction::Busy(DetailOperation::Installing)
        );
    }

    #[test]
    fn native_acquisition_requires_an_authenticated_account() {
        let listing = listing(AcquisitionPolicy::Public);
        let result = select_primary_action(
            &listing,
            false,
            LocalGameState::NotInstalled {
                exact_package_cached: false,
            },
            false,
            &[],
            false,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            false,
            100,
        );

        assert_eq!(result.action, PrimaryAction::SignIn);
        assert!(!result.enabled);
    }

    #[test]
    fn local_installation_lookup_blocks_duplicate_downloads_until_resolved() {
        let listing = listing(AcquisitionPolicy::Public);
        let loading = select_primary_action(
            &listing,
            false,
            LocalGameState::Loading,
            false,
            &[],
            false,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            true,
            100,
        );
        assert_eq!(loading.action, PrimaryAction::CheckingInstallation);
        assert!(!loading.enabled);

        let failed = select_primary_action(
            &listing,
            false,
            LocalGameState::Unavailable,
            false,
            &[],
            false,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            true,
            100,
        );
        assert_eq!(failed.action, PrimaryAction::LocalStateUnavailable);
        assert!(!failed.enabled);
    }

    #[test]
    fn public_game_actions_add_to_library_or_download() {
        let public = listing(AcquisitionPolicy::Public);
        let result = select_primary_action(
            &public,
            false,
            LocalGameState::NotInstalled {
                exact_package_cached: false,
            },
            false,
            &[],
            false,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            true,
            100,
        );

        assert_eq!(result.action, PrimaryAction::Download);
        assert_eq!(result.label, "Download");
        assert!(install_retry_allowed(result.action));
        let cached = select_primary_action(
            &public,
            false,
            LocalGameState::NotInstalled {
                exact_package_cached: true,
            },
            false,
            &[],
            false,
            DetailCompatibility::Compatible,
            DetailOperation::Idle,
            false,
            true,
            100,
        );
        assert_eq!(cached.action, PrimaryAction::Install);
        assert_eq!(cached.label, "Install");
        assert!(cached.enabled);
        assert!(install_retry_allowed(cached.action));
        assert!(show_add_to_library(
            &public, true, false, true, false, false, false
        ));
        assert!(!show_add_to_library(
            &public, true, false, true, false, true, false
        ));
        assert!(!show_add_to_library(
            &public, true, false, true, false, false, true
        ));

        let gated = listing(AcquisitionPolicy::Gated);
        assert!(!show_add_to_library(
            &gated, true, false, true, false, false, false
        ));
    }

    #[test]
    fn download_progress_is_determinate_only_with_a_reliable_total() {
        assert_eq!(download_progress_percent(25, Some(100)), Some(25));
        assert_eq!(download_progress_percent(150, Some(100)), Some(100));
        assert_eq!(download_progress_percent(25, None), None);
        assert_eq!(download_progress_percent(25, Some(0)), None);

        let downloading = install_flow_from_progress(&InstallProgressPayload {
            game_coordinate: "30402:publisher:game".into(),
            phase: InstallProgressPhase::Downloading,
            bytes: 25,
            total: Some(100),
        });
        assert_eq!(
            downloading,
            InstallFlowState::Downloading {
                bytes: 25,
                total: Some(100)
            }
        );
    }

    #[test]
    fn install_progress_maps_every_authoritative_phase_without_faking_completion() {
        let verifying = install_flow_from_progress(&InstallProgressPayload {
            game_coordinate: "30402:publisher:game".into(),
            phase: InstallProgressPhase::Verifying,
            bytes: 100,
            total: Some(100),
        });
        assert_eq!(verifying, InstallFlowState::Verifying);

        let installing = install_flow_from_progress(&InstallProgressPayload {
            game_coordinate: "30402:publisher:game".into(),
            phase: InstallProgressPhase::Installing,
            bytes: 100,
            total: Some(100),
        });
        assert_eq!(installing, InstallFlowState::Installing);

        let complete_event = install_flow_from_progress(&InstallProgressPayload {
            game_coordinate: "30402:publisher:game".into(),
            phase: InstallProgressPhase::Complete,
            bytes: 100,
            total: Some(100),
        });
        assert_eq!(complete_event, InstallFlowState::Completing);
        assert_ne!(complete_event, InstallFlowState::Installed);
    }

    #[test]
    fn install_failures_use_safe_actionable_categories() {
        let integrity = install_failure_presentation(
            "hash mismatch at /private/home/player/downloads/game.bin; quarantined",
        );
        assert_eq!(integrity.title, "Integrity verification failed");
        assert!(integrity.retryable);
        assert!(!integrity.message.contains("/private/"));

        let auth = install_failure_presentation("ownership authorization rejected");
        assert_eq!(auth.title, "Installation authorization failed");
        assert!(auth.retryable);
        assert!(auth.message.contains("installation did not begin"));

        let storage = install_failure_presentation("insufficient_storage: 1024 bytes required");
        assert_eq!(storage.title, "Not enough storage");
        assert!(storage.retryable);

        let handles = install_failure_presentation(
            "I/O error while creating extracted file: Too many open files (os error 24)",
        );
        assert_eq!(handles.title, "Installer resource limit reached");
        assert!(!handles.retryable);
        assert!(!handles.message.contains("os error"));

        let unsupported = install_failure_presentation("unsupported platform");
        assert!(!unsupported.retryable);
    }

    #[test]
    fn ratio_install_rejection_survives_typed_transport_to_modal() {
        let error = InstallCommandError::CompressionRatioExceeded;
        let value = serde_json::to_value(error).expect("serialize command rejection");
        assert_eq!(
            value,
            serde_json::json!({"code": "compression_ratio_exceeded"})
        );
        let error = serde_json::from_value(value).expect("decode command rejection");
        let failure = install_command_failure_presentation(&error);
        assert_eq!(failure.title, "Package rejected for safety");
        assert_eq!(failure.message, "The package was rejected because its decompression ratio exceeds safety limits. It was not installed.");
        assert!(!failure.retryable);
        assert_eq!(
            InstallFlowState::Failed(failure).title(),
            "Package rejected for safety"
        );

        let unrelated = InstallCommandError::Other {
            message: "CompressionRatioExceeded".into(),
        };
        assert!(install_command_failure_presentation(&unrelated).retryable);
    }

    #[test]
    fn only_a_payable_split_quote_is_resumed() {
        assert!(should_resume_split_quote(Some(1_000), 999));
        assert!(!should_resume_split_quote(Some(1_000), 1_000));
        assert!(!should_resume_split_quote(Some(1_000), 5_000));
        // Plan not loaded yet: keep the existing quote; never create a new one blindly.
        assert!(should_resume_split_quote(None, 5_000));
    }

    #[test]
    fn archive_policy_failure_is_not_presented_as_transient() {
        let failure = install_failure_presentation(
            "archive_policy: package extraction failed at /private/game.zip: mismatch unsupported auth hash",
        );
        assert_eq!(failure.title, "Package exceeds safety limits");
        assert_eq!(failure.message, "The package was rejected because it exceeds archive safety or size limits. It was not installed. Contact the publisher for a compatible package.");
        assert!(!failure.retryable);

        let transient = install_failure_presentation("download HTTP request failed: timeout");
        assert_eq!(transient.title, "Installation could not finish");
        assert!(transient.retryable);
    }

    #[test]
    fn interrupted_transfer_is_not_presented_as_an_authorization_failure() {
        // Exact desktop text for a dropped or truncated download transfer.
        let failure = install_failure_presentation(
            "download_transport: download transfer failed or the source was unreachable; details omitted",
        );
        assert_eq!(failure.title, "Download source unreachable");
        assert!(failure.retryable);
    }

    #[test]
    fn download_failure_codes_win_over_keyword_heuristics() {
        // Exact desktop text for a remote signer that never answered: the
        // message mentions authentication but no server decision was made.
        let signer = install_failure_presentation(
            "download_signer: the signer did not respond, so no download request was sent: the active signer did not produce a download authentication proof",
        );
        assert_eq!(signer.title, "Signer did not respond");
        assert!(signer.retryable);

        for (message, title) in [
            ("download_auth_rejected: HTTP status 401: download authentication rejected", "Download authentication rejected"),
            ("download_forbidden: you do not own this game: Ownership check failed", "Installation authorization failed"),
            ("download_distribution: gone", "Server no longer distributes this game"),
            ("download_not_found: the server does not host this artifact: HTTP status 404; response body omitted", "Package not found on the server"),
            ("download_unavailable: server could not confirm current listing or ownership evidence; details omitted", "Download source unavailable"),
            ("download_server_error: HTTP status 500; response body omitted", "Download server error"),
        ] {
            assert_eq!(install_failure_presentation(message).title, title, "{message}");
        }

        // Unrelated words containing "auth" are not authorization failures.
        let unrelated =
            install_failure_presentation("fresh listing has no eligible authorized server");
        assert_eq!(unrelated.title, "Installation could not finish");
    }

    #[test]
    fn media_filter_rejects_placeholders_invalid_schemes_and_duplicates() {
        let urls = valid_image_urls(&[
            "https://cdn.arcadestr.test/cover.webp".to_string(),
            "https://cdn.arcadestr.test/cover.webp".to_string(),
            "https://example.com/mock.png".to_string(),
            "javascript:alert(1)".to_string(),
            "not a url".to_string(),
        ]);

        assert_eq!(urls, vec!["https://cdn.arcadestr.test/cover.webp"]);
    }

    #[test]
    fn game_detail_store_page_response_requires_current_navigation_and_listing_event() {
        let presentation = GameDetailPresentation {
            listing_coordinate: "30402:publisher:game".into(),
            listing_event_id: "event-2".into(),
            store_page_coordinate: "30407:publisher:page".into(),
            event_id: "page-event".into(),
            title: None,
            summary: None,
            description_html: None,
            media: Vec::new(),
            sections: Vec::new(),
            genres: Vec::new(),
            features: Vec::new(),
            languages: Vec::new(),
            requirements: Vec::new(),
            accessibility: Vec::new(),
            links: Default::default(),
            developer: None,
            publisher: None,
            release_date: None,
        };
        assert!(detail_response_is_current(
            4,
            4,
            4,
            "30402:publisher:game",
            "event-2",
            &presentation,
        ));
        assert!(!detail_response_is_current(
            5,
            4,
            4,
            "30402:publisher:game",
            "event-2",
            &presentation,
        ));
        assert!(!detail_response_is_current(
            4,
            4,
            4,
            "30402:publisher:game",
            "event-1",
            &presentation,
        ));
    }

    #[test]
    fn game_detail_commerce_remains_listing_derived() {
        use nostr::nips::nip19::ToBech32;

        let mut listing = listing(AcquisitionPolicy::Gated);
        listing.publisher_npub = nostr::Keys::generate()
            .public_key()
            .to_bech32()
            .expect("npub");
        listing.price_sats = 42_000;
        listing.platforms = vec!["linux-x86_64".into()];
        listing.specs = vec![
            ("version".into(), "2.0.0".into()),
            ("server".into(), "https://dist.example.org".into()),
            (
                "artifact".into(),
                serde_json::json!({
                    "id": "linux",
                    "digest": "aa".repeat(32),
                    "format": "zip",
                    "targets": ["linux-x86_64"],
                })
                .to_string(),
            ),
        ];
        let commerce = detail_commerce(&listing).expect("canonical listing");
        assert_eq!(commerce.price_sats, 42_000);
        assert_eq!(commerce.platforms, vec!["linux-x86_64"]);
        assert_eq!(commerce.version.as_deref(), Some("2.0.0"));
        assert!(commerce.distribution_available);
        assert_eq!(
            commerce
                .artifacts
                .iter()
                .map(|artifact| artifact.digest.as_str())
                .collect::<Vec<_>>(),
            vec!["aa".repeat(32).as_str()]
        );
    }
}
