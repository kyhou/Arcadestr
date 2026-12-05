use std::cell::RefCell;
use std::collections::HashMap;

use arcadestr_core::store_page::{
    AccessibilityFeature, LanguageSupport, StorePageDraft, StorePageMediaItem, StorePageSection,
};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::campaign_management::{accepts_account_response, listing_coordinate};
use crate::components::DatePicker;
use crate::models::{GameDetailPresentation, GameListing, StorePageListingRef};
use crate::tauri_bridge::{
    invoke_clone_store_page, invoke_load_publisher_store_page_editor, invoke_publish_store_page,
    invoke_retry_store_page_pointer_sync, invoke_validate_store_page_draft, ListingPointerMutation,
    PublishStorePageResponse, PublisherStorePageListingRevision, StorePageListingMutation,
};
use crate::ui_v2::components::aria::aria_bool;
use crate::ui_v2::components::blossom_media_upload::publisher_hex as blossom_publisher_hex;
use crate::ui_v2::components::trailer_poster::TrailerPosterEditor;
use crate::ui_v2::components::{
    BlossomMediaUpload, Dialog, DialogCloseAction, DialogClosePolicy, DialogCloseRequest,
    DialogDismissal, DialogInitialFocus, DialogTone, DialogWidth, StorePageRichDetail,
};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct CachedDraft {
    draft: StorePageDraft,
    baseline: StorePageDraft,
    associations: Vec<AssociationRow>,
    input_dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AssociationRow {
    listing_coordinate: String,
    event_id: String,
    reciprocal: bool,
    action: ListingPointerMutation,
    relay_hint: Option<String>,
}

#[derive(Clone)]
struct PublisherRecovery {
    response: PublishStorePageResponse,
    mutations: Vec<StorePageListingMutation>,
    draft: StorePageDraft,
    selected_listing_event_id: Option<String>,
}

thread_local! {
    static PUBLISHER_STORE_PAGE_DRAFTS: RefCell<HashMap<String, CachedDraft>> = RefCell::new(HashMap::new());
    static PUBLISHER_STORE_PAGE_RECOVERY: RefCell<HashMap<String, PublisherRecovery>> = RefCell::new(HashMap::new());
    /// The last snapshot autosaved to this device's draft store, per editor key.
    /// A cached draft equal to it has nothing left to lose on navigation.
    static PUBLISHER_STORE_PAGE_SAVED: RefCell<HashMap<String, (StorePageDraft, Vec<AssociationRow>)>> = RefCell::new(HashMap::new());
}

fn record_durably_saved(key: &str, snapshot: Option<(StorePageDraft, Vec<AssociationRow>)>) {
    PUBLISHER_STORE_PAGE_SAVED.with(|saved| {
        let mut saved = saved.borrow_mut();
        match snapshot {
            Some(snapshot) => {
                saved.insert(key.to_string(), snapshot);
            }
            None => {
                saved.remove(key);
            }
        }
    });
}

/// Unsaved means changed from the published page and not yet autosaved.
fn cached_draft_unsaved(key: &str, entry: &CachedDraft) -> bool {
    (entry.input_dirty || entry.draft != entry.baseline)
        && !PUBLISHER_STORE_PAGE_SAVED.with(|saved| {
            saved
                .borrow()
                .get(key)
                .is_some_and(|saved| matches_saved_draft(saved, &entry.draft, &entry.associations))
        })
}

const EDITOR_TABS: [(&str, &str); 8] = [
    ("basic", "Basic Info"),
    ("description", "Description"),
    ("media", "Media"),
    ("sections", "Feature Sections"),
    ("requirements", "Requirements"),
    ("languages", "Languages"),
    ("accessibility", "Accessibility"),
    ("links", "Links"),
];
const CANONICAL_PREVIEW_SOURCE: &str = "canonical-validation";

/// Route a readiness or backend message to the tab that owns the field.
///
/// Order matters: "The media choice of section ‘x’" belongs to sections, and
/// "Add requirements for linked platforms" belongs to requirements, not links.
pub(crate) fn diagnostic_tab(message: &str) -> &'static str {
    const ROUTES: [(&str, &[&str]); 7] = [
        ("description", &["description"]),
        ("sections", &["section"]),
        ("media", &["media"]),
        ("requirements", &["requirement"]),
        ("languages", &["language"]),
        ("accessibility", &["accessibility"]),
        ("links", &["links", " link "]),
    ];
    let normalized = format!(" {} ", message.to_lowercase());
    ROUTES
        .iter()
        .find_map(|(tab, keywords)| {
            keywords
                .iter()
                .any(|keyword| normalized.contains(keyword))
                .then_some(*tab)
        })
        .unwrap_or("basic")
}

fn adjacent_tab(current: &str, direction: isize) -> &'static str {
    let index = EDITOR_TABS
        .iter()
        .position(|(id, _)| *id == current)
        .unwrap_or_default() as isize;
    let len = EDITOR_TABS.len() as isize;
    EDITOR_TABS[((index + direction).rem_euclid(len)) as usize].0
}

fn focus_editor_tab(id: &str) {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    let Some(element) = document.get_element_by_id(&format!("store-editor-tab-{id}")) else {
        return;
    };
    if let Ok(element) = element.dyn_into::<web_sys::HtmlElement>() {
        let _ = element.focus();
    }
}

/// Focus a stable in-panel target when one exists, otherwise fall back to the
/// tab control itself. Returns whether a focus target was found.
fn focus_editor_element(element_id: &str) -> bool {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return false;
    };
    let Some(element) = document.get_element_by_id(element_id) else {
        return false;
    };
    match element.dyn_into::<web_sys::HtmlElement>() {
        Ok(element) => {
            let _ = element.focus();
            true
        }
        Err(_) => false,
    }
}

/// Where the first blocking issue lives. Routing reuses the existing
/// `diagnostic_tab` mapping so no second validation rule can drift from it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BlockerTarget {
    tab: &'static str,
    /// Stable element id to focus, when the owning panel exposes one.
    element_id: Option<String>,
    message: String,
}

/// Panels that expose a stable focus target today. Everything else falls back to
/// its tab control rather than inventing an id.
fn blocker_focus_element(tab: &str) -> Option<String> {
    match tab {
        "basic" => Some("store-editor-basic".to_string()),
        _ => None,
    }
}

fn first_blocker_target(blockers: &[String]) -> Option<BlockerTarget> {
    blockers.first().map(|message| {
        let tab = diagnostic_tab(message);
        BlockerTarget {
            tab,
            element_id: blocker_focus_element(tab),
            message: message.clone(),
        }
    })
}

fn unique_editor_id<'a>(prefix: &str, existing_ids: impl IntoIterator<Item = &'a str>) -> String {
    let existing = existing_ids
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    (1usize..)
        .map(|sequence| format!("{prefix}-{sequence}"))
        .find(|candidate| !existing.contains(candidate.as_str()))
        .unwrap_or_else(|| format!("{prefix}-new"))
}

fn validate_editor_ids(draft: &StorePageDraft) -> Result<(), String> {
    let mut media_ids = std::collections::HashSet::new();
    if draft
        .content
        .media
        .iter()
        .any(|item| item.id.trim().is_empty() || !media_ids.insert(item.id.as_str()))
    {
        return Err("Media IDs must be non-empty and unique.".into());
    }
    let mut section_ids = std::collections::HashSet::new();
    if draft
        .content
        .sections
        .iter()
        .any(|section| section.id.trim().is_empty() || !section_ids.insert(section.id.as_str()))
    {
        return Err("Feature section IDs must be non-empty and unique.".into());
    }
    Ok(())
}

fn description_contains_link(markdown: &str) -> bool {
    let bytes = markdown.as_bytes();
    bytes.windows(2).any(|window| window == b"](")
        || bytes.windows(3).any(|window| window == b"![")
        || markdown.contains("]:")
        || markdown.contains("http://")
        || markdown.contains("https://")
        || markdown.to_ascii_lowercase().contains("<img")
}

fn selected_replacement_event_id(
    response: &PublishStorePageResponse,
    selected_coordinate: &str,
) -> Option<String> {
    response
        .listing_updates
        .iter()
        .find(|outcome| outcome.published && outcome.listing_coordinate == selected_coordinate)
        .and_then(|outcome| outcome.replacement_event_id.clone())
}

/// The declared dismissal contract for the Store Page discard confirmation.
///
/// Every dismissal channel keeps the user in the editor. The backdrop is inert
/// so a misplaced click near a destructive confirmation does nothing at all.
fn discard_close_contract() -> (DialogClosePolicy, DialogDismissal) {
    (
        DialogClosePolicy::Dismissible,
        DialogDismissal::keyboard_and_button(),
    )
}

fn draft_key(publisher: &str, listing_coordinate: &str) -> String {
    format!("{publisher}|{listing_coordinate}")
}

pub(crate) fn publisher_store_page_dirty_coordinates(publisher: &str) -> Vec<String> {
    let prefix = format!("{publisher}|");
    PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| {
        drafts
            .borrow()
            .iter()
            .filter(|(key, entry)| cached_draft_unsaved(key, entry))
            .filter_map(|(key, _)| key.strip_prefix(&prefix).map(ToString::to_string))
            .collect()
    })
}

/// Drop every dirty in-memory Store Page draft for `publisher`.
///
/// Same operation as the editor's existing explicit Discard action, reached
/// from the unsaved-navigation guard instead of the editor's own control.
/// Clean cached drafts are left alone: there is nothing unsaved to discard.
pub(crate) fn discard_publisher_store_page_drafts(publisher: &str) {
    let prefix = format!("{publisher}|");
    PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| {
        drafts.borrow_mut().retain(|key, entry| {
            !key.starts_with(&prefix) || !(entry.input_dirty || entry.draft != entry.baseline)
        });
    });
}

pub(crate) fn publisher_store_page_partial_coordinates(publisher: &str) -> Vec<String> {
    let prefix = format!("{publisher}|");
    PUBLISHER_STORE_PAGE_RECOVERY.with(|recoveries| {
        recoveries
            .borrow()
            .keys()
            .filter_map(|key| key.strip_prefix(&prefix).map(ToString::to_string))
            .collect()
    })
}

fn cached_draft(key: &str) -> Option<CachedDraft> {
    PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| drafts.borrow().get(key).cloned())
}

fn save_cached_draft(
    key: &str,
    draft: StorePageDraft,
    baseline: StorePageDraft,
    associations: Vec<AssociationRow>,
    input_dirty: bool,
) {
    PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| {
        drafts.borrow_mut().insert(
            key.to_string(),
            CachedDraft {
                draft,
                baseline,
                associations,
                input_dirty,
            },
        );
    });
}

fn recovery(key: &str) -> Option<PublisherRecovery> {
    PUBLISHER_STORE_PAGE_RECOVERY.with(|recoveries| recoveries.borrow().get(key).cloned())
}

fn save_recovery(key: &str, recovery: PublisherRecovery) {
    PUBLISHER_STORE_PAGE_RECOVERY.with(|recoveries| {
        recoveries.borrow_mut().insert(key.to_string(), recovery);
    });
}

fn clear_recovery(key: &str) {
    PUBLISHER_STORE_PAGE_RECOVERY.with(|recoveries| {
        recoveries.borrow_mut().remove(key);
    });
}

fn seed_new_draft_association(
    draft: &mut StorePageDraft,
    associations: &mut Vec<AssociationRow>,
    coordinate: &str,
    event_id: Option<&str>,
) {
    let Some(event_id) = event_id else {
        return;
    };
    if associations.is_empty() && draft.loaded_event_id.is_none() {
        associations.push(AssociationRow {
            listing_coordinate: coordinate.to_string(),
            event_id: event_id.to_string(),
            reciprocal: false,
            action: ListingPointerMutation::Link,
            relay_hint: None,
        });
        if !draft
            .listing_coordinates
            .iter()
            .any(|value| value == coordinate)
        {
            draft.listing_coordinates.push(coordinate.to_string());
        }
    }
}

fn optional(value: String) -> Option<String> {
    let value = value.trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn optional_editor_text(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn media_url_snapshot(draft: &StorePageDraft) -> HashMap<String, String> {
    draft
        .content
        .media
        .iter()
        .map(|media| (media.id.clone(), media.url.clone()))
        .collect()
}

fn clear_changed_media_integrity(
    draft: &mut StorePageDraft,
    previous_urls: &HashMap<String, String>,
) -> bool {
    let mut changed = false;
    for media in &mut draft.content.media {
        let url_changed = previous_urls
            .get(&media.id)
            .is_some_and(|previous| previous != &media.url);
        if url_changed
            && (media.sha256.is_some() || media.mime_type.is_some() || media.size.is_some())
        {
            media.sha256 = None;
            media.mime_type = None;
            media.size = None;
            changed = true;
        }
    }
    changed
}

fn sync_compact_tags(draft: &mut StorePageDraft) {
    draft.sync_compact_tags();
}

fn associations_from_revisions(
    listings: &[PublisherStorePageListingRevision],
) -> Vec<AssociationRow> {
    listings
        .iter()
        .map(|listing| AssociationRow {
            listing_coordinate: listing.listing_coordinate.clone(),
            event_id: listing.event_id.clone(),
            reciprocal: listing.reciprocal,
            action: if listing.reciprocal {
                ListingPointerMutation::Link
            } else {
                ListingPointerMutation::Review
            },
            relay_hint: None,
        })
        .collect()
}

fn adapter_requests(
    draft: StorePageDraft,
    associations: &[AssociationRow],
) -> Result<(StorePageDraft, Vec<StorePageListingMutation>), String> {
    validate_editor_ids(&draft)?;
    if description_contains_link(&draft.content.description_markdown)
        || draft
            .content
            .sections
            .iter()
            .any(|section| description_contains_link(&section.body_markdown))
    {
        return Err(
            "Markdown links and images are not allowed. Add destinations in the Links fields."
                .to_string(),
        );
    }
    for singular in ["hero", "capsule"] {
        if draft
            .content
            .media
            .iter()
            .filter(|item| item.role == singular)
            .count()
            > 1
        {
            return Err(format!("Only one {singular} media item is allowed."));
        }
    }
    let media_ids = draft
        .content
        .media
        .iter()
        .map(|item| item.id.as_str())
        .collect::<std::collections::HashSet<_>>();
    if let Some(section) = draft.content.sections.iter().find(|section| {
        section
            .media_id
            .as_deref()
            .is_some_and(|id| !media_ids.contains(id))
    }) {
        return Err(format!(
            "Section ‘{}’ refers to media that no longer exists.",
            section.heading
        ));
    }
    let mutations = associations
        .iter()
        .map(|row| StorePageListingMutation {
            listing_coordinate: row.listing_coordinate.clone(),
            expected_event_id: row.event_id.clone(),
            action: row.action,
            relay_hint: row.relay_hint.clone(),
            published_event_id: None,
        })
        .collect::<Vec<_>>();
    Ok((normalized_draft(draft, associations), mutations))
}

/// The draft exactly as Preview and Publish send it: listing coordinates follow
/// the association rows and compact tags mirror the content. Comparing drafts in
/// this form keeps Preview's normalization from looking like an edit.
fn normalized_draft(mut draft: StorePageDraft, associations: &[AssociationRow]) -> StorePageDraft {
    draft.listing_coordinates = associations
        .iter()
        .filter(|row| {
            matches!(
                row.action,
                ListingPointerMutation::Link | ListingPointerMutation::Review
            )
        })
        .map(|row| row.listing_coordinate.clone())
        .collect();
    sync_compact_tags(&mut draft);
    draft
}

/// Whether the editor still matches the draft last saved to local storage.
fn matches_saved_draft(
    saved: &(StorePageDraft, Vec<AssociationRow>),
    draft: &StorePageDraft,
    associations: &[AssociationRow],
) -> bool {
    saved.1 == associations
        && normalized_draft(saved.0.clone(), &saved.1)
            == normalized_draft(draft.clone(), associations)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MarkdownFormat {
    Bold,
    Heading,
    List,
}

/// Byte offset of a UTF-16 index reported by the browser, clamped to `text`.
fn utf16_to_byte(text: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (byte, character) in text.char_indices() {
        if units >= utf16 {
            return byte;
        }
        units += character.len_utf16();
    }
    text.len()
}

fn byte_to_utf16(text: &str, byte: usize) -> usize {
    text[..byte.min(text.len())].encode_utf16().count()
}

/// Apply a toolbar format to the selected byte range `start..end`.
/// Returns the new text and the byte range to select afterwards.
fn apply_markdown_format(
    text: &str,
    start: usize,
    end: usize,
    format: MarkdownFormat,
) -> (String, usize, usize) {
    let (start, end) = (
        start.min(end).min(text.len()),
        end.max(start).min(text.len()),
    );
    match format {
        MarkdownFormat::Bold => {
            let selected = &text[start..end];
            let inner = if selected.is_empty() {
                "bold text"
            } else {
                selected
            };
            let result = format!("{}**{inner}**{}", &text[..start], &text[end..]);
            (result, start + 2, start + 2 + inner.len())
        }
        MarkdownFormat::Heading | MarkdownFormat::List => {
            let prefix = if format == MarkdownFormat::Heading {
                "## "
            } else {
                "- "
            };
            let first_line = text[..start].rfind('\n').map_or(0, |index| index + 1);
            let mut result = String::with_capacity(text.len() + 16);
            result.push_str(&text[..first_line]);
            let mut added_before_start = 0;
            let mut added = 0;
            let block = &text[first_line..end.max(first_line)];
            let lines = if block.is_empty() {
                vec![""]
            } else {
                block.split('\n').collect()
            };
            for (index, line) in lines.iter().enumerate() {
                if index > 0 {
                    result.push('\n');
                }
                let already = line.starts_with(prefix)
                    || (format == MarkdownFormat::Heading && line.starts_with('#'));
                // Headings apply to the first line only; lists to every selected line.
                if !already && (format == MarkdownFormat::List || index == 0) {
                    result.push_str(prefix);
                    added += prefix.len();
                    if index == 0 {
                        added_before_start = prefix.len();
                    }
                }
                result.push_str(line);
            }
            result.push_str(&text[end.max(first_line)..]);
            (result, start + added_before_start, end + added)
        }
    }
}

fn move_item<T>(items: &mut [T], index: usize, direction: isize) {
    let target = index as isize + direction;
    if target >= 0 && (target as usize) < items.len() {
        items.swap(index, target as usize);
    }
}

/// Whether `url` passes the exact URL policy the published page is built with
/// (HTTPS, plus loopback HTTP in debug builds). Sharing core's validator keeps
/// the editor from drifting away from what Preview and Publish accept.
fn store_page_url_valid(url: &str) -> bool {
    arcadestr_core::store_page_content_policy::validate_store_page_url(url).is_ok()
}

/// The six publisher links in display order, as (label, value).
fn store_page_links(
    links: &arcadestr_core::store_page::StorePageLinks,
) -> [(&'static str, Option<&str>); 6] {
    [
        ("Website", links.website.as_deref()),
        ("Support", links.support.as_deref()),
        ("Documentation", links.documentation.as_deref()),
        ("Source", links.source.as_deref()),
        ("Community", links.community.as_deref()),
        ("Privacy policy", links.privacy_policy.as_deref()),
    ]
}

const LINK_COUNT: usize = 6;

/// Mutable access to the link at `index`, in the same order as [`store_page_links`].
fn link_slot(
    links: &mut arcadestr_core::store_page::StorePageLinks,
    index: usize,
) -> &mut Option<String> {
    match index {
        0 => &mut links.website,
        1 => &mut links.support,
        2 => &mut links.documentation,
        3 => &mut links.source,
        4 => &mut links.community,
        _ => &mut links.privacy_policy,
    }
}

fn platform_label(platform: &str) -> String {
    platform
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn accessibility_entry<'a>(
    entries: &'a mut Vec<AccessibilityFeature>,
    feature: &str,
) -> &'a mut AccessibilityFeature {
    let index = entries
        .iter()
        .position(|entry| entry.feature == feature)
        .unwrap_or_else(|| {
            entries.push(AccessibilityFeature {
                feature: feature.to_string(),
                supported: false,
                notes: None,
            });
            entries.len() - 1
        });
    &mut entries[index]
}

/// Drop entries that say nothing: unsupported with no explanation. Unticking a
/// box must not publish "Not supported" for a feature the publisher never declared.
fn prune_accessibility(entries: &mut Vec<AccessibilityFeature>) {
    entries.retain(|entry| {
        entry.supported
            || entry
                .notes
                .as_deref()
                .is_some_and(|notes| !notes.trim().is_empty())
    });
}

/// Accessibility features every page can declare, by group, as listed in
/// the editor. Anything else a page declares is a custom feature.
const BUILT_IN_ACCESSIBILITY: [(&str, &str); 6] = [
    ("Visual", "colorblind-modes"),
    ("Visual", "scalable-text"),
    ("Hearing", "subtitles"),
    ("Hearing", "closed-captions"),
    ("Input", "remappable-controls"),
    ("Input", "single-stick"),
];

/// Custom features a page declares, once each, in page order, so each gets
/// its own row in the editor and can be changed or removed.
fn custom_accessibility_features(entries: &[AccessibilityFeature]) -> Vec<String> {
    let mut features: Vec<String> = Vec::new();
    for entry in entries {
        let built_in = BUILT_IN_ACCESSIBILITY
            .iter()
            .any(|(_, feature)| *feature == entry.feature);
        if !built_in && !features.contains(&entry.feature) {
            features.push(entry.feature.clone());
        }
    }
    features
}

/// Declare a custom feature as supported. Adding one already on the page
/// marks it supported instead of listing it twice.
fn add_custom_accessibility(entries: &mut Vec<AccessibilityFeature>, feature: &str) {
    let feature = feature.trim();
    if feature.is_empty() {
        return;
    }
    accessibility_entry(entries, feature).supported = true;
}

/// Remove a feature from the page, including any duplicate entries of it.
fn remove_accessibility(entries: &mut Vec<AccessibilityFeature>, feature: &str) {
    entries.retain(|entry| entry.feature != feature);
}

fn set_accessibility_supported(
    entries: &mut Vec<AccessibilityFeature>,
    feature: &str,
    supported: bool,
) {
    accessibility_entry(entries, feature).supported = supported;
    prune_accessibility(entries);
}

fn set_accessibility_notes(
    entries: &mut Vec<AccessibilityFeature>,
    feature: &str,
    notes: Option<String>,
) {
    accessibility_entry(entries, feature).notes = notes;
    prune_accessibility(entries);
}

/// Smallest image size that stays sharp where each role is displayed: the hero
/// spans the detail column, screenshots fill the gallery stage, and the capsule
/// fills a store card.
fn recommended_media_size(role: &str) -> Option<(u32, u32)> {
    match role {
        "hero" => Some((1920, 620)),
        "screenshot" => Some((1280, 720)),
        "capsule" => Some((460, 215)),
        "feature" => Some((1280, 720)),
        _ => None,
    }
}

/// Recommendation for an image smaller than its role needs. Unknown
/// dimensions produce no advice rather than a guess.
fn media_size_advice(item: &StorePageMediaItem) -> Option<String> {
    let (min_width, min_height) = recommended_media_size(&item.role)?;
    let (width, height) = (item.width?, item.height?);
    (width < min_width || height < min_height).then(|| {
        format!(
            "The {} image ‘{}’ is {width}×{height}; use at least {min_width}×{min_height} so it stays sharp.",
            item.role, item.id
        )
    })
}

/// Why the Requirements tab has nothing to edit. A listing without declared
/// platforms is the common case and needs a different fix than an unlinked one.
fn requirements_empty_message(listing_platforms: &[String]) -> &'static str {
    if listing_platforms.is_empty() {
        "This listing doesn't declare any platforms yet. Add platforms to the listing with Edit Network publication; each one then gets its own requirements here."
    } else {
        "Set this listing's association to Link (Basic Info) to edit requirements for its declared platforms."
    }
}

fn linked_platforms(
    listing_platforms: &[String],
    associations: &[AssociationRow],
    selected_coordinate: &str,
) -> Vec<String> {
    if associations.iter().any(|row| {
        row.listing_coordinate == selected_coordinate && row.action == ListingPointerMutation::Link
    }) {
        listing_platforms.to_vec()
    } else {
        Vec::new()
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Readiness {
    blockers: Vec<String>,
    recommendations: Vec<String>,
    warnings: Vec<String>,
}

/// Readiness of a Store Page embedded in the Create/Edit game form. The
/// presentation ID and listing association come from the game publication
/// itself and the title from the game details, so they are not page blockers.
pub(crate) fn embedded_readiness(
    draft: &StorePageDraft,
    platforms: &[String],
    diagnostics: &[String],
) -> Readiness {
    let mut state = readiness(draft, &[], platforms, diagnostics);
    state.blockers.retain(|blocker| {
        !matches!(
            blocker.as_str(),
            "Presentation ID is required."
                | "Title is required."
                | "At least one listing association is required."
        )
    });
    state
}

impl Readiness {
    pub(crate) fn blockers(&self) -> &[String] {
        &self.blockers
    }

    /// Improvements that do not block publishing.
    pub(crate) fn recommendations(&self) -> &[String] {
        &self.recommendations
    }
}

fn readiness(
    draft: &StorePageDraft,
    associations: &[AssociationRow],
    platforms: &[String],
    diagnostics: &[String],
) -> Readiness {
    let mut value = Readiness::default();
    if draft.presentation_id.trim().is_empty() {
        value.blockers.push("Presentation ID is required.".into());
    }
    if draft
        .content
        .basic
        .title
        .as_deref()
        .is_none_or(str::is_empty)
    {
        value.blockers.push("Title is required.".into());
    }
    if associations.is_empty() {
        value
            .blockers
            .push("At least one listing association is required.".into());
    }
    // Anything the published page would silently drop blocks publishing, so the
    // publisher sees it here instead of discovering a missing field later.
    for (label, url) in store_page_links(&draft.content.links) {
        if url.is_some_and(|url| !store_page_url_valid(url)) {
            value
                .blockers
                .push(format!("The {label} link is not a valid HTTPS address."));
        }
    }
    for item in &draft.content.media {
        match media_slot_state(item) {
            MediaSlotState::Empty => value
                .blockers
                .push(format!("Media ‘{}’ has no URL yet.", item.id)),
            MediaSlotState::Invalid => value
                .blockers
                .push(format!("The URL of media ‘{}’ won't be accepted.", item.id)),
            MediaSlotState::Referenced | MediaSlotState::Pending => {}
        }
    }
    if associations
        .iter()
        .any(|row| row.action == ListingPointerMutation::Review)
    {
        value
            .warnings
            .push("A listing association needs review.".into());
    }
    for diagnostic in diagnostics {
        if diagnostic.starts_with("Warning:") || diagnostic.starts_with("Association:") {
            value.warnings.push(diagnostic.clone());
        } else if !value
            .blockers
            .iter()
            .any(|known| diagnostic.starts_with(known.trim_end_matches('.')))
        {
            // The backend repeats problems the editor already reports, with more
            // detail; listing both reads as two separate issues.
            value.blockers.push(diagnostic.clone());
        }
    }
    if description_contains_link(&draft.content.description_markdown)
        || draft
            .content
            .sections
            .iter()
            .any(|section| description_contains_link(&section.body_markdown))
    {
        value
            .blockers
            .push("Move Markdown links and images to the Links fields.".into());
    }
    for (missing, label) in [
        (
            "hero",
            "Add a hero image (the banner at the top of the store page).",
        ),
        ("capsule", "Add a capsule image (shown on game cards)."),
    ] {
        if !draft.content.media.iter().any(|item| item.role == missing) {
            value.recommendations.push(label.into());
        }
    }
    if draft
        .content
        .media
        .iter()
        .filter(|item| item.role == "screenshot")
        .count()
        < 3
    {
        value
            .recommendations
            .push("Add at least three screenshots.".into());
    }
    for item in &draft.content.media {
        if let Some(advice) = media_size_advice(item) {
            value.recommendations.push(advice);
        }
    }
    if !draft
        .content
        .media
        .iter()
        .any(|item| item.role == "trailer")
    {
        value.recommendations.push("Add a trailer.".into());
    }
    if draft.content.description_markdown.trim().is_empty() {
        value.recommendations.push("Add a description.".into());
    }
    if platforms
        .iter()
        .any(|platform| !draft.content.requirements.contains_key(platform))
    {
        value
            .recommendations
            .push("Add requirements for linked platforms.".into());
    }
    if draft.content.languages.as_ref().is_none_or(Vec::is_empty) {
        value.recommendations.push("Add language support.".into());
    }
    if draft.content.accessibility.is_empty() {
        value
            .recommendations
            .push("Add accessibility information.".into());
    }
    value
}

/// Outcome of one publication stage. Store Page event publication and listing
/// pointer publication are tracked separately and never collapsed into one
/// generic success.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StageOutcome {
    NotAttempted,
    Pending,
    Partial,
    Complete,
    Failed,
}

impl StageOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::NotAttempted => "Not attempted",
            Self::Pending => "In progress",
            Self::Partial => "Partially published",
            Self::Complete => "Published",
            Self::Failed => "Failed",
        }
    }

    fn class(self) -> &'static str {
        match self {
            Self::NotAttempted => "v2-store-stage-idle",
            Self::Pending => "v2-store-stage-busy",
            Self::Partial => "v2-store-stage-warning",
            Self::Complete => "v2-store-stage-ok",
            Self::Failed => "v2-store-stage-error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PublicationLifecycle {
    store_page: StageOutcome,
    pointers: StageOutcome,
    retryable: bool,
}

fn store_page_stage(publishing: bool, response: Option<&PublishStorePageResponse>) -> StageOutcome {
    let Some(response) = response else {
        return if publishing {
            StageOutcome::Pending
        } else {
            StageOutcome::NotAttempted
        };
    };
    match response.store_page.as_ref() {
        None => StageOutcome::NotAttempted,
        Some(outcome) if outcome.success_count == 0 => StageOutcome::Failed,
        Some(outcome) if outcome.propagation_confirmed => StageOutcome::Complete,
        Some(_) => StageOutcome::Partial,
    }
}

fn pointer_stage(publishing: bool, response: Option<&PublishStorePageResponse>) -> StageOutcome {
    let Some(response) = response else {
        return if publishing {
            StageOutcome::Pending
        } else {
            StageOutcome::NotAttempted
        };
    };
    if response.listing_updates.is_empty() {
        return StageOutcome::NotAttempted;
    }
    let confirmed = response
        .listing_updates
        .iter()
        .filter(|outcome| outcome.published && outcome.propagation_confirmed)
        .count();
    let published = response
        .listing_updates
        .iter()
        .filter(|outcome| outcome.published)
        .count();
    if confirmed == response.listing_updates.len() {
        StageOutcome::Complete
    } else if published == 0 {
        StageOutcome::Failed
    } else {
        StageOutcome::Partial
    }
}

fn publication_lifecycle(
    publishing: bool,
    response: Option<&PublishStorePageResponse>,
) -> PublicationLifecycle {
    PublicationLifecycle {
        store_page: store_page_stage(publishing, response),
        pointers: pointer_stage(publishing, response),
        retryable: response.is_some_and(|response| response.retryable),
    }
}

/// Overall publication wording. "Published" requires every attempted stage to be
/// complete; a Store Page event accepted without its pointer update is never
/// described as a finished publication.
fn overall_publication_label(lifecycle: PublicationLifecycle) -> &'static str {
    use StageOutcome::*;
    match (lifecycle.store_page, lifecycle.pointers) {
        (NotAttempted, NotAttempted) => "Not published from this editor",
        (Pending, _) | (_, Pending) => "Publishing",
        (Complete, Complete) => "Store Page and listing pointers published",
        (Complete, NotAttempted) => "Store Page published; no pointer update was required",
        (Complete, Partial) => "Store Page published; listing pointers partially published",
        (Complete, Failed) => "Store Page published; listing pointer update failed",
        (Partial, _) => "Store Page event only partially published",
        (Failed, _) => "Store Page publication failed",
        (NotAttempted, _) => "Listing pointer work only",
    }
}

/// The editor keeps changes in memory for the session. Nothing here may be
/// described as saved: no durable draft persistence exists.
fn draft_persistence_label(dirty: bool) -> &'static str {
    if dirty {
        "Unsaved in-memory changes"
    } else {
        "No in-memory changes"
    }
}

/// Plain-language explanation of a failed editor load. The raw backend error is
/// still shown under technical details; this sentence tells the publisher what
/// to do next.
fn load_error_summary(raw: &str) -> &'static str {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("no live relay evidence") {
        "None of your connected relays returned this listing. Check that your relays are online, then retry."
    } else if lower.contains("not owned by the active publisher") {
        "This listing belongs to a different account. Switch to the account that published it."
    } else if lower.contains("could not be loaded") || lower.contains("store page") {
        "The linked Store Page could not be read from your relays. Check your connection, then retry."
    } else {
        "The listing and Store Page could not be read. Check your connection, then retry."
    }
}

fn revision_label(loaded_event_id: Option<&str>) -> String {
    match loaded_event_id {
        Some(id) => format!("Published revision loaded: {id}"),
        None => "No published Store Page revision yet".to_string(),
    }
}

/// Per-tab validation treatment derived from the authoritative readiness output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorTabState {
    Neutral,
    Warned,
    Blocked,
}

fn editor_tab_state(tab: &str, blockers: &[String], warnings: &[String]) -> EditorTabState {
    if blockers.iter().any(|item| diagnostic_tab(item) == tab) {
        EditorTabState::Blocked
    } else if warnings.iter().any(|item| diagnostic_tab(item) == tab) {
        EditorTabState::Warned
    } else {
        EditorTabState::Neutral
    }
}

/// Presentation state for one draft media entry. A local selection or a
/// completed Blossom upload is never presented as published Store Page media.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaSlotState {
    Empty,
    Invalid,
    Referenced,
    /// Picked on this device; uploaded when the page is published.
    Pending,
}

/// Mirrors the media URL rules the published page applies (see core
/// `sanitize_content`): a valid Store Page URL, and for video either a direct
/// `.mp4`/`.webm` file or a Blossom blob whose URL matches its declared hash.
fn media_slot_state(item: &StorePageMediaItem) -> MediaSlotState {
    use arcadestr_core::store_page_content_policy::is_allowed_direct_video_url;
    if arcadestr_core::store_page::pending_media_id(&item.url).is_some() {
        return MediaSlotState::Pending;
    }
    if item.url.trim().is_empty() {
        return MediaSlotState::Empty;
    }
    if !store_page_url_valid(&item.url) {
        return MediaSlotState::Invalid;
    }
    if item.media_type == "video" {
        let integrity_video = matches!(item.mime_type.as_deref(), Some("video/mp4" | "video/webm"))
            && item.sha256.as_deref().is_some_and(|sha256| {
                arcadestr_core::blossom::blossom_blob_url_matches_sha256(&item.url, sha256)
            });
        if !is_allowed_direct_video_url(&item.url) && !integrity_video {
            return MediaSlotState::Invalid;
        }
    }
    MediaSlotState::Referenced
}

impl MediaSlotState {
    fn label(self) -> &'static str {
        match self {
            Self::Empty => "No media URL yet. Upload a file or paste an address.",
            Self::Invalid => {
                "This address won't be accepted. Use an HTTPS URL (videos must be .mp4 or .webm)."
            }
            Self::Referenced => "Ready. Appears on the Store Page after you publish.",
            Self::Pending => "On this device. Uploads when you publish.",
        }
    }
}

fn retryable_mutations(
    result: &PublishStorePageResponse,
    mutations: &[StorePageListingMutation],
) -> Vec<StorePageListingMutation> {
    result
        .listing_updates
        .iter()
        .filter(|outcome| !outcome.published || !outcome.propagation_confirmed)
        .filter_map(|outcome| {
            mutations
                .iter()
                .find(|mutation| mutation.listing_coordinate == outcome.listing_coordinate)
                .cloned()
                .map(|mut mutation| {
                    if outcome.published {
                        mutation.published_event_id = outcome.replacement_event_id.clone();
                    }
                    mutation
                })
        })
        .collect()
}

fn preview_commerce_label(
    price: f64,
    currency: &str,
    acquisition: &crate::models::AcquisitionPolicy,
) -> String {
    let access = match acquisition {
        crate::models::AcquisitionPolicy::Public => "Public",
        crate::models::AcquisitionPolicy::Gated => "Gated",
        crate::models::AcquisitionPolicy::TimedAccess { .. } => "Timed access",
    };
    format!("{price} {currency} · {access}")
}

#[component]
pub fn StorePageEditorView(
    listing: GameListing,
    on_back: Callback<()>,
    on_saved: Callback<GameListing>,
) -> impl IntoView {
    let auth = use_context::<crate::AuthContext>().expect("AuthContext not provided");
    let publisher = listing.publisher_npub.clone();
    let canonical_publisher_hex = blossom_publisher_hex(&publisher).unwrap_or_default();
    let coordinate = listing_coordinate(&listing);
    let key = draft_key(&publisher, &coordinate);
    let active_publisher = auth.npub.get_untracked().as_deref() == Some(publisher.as_str());
    let cached = active_publisher.then(|| cached_draft(&key)).flatten();
    let recovered = active_publisher.then(|| recovery(&key)).flatten();
    let fallback = StorePageDraft::new(listing.id.clone(), vec![coordinate.clone()]);
    let mut initial_draft = cached
        .as_ref()
        .map_or_else(|| fallback.clone(), |entry| entry.draft.clone());
    let baseline = RwSignal::new(
        cached
            .as_ref()
            .map_or_else(|| fallback, |entry| entry.baseline.clone()),
    );
    let listings = RwSignal::new(Vec::<PublisherStorePageListingRevision>::new());
    let mut initial_associations = cached
        .as_ref()
        .map_or_else(Vec::new, |entry| entry.associations.clone());
    seed_new_draft_association(
        &mut initial_draft,
        &mut initial_associations,
        &coordinate,
        listing.event_id.as_deref(),
    );
    let draft = RwSignal::new(initial_draft);
    let associations = RwSignal::new(initial_associations);
    let input_dirty = RwSignal::new(cached.as_ref().is_some_and(|entry| entry.input_dirty));
    let association_review_required = RwSignal::new(false);
    let preview = RwSignal::new(None::<GameDetailPresentation>);
    let diagnostics = RwSignal::new(Vec::<String>::new());
    let loading = RwSignal::new(true);
    // Set when the authoritative editor state could not be loaded. The form is a
    // placeholder until a retry succeeds, so editing and publishing are blocked.
    let load_error = RwSignal::new(None::<String>);
    let load_attempt = RwSignal::new(0_u64);
    let validating = RwSignal::new(false);
    let publishing = RwSignal::new(false);
    let form_error = RwSignal::new(None::<String>);
    let message = RwSignal::new(None::<String>);
    let partial = RwSignal::new(recovered.as_ref().map(|state| state.response.clone()));
    let transaction_mutations = RwSignal::new(
        recovered
            .as_ref()
            .map_or_else(Vec::new, |state| state.mutations.clone()),
    );
    let transaction_draft = RwSignal::new(recovered.as_ref().map(|state| state.draft.clone()));
    let transaction_selected_listing_event_id = RwSignal::new(
        recovered
            .as_ref()
            .and_then(|state| state.selected_listing_event_id.clone()),
    );
    let show_discard = RwSignal::new(false);
    let clone_id = RwSignal::new(String::new());
    let link_existing_id = RwSignal::new(String::new());
    let operation_generation = RwSignal::new(0_u64);
    let upload_context_generation = RwSignal::new(0_u64);
    let operation_account = RwSignal::new(auth.npub.get_untracked());
    let active_tab = RwSignal::new("basic");
    let preview_narrow = RwSignal::new(false);
    let readiness_open = RwSignal::new(false);
    let validation_valid = RwSignal::new(None::<bool>);
    let durable_revision = RwSignal::new(None::<u64>);
    let durable_busy = RwSignal::new(false);
    let durable_message = RwSignal::new(None::<String>);
    let durable_saved = RwSignal::new(None::<(StorePageDraft, Vec<AssociationRow>)>);
    let durable_key = StoredValue::new(format!("store_page:{coordinate}"));
    let durable_publisher = StoredValue::new(publisher.clone());
    let durable_epoch_auth = auth.clone();
    Effect::new(move |_| {
        durable_epoch_auth.current_auth_flow();
        durable_busy.set(false);
        durable_revision.set(None);
        durable_message.set(None);
        durable_saved.set(None);
    });
    let guard_key = StoredValue::new(key.clone());
    let draft_auth = auth.clone();
    let save_durable = Callback::new(move |_: ()| {
        if draft_auth.npub.get_untracked().as_deref()
            != Some(durable_publisher.get_value().as_str())
            || publishing.get_untracked()
            || durable_busy.get_untracked()
            || load_error.get_untracked().is_some()
        {
            return;
        }
        let epoch = draft_auth.current_auth_flow();
        let response_auth = draft_auth.clone();
        let cached = CachedDraft {
            draft: draft.get_untracked(),
            baseline: baseline.get_untracked(),
            associations: associations.get_untracked(),
            input_dirty: input_dirty.get_untracked(),
        };
        let saved_snapshot = (cached.draft.clone(), cached.associations.clone());
        let payload = match serde_json::to_value(cached) {
            Ok(payload) => payload,
            Err(_) => {
                durable_message.set(Some("Draft encoding failed".into()));
                return;
            }
        };
        let saved = arcadestr_core::publisher_recovery::PublisherDraft {
            draft_id: durable_key.get_value(),
            kind: "store_page".into(),
            payload,
            revision: durable_revision.get_untracked().unwrap_or(0),
        };
        durable_busy.set(true);
        spawn_local(async move {
            let result = crate::tauri_bridge::invoke_save_publisher_draft(
                durable_publisher.get_value(),
                saved,
                durable_revision.get_untracked(),
            )
            .await;
            if !response_auth.is_current_auth_flow(epoch) {
                return;
            }
            durable_busy.set(false);
            match result {
                Ok(revision) => {
                    record_durably_saved(&guard_key.get_value(), Some(saved_snapshot.clone()));
                    durable_saved.set(Some(saved_snapshot));
                    durable_revision.set(Some(revision));
                    durable_message.set(None);
                }
                Err(error) if error.contains("Draft changed") => durable_message.set(Some(
                    "These changes were saved in another window. Reopen this page to continue."
                        .into(),
                )),
                Err(error) => {
                    durable_message.set(Some(format!("Couldn't save your changes: {error}")))
                }
            }
        });
    });
    let restore_auth = auth.clone();
    let restore_durable = Callback::new(move |_: ()| {
        if restore_auth.npub.get_untracked().as_deref()
            != Some(durable_publisher.get_value().as_str())
            || publishing.get_untracked()
            || loading.get_untracked()
            || durable_busy.get_untracked()
        {
            return;
        }
        let epoch = restore_auth.current_auth_flow();
        let response_auth = restore_auth.clone();
        durable_busy.set(true);
        spawn_local(async move {
            let state =
                crate::tauri_bridge::invoke_publisher_recovery_state(durable_publisher.get_value())
                    .await;
            if !response_auth.is_current_auth_flow(epoch) {
                return;
            }
            // The editor may have been closed while the request was in flight.
            let Some(draft_key) = durable_key.try_get_value() else {
                return;
            };
            durable_busy.set(false);
            match state {
                Ok(state) => {
                    if let Some(saved) = state
                        .drafts
                        .into_iter()
                        .find(|draft| draft.draft_id == draft_key)
                    {
                        match serde_json::from_value::<CachedDraft>(saved.payload) {
                            Ok(saved_draft) => {
                                durable_saved.set(Some((
                                    saved_draft.draft.clone(),
                                    saved_draft.associations.clone(),
                                )));
                                draft.set(saved_draft.draft);
                                baseline.set(saved_draft.baseline);
                                associations.set(saved_draft.associations);
                                input_dirty.set(true);
                                durable_revision.set(Some(saved.revision));
                                durable_message.set(Some("Restored your unpublished changes.".into()));
                            }
                            Err(_) => durable_message
                                .set(Some("Your saved changes couldn't be read; your next edit replaces them.".into())),
                        }
                    } else {
                        durable_message.set(None);
                    }
                }
                Err(error) => durable_message.set(Some(error)),
            }
        });
    });
    let persistence_label = move || {
        if durable_saved
            .get()
            .as_ref()
            .is_some_and(|saved| matches_saved_draft(saved, &draft.get(), &associations.get()))
        {
            "Changes saved on this device · not published"
        } else {
            draft_persistence_label(!(draft.get() == baseline.get() && !input_dirty.get()))
        }
    };
    // Restore saved changes once the current page has loaded. A saved copy
    // made against an older published revision is offered, not applied, since
    // publishing it would be rejected as stale.
    let durable_checked = RwSignal::new(false);
    let stale_saved = RwSignal::new(false);
    let check_auth = auth.clone();
    Effect::new(move |_| {
        if durable_checked.get_untracked() || loading.get() || load_error.get().is_some() {
            return;
        }
        durable_checked.set(true);
        let Some(publisher) = check_auth
            .npub
            .get_untracked()
            .filter(|npub| npub == &durable_publisher.get_value())
        else {
            return;
        };
        let epoch = check_auth.current_auth_flow();
        let response_auth = check_auth.clone();
        spawn_local(async move {
            let state = crate::tauri_bridge::invoke_publisher_recovery_state(publisher).await;
            if !response_auth.is_current_auth_flow(epoch) {
                return;
            }
            let Some(draft_key) = durable_key.try_get_value() else {
                return;
            };
            let Some(saved) = state.ok().and_then(|state| {
                state
                    .drafts
                    .into_iter()
                    .find(|draft| draft.draft_id == draft_key)
            }) else {
                return;
            };
            let _ = durable_revision.try_set(Some(saved.revision));
            match serde_json::from_value::<CachedDraft>(saved.payload) {
                Ok(saved_draft)
                    if saved_draft.baseline.loaded_event_id
                        == baseline.get_untracked().loaded_event_id =>
                {
                    restore_durable.run(());
                }
                Ok(_) => {
                    let _ = stale_saved.try_set(true);
                }
                Err(_) => {}
            }
        });
    });
    // Autosave a moment after the last edit.
    let autosave_generation = StoredValue::new(0_u64);
    Effect::new(move |_| {
        let current = (draft.get(), associations.get());
        let unchanged_from_page = current.0 == baseline.get() && !input_dirty.get();
        let already_saved = durable_saved
            .get()
            .as_ref()
            .is_some_and(|saved| matches_saved_draft(saved, &current.0, &current.1));
        if !durable_checked.get()
            || loading.get()
            || publishing.get()
            || partial.get().is_some()
            || load_error.get().is_some()
            || stale_saved.get()
            || already_saved
            || (unchanged_from_page && durable_revision.get_untracked().is_none())
        {
            return;
        }
        autosave_generation.update_value(|value| *value = value.wrapping_add(1));
        let generation = autosave_generation.get_value();
        crate::components::publish::after_delay(800, move || {
            if autosave_generation.try_get_value() == Some(generation) {
                save_durable.run(());
            }
        });
    });
    // Drop the saved copy once it was published or discarded.
    let forget_auth = auth.clone();
    let forget_durable = Callback::new(move |()| {
        record_durably_saved(&guard_key.get_value(), None);
        durable_saved.set(None);
        stale_saved.set(false);
        let Some(revision) = durable_revision.get_untracked() else {
            return;
        };
        durable_revision.set(None);
        if forget_auth.npub.get_untracked().as_deref()
            != Some(durable_publisher.get_value().as_str())
        {
            return;
        }
        let publisher = durable_publisher.get_value();
        let draft_id = durable_key.get_value();
        spawn_local(async move {
            let _ = crate::tauri_bridge::invoke_delete_publisher_draft(
                publisher,
                draft_id,
                "store_page".into(),
                revision,
            )
            .await;
        });
    });
    let discard_keep_ref = NodeRef::<leptos::html::Button>::new();

    // Any edit invalidates the last canonical preview.
    Effect::new(move |_| {
        draft.track();
        associations.track();
        preview.set(None);
        validation_valid.set(None);
    });

    Effect::new({
        let key = key.clone();
        let publisher = publisher.clone();
        move |_| {
            if auth.npub.get().as_deref() == Some(publisher.as_str()) {
                save_cached_draft(
                    &key,
                    draft.get(),
                    baseline.get_untracked(),
                    associations.get(),
                    input_dirty.get(),
                )
            }
        }
    });

    let publication_session_epoch = RwSignal::new(auth.current_auth_flow());
    Effect::new({
        let publisher = publisher.clone();
        let session_auth = auth.clone();
        move |_| {
            let current = auth.npub.get();
            let epoch = session_auth.current_auth_flow();
            if current.as_deref() != Some(publisher.as_str())
                || epoch != publication_session_epoch.get_untracked()
            {
                publication_session_epoch.set(epoch);
                operation_generation.update(|value| *value = value.wrapping_add(1));
                upload_context_generation.update(|value| *value = value.wrapping_add(1));
                operation_account.set(current.clone());
                preview.set(None);
                loading.set(false);
                validating.set(false);
                publishing.set(false);
                message.set(Some(
                    "Account changed. Switch back to the publisher account and reload before publishing."
                        .to_string(),
                ));
            }
        }
    });

    Effect::new({
        let publisher = publisher.clone();
        move |_| {
            let selected = active_tab.get();
            let account_matches = auth.npub.get().as_deref() == Some(publisher.as_str());
            let busy = loading.get()
                || validating.get()
                || publishing.get()
                || partial.get().is_some()
                || load_error.get().is_some();
            let Some(window) = web_sys::window() else {
                return;
            };
            let Some(document) = window.document() else {
                return;
            };
            if let Ok(tabs) = document.query_selector_all(".v2-store-editor-tabs [role='tab']") {
                for (index, (id, _)) in EDITOR_TABS.iter().enumerate() {
                    let Some(element) = tabs.item(index as u32) else {
                        continue;
                    };
                    let Ok(element) = element.dyn_into::<web_sys::Element>() else {
                        continue;
                    };
                    let tab_id = format!("store-editor-tab-{id}");
                    let panel_id = format!("store-editor-{id}");
                    let _ = element.set_attribute("id", &tab_id);
                    let _ = element.set_attribute("aria-controls", &panel_id);
                    let _ =
                        element.set_attribute("tabindex", if *id == selected { "0" } else { "-1" });
                }
            }
            if let Ok(Some(panel)) =
                document.query_selector(".v2-store-page-editor [role='tabpanel']")
            {
                let _ = panel.set_attribute("id", &format!("store-editor-{selected}"));
                let _ =
                    panel.set_attribute("aria-labelledby", &format!("store-editor-tab-{selected}"));
            }
            if let Ok(Some(fieldset)) = document.query_selector(".v2-store-page-editor fieldset") {
                if account_matches && !busy {
                    let _ = fieldset.remove_attribute("disabled");
                } else {
                    let _ = fieldset.set_attribute("disabled", "");
                }
            }
            if let Ok(actions) = document
                .query_selector_all(".v2-store-editor-footer button, .v2-store-editor-footer input")
            {
                for index in 0..actions.length() {
                    let Some(element) = actions.item(index) else {
                        continue;
                    };
                    let Ok(element) = element.dyn_into::<web_sys::Element>() else {
                        continue;
                    };
                    if account_matches && !busy {
                        let _ = element.remove_attribute("disabled");
                    } else {
                        let _ = element.set_attribute("disabled", "");
                    }
                }
            }
        }
    });

    Effect::new({
        let publisher = publisher.clone();
        let coordinate = coordinate.clone();
        let event_id = listing.event_id.clone();
        move |_| {
            // Re-run when the publisher asks to retry a failed load.
            load_attempt.track();
            let Some(event_id) = event_id.clone() else {
                loading.set(false);
                load_error.set(Some(
                    "The current signed listing event ID is unavailable.".to_string(),
                ));
                return;
            };
            let Some(initiating_account) = auth.npub.get_untracked() else {
                loading.set(false);
                return;
            };
            if initiating_account != publisher {
                loading.set(false);
                message.set(Some(
                    "Switch to the publisher account before loading Store Page authoring state."
                        .to_string(),
                ));
                return;
            }
            loading.set(true);
            load_error.set(None);
            operation_generation.update(|value| *value = value.wrapping_add(1));
            let generation = operation_generation.get_untracked();
            spawn_local({
                let publisher = publisher.clone();
                let coordinate = coordinate.clone();
                async move {
                    let result = invoke_load_publisher_store_page_editor(
                        publisher,
                        StorePageListingRef {
                            listing_coordinate: coordinate,
                            listing_event_id: event_id,
                        },
                        None,
                    )
                    .await;
                    if !accepts_account_response(
                        auth.npub.get_untracked().as_deref(),
                        &initiating_account,
                        operation_generation.try_get_untracked(),
                        generation,
                    ) {
                        loading.set(false);
                        return;
                    }
                    match result {
                        Ok(state) => {
                            let requires_association_review = !state.diagnostics.is_empty()
                                || state.listings.iter().any(|listing| !listing.reciprocal);
                            listings.set(state.listings.clone());
                            diagnostics.set(
                                state
                                    .diagnostics
                                    .into_iter()
                                    .map(|message| format!("Association: {message}"))
                                    .collect(),
                            );
                            validation_valid.set(None);
                            association_review_required.set(requires_association_review);
                            if draft.get_untracked() == baseline.get_untracked()
                                && !input_dirty.get_untracked()
                            {
                                associations.set(associations_from_revisions(&state.listings));
                                upload_context_generation
                                    .update(|value| *value = value.wrapping_add(1));
                                draft.set(state.draft.clone());
                                baseline.set(state.baseline_draft);
                            }
                        }
                        Err(error) => load_error.set(Some(error)),
                    }
                    loading.set(false);
                }
            });
        }
    });

    let update_complex = move || -> Result<Vec<StorePageListingMutation>, String> {
        let (adapted, mutations) =
            adapter_requests(draft.get_untracked(), &associations.get_untracked())?;
        draft.set(adapted);
        form_error.set(None);
        Ok(mutations)
    };

    let run_validation = Callback::new({
        let publisher = publisher.clone();
        let selected_coordinate = coordinate.clone();
        move |_: ()| {
            if loading.get_untracked()
                || validating.get_untracked()
                || publishing.get_untracked()
                || partial.get_untracked().is_some()
                || load_error.get_untracked().is_some()
            {
                return;
            }
            if auth.npub.get_untracked().as_deref() != Some(publisher.as_str()) {
                message.set(Some(
                    "Switch back to the account that published this game first.".to_string(),
                ));
                return;
            }
            let mutations = match update_complex() {
                Ok(mutations) => mutations,
                Err(error) => {
                    form_error.set(Some(error));
                    return;
                }
            };
            let Some(preview_listing) = mutations
                .iter()
                .find(|mutation| {
                    mutation.action == ListingPointerMutation::Link
                        && mutation.listing_coordinate == selected_coordinate
                })
                .map(|mutation| PublisherStorePageListingRevision {
                    listing_coordinate: mutation.listing_coordinate.clone(),
                    event_id: mutation.expected_event_id.clone(),
                    reciprocal: true,
                })
            else {
                message.set(Some(
                    "Keep this game linked to the page to preview its price.".to_string(),
                ));
                return;
            };
            validating.set(true);
            validation_valid.set(None);
            diagnostics.set(Vec::new());
            let request_draft = draft.get_untracked();
            let publisher = publisher.clone();
            let Some(initiating_account) = auth.npub.get_untracked() else {
                validating.set(false);
                return;
            };
            operation_generation.update(|value| *value = value.wrapping_add(1));
            let generation = operation_generation.get_untracked();
            spawn_local(async move {
                let result = invoke_validate_store_page_draft(
                    publisher,
                    request_draft,
                    preview_listing,
                    mutations,
                )
                .await;
                if !accepts_account_response(
                    auth.npub.get_untracked().as_deref(),
                    &initiating_account,
                    operation_generation.try_get_untracked(),
                    generation,
                ) {
                    validating.set(false);
                    return;
                }
                match result {
                    Ok(result) => {
                        validation_valid.set(Some(result.valid));
                        diagnostics.set(
                            result
                                .diagnostics
                                .into_iter()
                                .map(|diagnostic| {
                                    if result.valid {
                                        format!("Warning: {}", diagnostic.message)
                                    } else {
                                        diagnostic.message
                                    }
                                })
                                .collect(),
                        );
                        preview.set(result.preview);
                    }
                    Err(error) => message.set(Some(error)),
                }
                validating.set(false);
            });
        }
    });

    let publish = Callback::new({
        let session_auth = auth.clone();
        let publisher = publisher.clone();
        let listing_for_saved = listing.clone();
        let selected_coordinate = coordinate.clone();
        let recovery_key = key.clone();
        move |_: ()| {
            if loading.get_untracked()
                || validating.get_untracked()
                || publishing.get_untracked()
                || partial.get_untracked().is_some()
                || load_error.get_untracked().is_some()
            {
                return;
            }
            let mutations = match update_complex() {
                Ok(mutations) => mutations,
                Err(error) => {
                    form_error.set(Some(error));
                    return;
                }
            };
            if auth.npub.get_untracked().as_deref() != Some(publisher.as_str()) {
                message.set(Some(
                    "Switch back to the account that published this game first.".to_string(),
                ));
                return;
            }
            if association_review_required.get_untracked() {
                message.set(Some(
                    "Choose Link or Unlink for each game marked for review before publishing."
                        .to_string(),
                ));
                return;
            }
            let request_draft = draft.get_untracked();
            let Some(initiating_account) = auth.npub.get_untracked() else {
                return;
            };
            operation_generation.update(|value| *value = value.wrapping_add(1));
            let generation = operation_generation.get_untracked();
            publishing.set(true);
            let auth_epoch = session_auth.current_auth_flow();
            let response_auth = session_auth.clone();
            partial.set(None);
            transaction_selected_listing_event_id.set(listing_for_saved.event_id.clone());
            transaction_mutations.set(mutations.clone());
            transaction_draft.set(Some(request_draft.clone()));
            let publisher = publisher.clone();
            let listing_for_saved = listing_for_saved.clone();
            let selected_coordinate = selected_coordinate.clone();
            let recovery_key = recovery_key.clone();
            spawn_local(async move {
                let result =
                    invoke_publish_store_page(publisher, request_draft.clone(), mutations.clone())
                        .await;
                if operation_generation.try_get_untracked().is_none() {
                    return;
                }
                if !response_auth.is_current_auth_flow(auth_epoch) {
                    return;
                }
                if !accepts_account_response(
                    auth.npub.get_untracked().as_deref(),
                    &initiating_account,
                    operation_generation.try_get_untracked(),
                    generation,
                ) {
                    if let Ok(mut response) = result {
                        response.complete = false;
                        response.retryable = true;
                        let selected_listing_event_id =
                            selected_replacement_event_id(&response, &selected_coordinate)
                                .or(listing_for_saved.event_id);
                        save_recovery(
                            &recovery_key,
                            PublisherRecovery {
                                response,
                                mutations,
                                draft: request_draft,
                                selected_listing_event_id,
                            },
                        );
                    }
                    return;
                }
                match result {
                    Ok(result) => {
                        let mut updated_listing = listing_for_saved;
                        if let Some(event_id) =
                            selected_replacement_event_id(&result, &selected_coordinate)
                        {
                            transaction_selected_listing_event_id.set(Some(event_id));
                        }
                        if let Some(event_id) =
                            transaction_selected_listing_event_id.get_untracked()
                        {
                            updated_listing.event_id = Some(event_id);
                        }
                        if result.complete {
                            clear_recovery(&recovery_key);
                            // Record the clean state synchronously: `on_saved` below runs a
                            // guarded navigation before the cache effect re-runs, and a stale
                            // dirty entry would raise a false "unsaved changes" prompt.
                            save_cached_draft(
                                &recovery_key,
                                request_draft.clone(),
                                request_draft.clone(),
                                associations.get_untracked(),
                                false,
                            );
                            baseline.set(request_draft.clone());
                            draft.set(request_draft);
                            input_dirty.set(false);
                            forget_durable.run(());
                            message.set(Some("Store page published.".to_string()));
                            on_saved.run(updated_listing);
                        } else {
                            message.set(Some("The store page was published, but linking it to the game didn't finish. Select Retry below.".to_string()));
                            save_recovery(
                                &recovery_key,
                                PublisherRecovery {
                                    response: result.clone(),
                                    mutations: transaction_mutations.get_untracked(),
                                    draft: request_draft,
                                    selected_listing_event_id:
                                        transaction_selected_listing_event_id.get_untracked(),
                                },
                            );
                            partial.set(Some(result));
                        }
                    }
                    Err(error) => message.set(Some(error)),
                }
                publishing.set(false);
            });
        }
    });

    let retry = Callback::new({
        let session_auth = auth.clone();
        let publisher = publisher.clone();
        let listing_for_saved = listing.clone();
        let selected_coordinate = coordinate.clone();
        let recovery_key = key.clone();
        move |_: ()| {
            if loading.get_untracked() || validating.get_untracked() || publishing.get_untracked() {
                return;
            }
            if auth.npub.get_untracked().as_deref() != Some(publisher.as_str()) {
                message.set(Some(
                    "Switch back to the account that published this game first.".to_string(),
                ));
                return;
            }
            let Some(result) = partial.get_untracked() else {
                return;
            };
            let Some(page) = result.store_page.as_ref() else {
                return;
            };
            let all_mutations = transaction_mutations.get_untracked();
            if all_mutations.is_empty() {
                message.set(Some(
                    "The original publication transaction is unavailable.".to_string(),
                ));
                return;
            }
            let retry_mutations = retryable_mutations(&result, &all_mutations);
            if let Some(event_id) = selected_replacement_event_id(&result, &selected_coordinate) {
                transaction_selected_listing_event_id.set(Some(event_id));
            }
            let store_page_coordinate = result.store_page_coordinate.clone();
            let store_page_event_id = page.event_id.clone();
            let Some(initiating_account) = auth.npub.get_untracked() else {
                return;
            };
            operation_generation.update(|value| *value = value.wrapping_add(1));
            let generation = operation_generation.get_untracked();
            publishing.set(true);
            let publisher = publisher.clone();
            let listing_for_saved = listing_for_saved.clone();
            let selected_coordinate = selected_coordinate.clone();
            let recovery_key = recovery_key.clone();
            let recovery_draft = transaction_draft
                .get_untracked()
                .unwrap_or_else(|| draft.get_untracked());
            let recovery_selected_listing_event_id =
                transaction_selected_listing_event_id.get_untracked();
            let auth_epoch = session_auth.current_auth_flow();
            let response_auth = session_auth.clone();
            spawn_local(async move {
                let result = invoke_retry_store_page_pointer_sync(
                    publisher,
                    store_page_coordinate,
                    store_page_event_id,
                    retry_mutations,
                )
                .await;
                if operation_generation.try_get_untracked().is_none() {
                    return;
                }
                if !response_auth.is_current_auth_flow(auth_epoch) {
                    return;
                }
                if !accepts_account_response(
                    auth.npub.get_untracked().as_deref(),
                    &initiating_account,
                    operation_generation.try_get_untracked(),
                    generation,
                ) {
                    if let Ok(response) = result {
                        let selected_listing_event_id =
                            selected_replacement_event_id(&response, &selected_coordinate)
                                .or(recovery_selected_listing_event_id);
                        save_recovery(
                            &recovery_key,
                            PublisherRecovery {
                                response,
                                mutations: all_mutations,
                                draft: recovery_draft,
                                selected_listing_event_id,
                            },
                        );
                    }
                    return;
                }
                match result {
                    Ok(retried) if retried.retry_scope_complete => {
                        clear_recovery(&recovery_key);
                        let mut updated_listing = listing_for_saved;
                        if let Some(event_id) =
                            selected_replacement_event_id(&retried, &selected_coordinate)
                        {
                            transaction_selected_listing_event_id.set(Some(event_id));
                        }
                        if let Some(event_id) =
                            transaction_selected_listing_event_id.get_untracked()
                        {
                            updated_listing.event_id = Some(event_id);
                        }
                        if let Some(published_draft) = transaction_draft.get_untracked() {
                            save_cached_draft(
                                &recovery_key,
                                published_draft.clone(),
                                published_draft.clone(),
                                associations.get_untracked(),
                                false,
                            );
                            baseline.set(published_draft.clone());
                            draft.set(published_draft);
                            input_dirty.set(false);
                        }
                        partial.set(None);
                        message.set(Some("The game now links to this store page.".to_string()));
                        on_saved.run(updated_listing);
                    }
                    Ok(retried) => {
                        if let Some(event_id) =
                            selected_replacement_event_id(&retried, &selected_coordinate)
                        {
                            transaction_selected_listing_event_id.set(Some(event_id));
                        }
                        save_recovery(
                            &recovery_key,
                            PublisherRecovery {
                                response: retried.clone(),
                                mutations: transaction_mutations.get_untracked(),
                                draft: transaction_draft
                                    .get_untracked()
                                    .unwrap_or_else(|| draft.get_untracked()),
                                selected_listing_event_id: transaction_selected_listing_event_id
                                    .get_untracked(),
                            },
                        );
                        partial.set(Some(retried));
                    }
                    Err(error) => message.set(Some(error)),
                }
                publishing.set(false);
            });
        }
    });

    let clone_page = Callback::new({
        let publisher = publisher.clone();
        move |_: ()| {
            if loading.get_untracked()
                || validating.get_untracked()
                || publishing.get_untracked()
                || partial.get_untracked().is_some()
                || load_error.get_untracked().is_some()
            {
                return;
            }
            if auth.npub.get_untracked().as_deref() != Some(publisher.as_str()) {
                message.set(Some(
                    "Switch back to the account that published this game first.".to_string(),
                ));
                return;
            }
            let presentation_id = clone_id.get_untracked();
            if presentation_id.trim().is_empty() {
                message.set(Some("Enter an ID for the new store page.".to_string()));
                return;
            }
            let source = draft.get_untracked();
            let Some(initiating_account) = auth.npub.get_untracked() else {
                return;
            };
            operation_generation.update(|value| *value = value.wrapping_add(1));
            let generation = operation_generation.get_untracked();
            loading.set(true);
            spawn_local(async move {
                let result = invoke_clone_store_page(source, presentation_id).await;
                if !accepts_account_response(
                    auth.npub.get_untracked().as_deref(),
                    &initiating_account,
                    operation_generation.try_get_untracked(),
                    generation,
                ) {
                    loading.set(false);
                    return;
                }
                match result {
                    Ok(cloned) => {
                        associations.set(Vec::new());
                        upload_context_generation.update(|value| *value = value.wrapping_add(1));
                        draft.set(cloned);
                        preview.set(None);
                        message.set(Some(
                            "Copied. Choose which games use the new page before publishing."
                                .to_string(),
                        ));
                    }
                    Err(error) => message.set(Some(error)),
                }
                loading.set(false);
            });
        }
    });

    let link_existing = Callback::new({
        let publisher = publisher.clone();
        let coordinate = coordinate.clone();
        let event_id = listing.event_id.clone();
        move |_: ()| {
            if loading.get_untracked()
                || validating.get_untracked()
                || publishing.get_untracked()
                || partial.get_untracked().is_some()
                || load_error.get_untracked().is_some()
            {
                return;
            }
            if draft.get_untracked() != baseline.get_untracked() || input_dirty.get_untracked() {
                message.set(Some(
                    "Publish or discard your changes before loading another store page."
                        .to_string(),
                ));
                return;
            }
            let presentation_id = link_existing_id.get_untracked();
            let Some(event_id) = event_id.clone() else {
                message.set(Some(
                    "The selected listing event ID is unavailable.".to_string(),
                ));
                return;
            };
            if presentation_id.trim().is_empty() {
                message.set(Some("Enter the ID of the store page to use.".to_string()));
                return;
            }
            let Some(initiating_account) = auth.npub.get_untracked() else {
                return;
            };
            if initiating_account != publisher {
                message.set(Some(
                    "Switch back to the account that published this game first.".to_string(),
                ));
                return;
            }
            operation_generation.update(|value| *value = value.wrapping_add(1));
            let generation = operation_generation.get_untracked();
            loading.set(true);
            let publisher = publisher.clone();
            let coordinate = coordinate.clone();
            spawn_local(async move {
                let result = invoke_load_publisher_store_page_editor(
                    publisher,
                    StorePageListingRef {
                        listing_coordinate: coordinate,
                        listing_event_id: event_id,
                    },
                    Some(presentation_id),
                )
                .await;
                if !accepts_account_response(
                    auth.npub.get_untracked().as_deref(),
                    &initiating_account,
                    operation_generation.try_get_untracked(),
                    generation,
                ) {
                    loading.set(false);
                    return;
                }
                match result {
                    Ok(state) => {
                        let requires_association_review = !state.diagnostics.is_empty()
                            || state.listings.iter().any(|listing| !listing.reciprocal);
                        associations.set(associations_from_revisions(&state.listings));
                        listings.set(state.listings);
                        diagnostics.set(
                            state
                                .diagnostics
                                .into_iter()
                                .map(|message| format!("Association: {message}"))
                                .collect(),
                        );
                        validation_valid.set(None);
                        association_review_required.set(requires_association_review);
                        upload_context_generation.update(|value| *value = value.wrapping_add(1));
                        draft.set(state.draft.clone());
                        baseline.set(state.baseline_draft);
                        input_dirty.set(false);
                        message.set(Some(
                            "Store page loaded. Publishing links it to this game.".to_string(),
                        ));
                    }
                    Err(error) => message.set(Some(error)),
                }
                loading.set(false);
            });
        }
    });

    let on_back_click = move |_| {
        if loading.get_untracked() || validating.get_untracked() || publishing.get_untracked() {
            message.set(Some(
                "Wait for the current step to finish before leaving.".to_string(),
            ));
            return;
        }
        if partial.get_untracked().is_some() {
            message.set(Some(
                "Retry the unfinished publish before leaving. It's also kept under Finish publishing on the game."
                    .to_string(),
            ));
            return;
        }
        // Autosaved changes are kept, so leaving loses nothing; only ask when
        // edits haven't reached the device yet.
        let changed =
            draft.get_untracked() != baseline.get_untracked() || input_dirty.get_untracked();
        let saved = durable_saved.get_untracked().as_ref().is_some_and(|saved| {
            matches_saved_draft(saved, &draft.get_untracked(), &associations.get_untracked())
        });
        if changed && !saved {
            show_discard.set(true);
        } else {
            on_back.run(());
        }
    };

    let selected_platforms = StoredValue::new(listing.platforms.clone());
    let listing_for_preview = listing.clone();
    let coordinate_for_readiness = StoredValue::new(coordinate.clone());
    let coordinate_for_preview = StoredValue::new(coordinate.clone());
    let publisher_for_retry_disabled = StoredValue::new(publisher.clone());
    let publisher_for_discard = StoredValue::new(publisher.clone());

    view! {
        <section class="v2-publisher-studio v2-store-page-editor">
            <button class="v2-btn-secondary v2-publisher-back" on:click=on_back_click>"< Back to game"</button>
            <header class="v2-publisher-game-hero">
                <div>
                    <p class="v2-publisher-kicker">"Advanced store page tools"</p>
                    <h1>{listing.title.clone()}</h1>
                    <p class="v2-store-help">"For linking this game to another store page, copying the page, or checking which games it belongs to. To edit the page itself, use the Store page section of the game. Changes here are saved on this device as you type and go live only when you select Publish."</p>
                </div>
            </header>
            {move || durable_message.get().map(|message| view! { <p class="v2-create-inline-note" role="status">{message}</p> })}
            {move || stale_saved.get().then(|| view! {
                <div class="v2-create-inline-note" role="status">
                    <span>"You have unpublished changes made to an older version of this store page. Restoring them replaces what's shown; review them before publishing."</span>
                    " "
                    <button type="button" class="v2-btn-secondary" disabled=move || durable_busy.get() || publishing.get() on:click=move |_| { stale_saved.set(false); restore_durable.run(()); }>"Restore my changes"</button>
                    <button type="button" class="v2-btn-secondary" disabled=move || durable_busy.get() on:click=move |_| forget_durable.run(())>"Discard them"</button>
                </div>
            })}

            {move || loading.get().then(|| view! { <p>"Loading the store page…"</p> })}
            {move || load_error.get().map(|raw| view! {
                <section class="v2-publisher-panel v2-store-load-error" role="alert" aria-labelledby="store-editor-load-error-title">
                    <h2 id="store-editor-load-error-title">"The store page couldn't be loaded"</h2>
                    <p>{load_error_summary(&raw)}</p>
                    <p class="v2-store-help">"Editing and publishing stay off until the game and its store page load, so nothing is published from an incomplete copy."</p>
                    <button type="button" class="v2-btn-secondary" disabled=move || loading.get() on:click=move |_| load_attempt.update(|value| *value = value.wrapping_add(1))>"Retry loading"</button>
                    <details class="v2-publisher-diagnostics"><summary>"Technical details"</summary><p class="v2-store-mono">{raw}</p></details>
                </section>
            })}
            {move || message.get().map(|value| view! { <p class="v2-store-notice" role="status">{value}</p> })}
            {move || form_error.get().map(|value| view! { <p class="v2-store-alert" role="alert">{value}</p> })}
            {move || partial.get().map(|result| {
                let lifecycle = publication_lifecycle(publishing.get(), Some(&result));
                let page_status = result.store_page.as_ref().map(|page| {
                    format!(
                        "Store Page event {}: accepted by {} relay(s), {} failure(s), propagation {}",
                        page.event_id,
                        page.success_count,
                        page.failure_count,
                        if page.propagation_confirmed { "confirmed" } else { "not confirmed" }
                    )
                }).unwrap_or_else(|| "Store Page was not republished during this retry.".to_string());
                view! { <section class="v2-publisher-panel v2-store-publication" aria-labelledby="partial-store-page-title">
                    <h2 id="partial-store-page-title">"Publishing didn't finish"</h2>
                    <p class="v2-store-overall-status">{overall_publication_label(lifecycle)}</p>
                    <dl class="v2-store-stage-grid">
                        <div><dt>"Store page"</dt><dd class=lifecycle.store_page.class()>{lifecycle.store_page.label()}</dd></div>
                        <div><dt>"Link from the game"</dt><dd class=lifecycle.pointers.class()>{lifecycle.pointers.label()}</dd></div>
                    </dl>
                    <p>{page_status}</p>
                    {result.cache_error.map(|error| view! { <p class="v2-store-alert">{format!("Local cache update failed: {error}")}</p> })}
                    <ul class="v2-store-outcome-list">{result.listing_updates.into_iter().map(|outcome| view! { <li class="v2-store-outcome-row"><strong>{outcome.listing_coordinate}</strong><p>{format!("{:?}: published={}, propagation={}", outcome.action, outcome.published, outcome.propagation_confirmed)}</p>{outcome.error.map(|error| view! { <p class="v2-store-alert">{error}</p> })}</li> }).collect_view()}</ul>
                    <button class="v2-btn-secondary" type="button" disabled=move || validating.get() || publishing.get() || auth.npub.get().as_deref() != Some(publisher_for_retry_disabled.get_value().as_str()) on:click=move |_| retry.run(())>"Retry incomplete listing pointer synchronization"</button>
                </section> }
            })}

            <Show when=move || !diagnostics.get().is_empty()>
                <section class="v2-publisher-panel" aria-labelledby="store-editor-diagnostics-title">
                    <h2 id="store-editor-diagnostics-title">{move || match validation_valid.get() { Some(true) => "Validation warnings", Some(false) => "Blocking validation issues", None => "Association warnings" }}</h2>
                    <ul class="v2-store-diagnostic-list">
                        {move || diagnostics.get().into_iter().map(|item| {
                            let tab = diagnostic_tab(&item);
                            view! { <li><button type="button" on:click=move |_| active_tab.set(tab)>{item}</button></li> }
                        }).collect_view()}
                    </ul>
                </section>
            </Show>

            <button type="button" class="v2-btn-secondary v2-store-readiness-toggle" aria-expanded=move || aria_bool(readiness_open.get()) on:click=move |_| readiness_open.update(|open| *open = !*open)>"Readiness"</button>
            <div class="v2-publisher-management-layout v2-store-editor-layout">
            <main class="v2-publisher-main v2-store-editor-main">
                <StorePageContentEditor
                    draft=draft
                    input_dirty=input_dirty
                    active_tab=active_tab
                    readiness_state=Signal::derive(move || {
                        let platforms = linked_platforms(&selected_platforms.get_value(), &associations.get(), &coordinate_for_readiness.get_value());
                        readiness(&draft.get(), &associations.get(), &platforms, &diagnostics.get())
                    })
                    linked_platforms=Signal::derive(move || linked_platforms(&selected_platforms.get_value(), &associations.get(), &coordinate_for_readiness.get_value()))
                    listing_platforms=Signal::derive(move || selected_platforms.get_value())
                    disabled=Signal::derive(move || publishing.get() || partial.get().is_some() || load_error.get().is_some())
                    diagnostics=diagnostics
                    form_error=form_error
                    upload_context_generation=upload_context_generation
                    listing_publisher_npub=publisher.clone()
                    publisher_hex=canonical_publisher_hex.clone()
                    on_preview=run_validation
                    associations=(associations, association_review_required)
                />

                {move || preview.get().map(|presentation| view! {
                    <section class="v2-store-preview" class:v2-store-preview-narrow=move || preview_narrow.get() aria-label="Store Page preview" data-preview-source=CANONICAL_PREVIEW_SOURCE>
                        <div class="v2-store-preview-banner"><strong>"Preview"</strong><span>"Buying and outside links are turned off in the preview"</span><label>"Game"<select disabled><option>{coordinate_for_preview.get_value()}</option></select></label><div role="group" aria-label="Preview width"><button type="button" aria-pressed=move || aria_bool(!preview_narrow.get()) on:click=move |_| preview_narrow.set(false)>"Desktop"</button><button type="button" aria-pressed=move || aria_bool(preview_narrow.get()) on:click=move |_| preview_narrow.set(true)>"Narrow"</button></div></div>
                        <h2>{presentation.title.clone().unwrap_or_else(|| listing.title.clone())}</h2>
                        <p>{presentation.summary.clone().unwrap_or_else(|| listing.description.clone())}</p>
                        <div class="v2-store-preview-commerce"><strong>"Price"</strong><p>{preview_commerce_label(listing.price, &listing.currency, &listing.acquisition)}</p></div>
                        <StorePageRichDetail presentation=presentation preview=true />
                    </section>
                })}
            </main>
            <aside class="v2-publisher-panel v2-publisher-sidebar v2-store-readiness" class:v2-store-readiness-open=move || readiness_open.get()><h2>"Readiness"</h2>{move || { let platforms = linked_platforms(&listing_for_preview.platforms, &associations.get(), &coordinate_for_readiness.get_value()); let mut state = readiness(&draft.get(), &associations.get(), &platforms, &diagnostics.get()); if load_error.get().is_some() { state.blockers.insert(0, "The current listing and Store Page did not load. Retry loading before editing.".into()); } view! { <div><p class="v2-store-persistence">{persistence_label()}</p><p class="v2-store-revision">{revision_label(draft.get().loaded_event_id.as_deref())}</p><p class="v2-store-persistence-note">"Changes are saved on this device as you type. Nothing goes live until you select Publish."</p><h3>"Blocking issues"</h3>{if state.blockers.is_empty() { view! { <p class="v2-store-ok">"No known blockers"</p> }.into_any() } else { let target = first_blocker_target(&state.blockers); view! { <div><ul>{state.blockers.iter().cloned().map(|item| { let tab = diagnostic_tab(&item); view! { <li><button type="button" class="v2-store-blocker-link" on:click=move |_| { active_tab.set(tab); focus_editor_tab(tab); }>{item}</button></li> } }).collect_view()}</ul>{target.map(|target| { let tab = target.tab; let element_id = target.element_id.clone(); view! { <button type="button" class="v2-btn-secondary v2-store-first-blocker" on:click=move |_| { active_tab.set(tab); if !element_id.as_deref().is_some_and(focus_editor_element) { focus_editor_tab(tab); } }>{format!("Go to first blocker: {}", target.message)}</button> } })}</div> }.into_any() }}<h3>"Association warnings"</h3><ul>{state.warnings.into_iter().map(|item| view! { <li>{item}</li> }).collect_view()}</ul><h3>"Recommendations"</h3><ul>{state.recommendations.into_iter().map(|item| view! { <li>{item}</li> }).collect_view()}</ul></div> } }}<p class="v2-store-help">"Preview uses the core sanitizer and buyer renderer."</p></aside>
            </div>

            <footer class="v2-store-editor-footer"><span class="v2-store-footer-status" role="status">{move || if validating.get() { "Validating…".to_string() } else if publishing.get() { "Publishing…".to_string() } else { persistence_label().to_string() }}</span><button class="v2-btn-secondary" type="button" disabled=move || validating.get() on:click=move |_| run_validation.run(())>{move || if validating.get() { "Checking…" } else { "Check and preview" }}</button><button class="v2-btn-primary" type="button" disabled=move || publishing.get() on:click=move |_| publish.run(())>{move || if publishing.get() { "Publishing..." } else { "Publish" }}</button><details class="v2-store-overflow"><summary class="v2-btn-secondary">"More"</summary><div><label>"New store page ID"<input class="v2-input" prop:value=move || clone_id.get() on:input=move |event| clone_id.set(event_target_value(&event)) /></label><button type="button" on:click=move |_| clone_page.run(())>"Copy to a new store page"</button><label>"Existing store page ID"<input class="v2-input" prop:value=move || link_existing_id.get() on:input=move |event| link_existing_id.set(event_target_value(&event)) /></label><button type="button" on:click=move |_| link_existing.run(())>"Use an existing store page"</button><button type="button" on:click=move |_| show_discard.set(true)>"Discard unpublished changes"</button><details><summary>"Technical details"</summary>{move || diagnostics.get().into_iter().map(|item| view! { <p>{item}</p> }).collect_view()}</details></div></details></footer>

            <Dialog
                id="store-page-discard"
                open=Signal::derive(move || show_discard.get())
                title="Discard unpublished changes?"
                kicker="Store Page"
                description="Your unpublished changes to this store page will be deleted from this device. What's already published isn't affected."
                width=DialogWidth::Compact
                tone=DialogTone::Destructive
                policy=discard_close_contract().0
                dismissal=discard_close_contract().1
                initial_focus=DialogInitialFocus::Button(discard_keep_ref)
                close_label="Keep editing"
                on_close=UnsyncCallback::new(move |request: DialogCloseRequest| {
                    // Escape and the close control keep the user in the editor.
                    // Discarding stays an explicit, separate action.
                    if request.action == DialogCloseAction::Dismiss {
                        show_discard.set(false);
                    }
                })
                actions=move || {
                    let key = key.clone();
                    view! {
                        <button
                            node_ref=discard_keep_ref
                            type="button"
                            class="v2-btn-secondary"
                            on:click=move |_| show_discard.set(false)
                        >"Keep editing"</button>
                        <button
                            type="button"
                            class="v2-btn-danger"
                            on:click={
                                let key = key.clone();
                                move |_| {
                                    if loading.get_untracked()
                                        || validating.get_untracked()
                                        || publishing.get_untracked()
                                        || partial.get_untracked().is_some()
                                        || auth.npub.get_untracked().as_deref()
                                            != Some(publisher_for_discard.get_value().as_str())
                                    {
                                        show_discard.set(false);
                                        message.set(Some("The draft cannot be discarded while an operation is active or the publisher account is unavailable.".into()));
                                        return;
                                    }
                                    PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| {
                                        drafts.borrow_mut().remove(&key);
                                    });
                                    forget_durable.run(());
                                    on_back.run(());
                                }
                            }
                        >"Discard changes"</button>
                    }
                }
            />
        </section>
    }
}

/// Store Page content fields: the tab bar, every field panel and the media
/// upload dialog. Used by the standalone Store Page tools and embedded in the
/// Create/Edit game form, where the game details own the title, the genres and
/// the listing association (`embedded`).
/// Forget the desktop's record of a removed media item that was never
/// uploaded. Hosted media is left alone: removing it only drops the reference.
fn forget_staged_media(staged_ids: Vec<String>, publisher_hex: String) {
    if staged_ids.is_empty() {
        return;
    }
    spawn_local(async move {
        crate::ui_v2::components::blossom_media_upload::discard_staged_ids(
            &publisher_hex,
            staged_ids,
        )
        .await;
    });
}

/// The image a media card shows: an image's own file, a trailer's poster or
/// its automatic frame, or a staged file's local preview.
fn editor_media_thumb(
    item: &StorePageMediaItem,
    previews: Option<crate::ui_v2::components::blossom_media_upload::PendingMediaPreviews>,
) -> Signal<Option<String>> {
    use crate::ui_v2::components::trailer_poster::{
        playable_video_url, poster_source, PosterSource,
    };
    let state = media_slot_state(item);
    if item.media_type == "video" && state != MediaSlotState::Invalid {
        let preview = |url: &str| previews.and_then(|previews| previews.preview(url));
        let video_url = playable_video_url(&item.url, preview);
        let source = poster_source(item.thumbnail_url.as_deref(), &video_url, preview);
        return match source {
            PosterSource::Own(src) => Signal::derive(move || src.clone()),
            PosterSource::Auto => {
                crate::ui_v2::components::video_frame::use_auto_poster(video_url, item.id.clone())
                    .into()
            }
            PosterSource::None => Signal::derive(|| None),
        };
    }
    let thumb = match state {
        MediaSlotState::Referenced if item.media_type == "image" => Some(item.url.clone()),
        MediaSlotState::Pending => previews.and_then(|previews| previews.preview(&item.url)),
        _ => None,
    };
    Signal::derive(move || thumb.clone())
}

#[component]
pub fn StorePageContentEditor(
    draft: RwSignal<StorePageDraft>,
    input_dirty: RwSignal<bool>,
    active_tab: RwSignal<&'static str>,
    #[prop(into)] readiness_state: Signal<Readiness>,
    /// Platforms of the linked listing, which get requirement fields.
    #[prop(into)]
    linked_platforms: Signal<Vec<String>>,
    /// Platforms the listing declares, linked or not (explains an empty tab).
    #[prop(into)]
    listing_platforms: Signal<Vec<String>>,
    #[prop(into)] disabled: Signal<bool>,
    diagnostics: RwSignal<Vec<String>>,
    form_error: RwSignal<Option<String>>,
    upload_context_generation: RwSignal<u64>,
    listing_publisher_npub: String,
    publisher_hex: String,
    on_preview: Callback<()>,
    #[prop(optional)] associations: Option<(RwSignal<Vec<AssociationRow>>, RwSignal<bool>)>,
    #[prop(optional)] embedded: bool,
    /// Render these field groups stacked, without the tab bar, as part of a
    /// larger step-by-step flow. `None` keeps the tabbed standalone editor.
    #[prop(optional)]
    sections: Option<&'static [&'static str]>,
) -> impl IntoView {
    let shows = move |tab: &str| match sections {
        Some(list) => list.contains(&tab),
        None => active_tab.get() == tab,
    };
    // Inside a step flow the groups are plain sections of the step, not cards.
    let panel = if sections.is_some() {
        "v2-store-step-section"
    } else {
        "v2-publisher-panel"
    };
    let blossom_dialog_role = RwSignal::new(None::<String>);
    let pending_previews =
        use_context::<crate::ui_v2::components::blossom_media_upload::PendingMediaPreviews>();
    // Removing media not uploaded yet also forgets its file on the desktop.
    let staged_media_publisher = StoredValue::new(publisher_hex.clone());
    let description_preview = RwSignal::new(false);
    let genre_input = RwSignal::new(String::new());
    let feature_input = RwSignal::new(String::new());
    let locale_input = RwSignal::new("en".to_string());
    let custom_accessibility = RwSignal::new(String::new());
    // Only a change to which custom features exist redraws their rows, so
    // typing in a row's notes keeps focus.
    let custom_accessibility_list = Memo::new(move |_| {
        draft.with(|value| custom_accessibility_features(&value.content.accessibility))
    });
    let pending_removal = RwSignal::new(None::<(&'static str, usize)>);
    let media_url_generation = RwSignal::new(upload_context_generation.get_untracked());
    let media_urls = RwSignal::new(media_url_snapshot(&draft.get_untracked()));

    // A media URL edited by hand no longer matches the hash, type and size an
    // upload recorded for it; drop that integrity data instead of publishing it.
    Effect::new(move |_| {
        let current = draft.get();
        let current_urls = media_url_snapshot(&current);
        let generation = upload_context_generation.get();
        if media_url_generation.get_untracked() != generation {
            media_url_generation.set(generation);
            media_urls.set(current_urls);
            return;
        }
        let previous_urls = media_urls.get_untracked();
        let changed = current.content.media.iter().any(|media| {
            previous_urls
                .get(&media.id)
                .is_some_and(|previous| previous != &media.url)
                && (media.sha256.is_some() || media.mime_type.is_some() || media.size.is_some())
        });
        media_urls.set(current_urls);
        if changed {
            draft.update(|value| {
                clear_changed_media_integrity(value, &previous_urls);
            });
        }
    });

    let description_ref = NodeRef::<leptos::html::Textarea>::new();
    // Format the current selection in place and keep it selected, instead of
    // appending sample Markdown to the end of the description.
    let format_description = move |format: MarkdownFormat| {
        let Some(textarea) = description_ref.get_untracked() else {
            return;
        };
        let text = textarea.value();
        let caret_end = text.encode_utf16().count() as u32;
        let start = textarea
            .selection_start()
            .ok()
            .flatten()
            .unwrap_or(caret_end);
        let end = textarea.selection_end().ok().flatten().unwrap_or(start);
        let (next, select_start, select_end) = apply_markdown_format(
            &text,
            utf16_to_byte(&text, start as usize),
            utf16_to_byte(&text, end as usize),
            format,
        );
        textarea.set_value(&next);
        let _ = textarea.set_selection_range(
            byte_to_utf16(&next, select_start) as u32,
            byte_to_utf16(&next, select_end) as u32,
        );
        let _ = textarea.focus();
        draft.update(|value| value.content.description_markdown = next);
    };

    view! {
            <BlossomMediaUpload
                dialog_role=blossom_dialog_role
                listing_publisher_npub=listing_publisher_npub
                publisher_hex=publisher_hex
                context_generation=upload_context_generation
                draft=draft
                input_dirty=input_dirty
                defer_uploads=embedded
            />
            {sections.is_none().then(|| view! { <nav class="v2-store-editor-tabs" role="tablist" aria-label="Store Page fields">
                {EDITOR_TABS.into_iter().map(|(id, label)| {
                    let tab_state = move || {
                        let state = readiness_state.get();
                        editor_tab_state(id, &state.blockers, &state.warnings)
                    };
                    view! { <button
                        id=format!("store-editor-tab-{id}")
                        aria-controls=format!("store-editor-{id}")
                        tabindex=move || if active_tab.get() == id { 0 } else { -1 }
                        type="button"
                        role="tab"
                        aria-selected=move || aria_bool(active_tab.get() == id)
                        class:v2-store-editor-tab-active=move || active_tab.get() == id
                        class:v2-store-editor-tab-blocked=move || tab_state() == EditorTabState::Blocked
                        class:v2-store-editor-tab-warned=move || tab_state() == EditorTabState::Warned
                        on:keydown=move |event| { let next = match event.key().as_str() { "ArrowRight" => Some(adjacent_tab(id, 1)), "ArrowLeft" => Some(adjacent_tab(id, -1)), "Home" => Some(EDITOR_TABS[0].0), "End" => Some(EDITOR_TABS[EDITOR_TABS.len() - 1].0), _ => None }; if let Some(next) = next { event.prevent_default(); active_tab.set(next); focus_editor_tab(next); } }
                        on:click=move |_| active_tab.set(id)
                    >
                        <span>{label}</span>
                        {move || match tab_state() {
                            EditorTabState::Blocked => Some(view! { <span class="v2-store-tab-flag v2-store-tab-flag-blocked"><span aria-hidden="true">"!"</span><span class="sr-only">"has blocking issues"</span></span> }),
                            EditorTabState::Warned => Some(view! { <span class="v2-store-tab-flag v2-store-tab-flag-warned"><span aria-hidden="true">"*"</span><span class="sr-only">"has warnings"</span></span> }),
                            EditorTabState::Neutral => None,
                        }}
                    </button> }
                }).collect_view()}
            </nav> })}
                <fieldset class="v2-store-fieldset" disabled=move || disabled.get()>
                <Show when=move || shows("basic")><section id="store-editor-basic" role="tabpanel" class=format!("{panel} v2-store-form-grid")>
                    <h2 class="v2-store-span-all">{if embedded { "Release and credits" } else { "Basic Info" }}</h2>
                    {(!embedded).then(|| view! { <label>"Presentation ID"<input class="v2-input" disabled=move || draft.get().loaded_event_id.is_some() prop:value=move || draft.get().presentation_id on:input=move |event| draft.update(|value| value.presentation_id = event_target_value(&event)) /></label> })}
                    <div><span class="v2-store-field-label">"Release date"</span><DatePicker value=Signal::derive(move || draft.get().content.basic.release_date.unwrap_or_default()) on_value=Callback::new(move |date| draft.update(|value| value.content.basic.release_date = optional(date))) disabled=disabled /></div>
                    {(!embedded).then(|| view! { <label>"Title"<input class="v2-input" prop:value=move || draft.get().content.basic.title.unwrap_or_default() on:input:target=move |event| draft.update(|value| value.content.basic.title = optional_editor_text(event.target().value())) /></label> })}
                    {(!embedded).then(|| view! { <label>"Summary"<textarea class="v2-input" prop:value=move || draft.get().content.basic.summary.unwrap_or_default() on:input:target=move |event| draft.update(|value| value.content.basic.summary = optional_editor_text(event.target().value())) /><small>{move || format!("{} characters", draft.get().content.basic.summary.as_deref().unwrap_or_default().chars().count())}</small></label> })}
                    <label>"Developer display name"<input class="v2-input" prop:value=move || draft.get().content.basic.developer.unwrap_or_default() on:input:target=move |event| draft.update(|value| value.content.basic.developer = optional_editor_text(event.target().value())) /></label>
                    <label>"Publisher display name"<input class="v2-input" prop:value=move || draft.get().content.basic.publisher.unwrap_or_default() on:input:target=move |event| draft.update(|value| value.content.basic.publisher = optional_editor_text(event.target().value())) /></label>
                    {(!embedded).then(|| view! { <div class="v2-store-span-all"><span class="v2-store-field-label">"Genres"</span><div class="v2-store-chip-row">{move || draft.get().content.discovery.genres.unwrap_or_default().into_iter().enumerate().map(|(index, value)| view! { <button type="button" class="v2-chip" aria-label=format!("Remove genre {value}") on:click=move |_| draft.update(|item| { if let Some(values) = &mut item.content.discovery.genres { values.remove(index); } })>{value.clone()}" ×"</button> }).collect_view()}</div><div class="v2-store-add-row"><input class="v2-input" list="store-genre-suggestions" placeholder="Add genre" prop:value=move || genre_input.get() on:input=move |event| genre_input.set(event_target_value(&event)) /><datalist id="store-genre-suggestions"><option value="Action"/><option value="Adventure"/><option value="Puzzle"/><option value="Role-playing"/><option value="Strategy"/></datalist><button type="button" class="v2-btn-secondary" on:click=move |_| { let value = genre_input.get_untracked().trim().to_string(); if !value.is_empty() { draft.update(|item| item.content.discovery.genres.get_or_insert_default().push(value)); genre_input.set(String::new()); } }>"Add"</button></div></div> })}
                    <div class="v2-store-span-all"><span class="v2-store-field-label">"Features"</span><div class="v2-store-chip-row">{move || draft.get().content.discovery.features.unwrap_or_default().into_iter().enumerate().map(|(index, value)| view! { <button type="button" class="v2-chip" aria-label=format!("Remove feature {value}") on:click=move |_| draft.update(|item| { if let Some(values) = &mut item.content.discovery.features { values.remove(index); } })>{value.clone()}" ×"</button> }).collect_view()}</div><div class="v2-store-add-row"><input class="v2-input" list="store-feature-suggestions" placeholder="Add feature" prop:value=move || feature_input.get() on:input=move |event| feature_input.set(event_target_value(&event)) /><datalist id="store-feature-suggestions"><option value="Single-player"/><option value="Multiplayer"/><option value="Controller support"/><option value="Achievements"/></datalist><button type="button" class="v2-btn-secondary" on:click=move |_| { let value = feature_input.get_untracked().trim().to_string(); if !value.is_empty() { draft.update(|item| item.content.discovery.features.get_or_insert_default().push(value)); feature_input.set(String::new()); } }>"Add"</button></div></div>
                    {associations.map(|(associations, association_review_required)| view! { <section class="v2-store-span-all"><h3>"Associated listings"</h3><p class="v2-store-help">"Signed current-user-owned revisions. Changes publish as explicit pointer mutations."</p>{move || associations.get().into_iter().enumerate().map(|(index, row)| { let status = if row.reciprocal { "Reciprocal pointer current" } else { "Reciprocal pointer missing or incomplete" }; view! { <article class="v2-store-card"><strong>{row.listing_coordinate}</strong><p class="v2-store-mono">{row.event_id}</p><p>{status}</p><label>"Association action"<select class="v2-input" prop:value=format!("{:?}", row.action).to_ascii_lowercase() on:change=move |event| { let action = match event_target_value(&event).as_str() { "link" => ListingPointerMutation::Link, "unlink" => ListingPointerMutation::Unlink, _ => ListingPointerMutation::Review }; associations.update(|rows| if let Some(row) = rows.get_mut(index) { row.action = action; }); association_review_required.set(associations.get_untracked().iter().any(|row| row.action == ListingPointerMutation::Review)); input_dirty.set(true); }><option value="link">"Link"</option><option value="unlink">"Unlink"</option><option value="review">"Review"</option></select></label></article> } }).collect_view()}</section> })}
                </section></Show>

                <Show when=move || shows("description")><section role="tabpanel" class=format!("{panel}")><div class="v2-store-section-heading"><h2>"Description"</h2>{(!embedded).then(|| view! { <div role="group" aria-label="Description mode"><button type="button" class="v2-btn-secondary" aria-pressed=move || aria_bool(!description_preview.get()) on:click=move |_| description_preview.set(false)>"Write"</button><button type="button" class="v2-btn-secondary" aria-pressed=move || aria_bool(description_preview.get()) on:click=move |_| description_preview.set(true)>"Preview"</button></div> })}</div><Show when=move || embedded || !description_preview.get()><div class="v2-store-toolbar" role="toolbar" aria-label="Markdown formatting"><button type="button" on:click=move |_| format_description(MarkdownFormat::Bold)>"Bold"</button><button type="button" on:click=move |_| format_description(MarkdownFormat::Heading)>"Heading"</button><button type="button" on:click=move |_| format_description(MarkdownFormat::List)>"List"</button></div><label>"Markdown description"<textarea node_ref=description_ref class="v2-input v2-store-textarea-lg" prop:value=move || draft.get().content.description_markdown on:input=move |event| draft.update(|value| value.content.description_markdown = event_target_value(&event)) /></label><small>{move || format!("{} characters", draft.get().content.description_markdown.chars().count())}</small></Show><Show when=move || !embedded && description_preview.get()><div class="v2-store-canonical-placeholder"><strong>"Canonical preview only"</strong><p>"Validate the draft to render sanitized content with the buyer Store Page renderer below."</p><button type="button" class="v2-btn-secondary" on:click=move |_| on_preview.run(())>"Validate canonical preview"</button></div></Show><details class="v2-publisher-diagnostics"><summary>"Description diagnostics"</summary>{move || diagnostics.get().into_iter().map(|item| view! { <p>{item}</p> }).collect_view()}</details></section></Show>

                <Show when=move || shows("media")><section role="tabpanel" class=format!("{panel}")><div class="v2-store-section-heading"><h2>"Media"</h2><div class="v2-store-chip-row" role="group" aria-label="Add Store Page media"><button type="button" class="v2-btn-secondary" on:click=move |_| blossom_dialog_role.set(Some("hero".into()))>"Upload hero"</button><button type="button" class="v2-btn-secondary" on:click=move |_| blossom_dialog_role.set(Some("capsule".into()))>"Upload capsule"</button><button type="button" class="v2-btn-secondary" on:click=move |_| blossom_dialog_role.set(Some("screenshot".into()))>"Add screenshots"</button><button type="button" class="v2-btn-secondary" on:click=move |_| blossom_dialog_role.set(Some("trailer".into()))>"Add trailers"</button><button type="button" class="v2-btn-secondary" on:click=move |_| blossom_dialog_role.set(Some("feature".into()))>"Add feature images"</button><button type="button" class="v2-btn-secondary" on:click=move |_| draft.update(|value| { let id = unique_editor_id("media", value.content.media.iter().map(|item| item.id.as_str())); value.content.media.push(StorePageMediaItem { id, media_type: "image".into(), role: "screenshot".into(), url: String::new(), sha256: None, mime_type: None, size: None, thumbnail_url: None, alt: None, caption: None, width: None, height: None }); })>"Use existing URL"</button></div></div><p class="v2-store-help">"Recommended sizes: hero 1920×620 or larger, screenshots and feature images 1280×720 or larger, capsule 460×215. Removing media only removes its draft reference; it does not delete the hosted blob. Published media requires HTTPS; debug builds also allow HTTP loopback URLs for local testing."</p>{move || (embedded && draft.get().content.media.is_empty()).then(|| view! { <div class="v2-store-media-empty"><span class="v2-store-media-empty-art" aria-hidden="true">"ARTWORK PENDING"</span><p class="v2-store-media-empty-title">"No cover or screenshots yet"</p><p class="v2-store-help">"Upload a capsule to give the game a cover on game cards, and screenshots to show it in action. Without media the game appears with a placeholder."</p></div> })}{move || draft.get().content.media.into_iter().enumerate().map(|(index, item)| view! { <article class="v2-store-card">{embedded.then(|| { let status = media_slot_state(&item).label(); let thumb = editor_media_thumb(&item, pending_previews); let thumb_alt = item.alt.clone().unwrap_or_default(); view! { <div class="v2-store-media-thumb">{move || match thumb.get() { Some(src) => view! { <img src=src alt=thumb_alt.clone() loading="lazy" /> }.into_any(), None => view! { <span class="v2-store-media-thumb-pending" aria-hidden="true">"ARTWORK PENDING"</span> }.into_any() }}<span class="v2-store-help">{status}</span></div> } })}<div class="v2-store-card-actions"><button type="button" aria-label="Move media up" disabled=index == 0 on:click=move |_| { pending_removal.set(None); draft.update(|value| move_item(&mut value.content.media, index, -1)); }>"↑"</button><button type="button" aria-label="Move media down" on:click=move |_| { pending_removal.set(None); draft.update(|value| move_item(&mut value.content.media, index, 1)); }>"↓"</button><button type="button" aria-label="Delete media" on:click=move |_| { if pending_removal.get_untracked() == Some(("media", index)) { pending_removal.set(None); let removed_staged = draft.with_untracked(|value| value.content.media.get(index).map(|item| arcadestr_core::store_page::pending_staged_ids(item).map(str::to_string).collect::<Vec<_>>()).unwrap_or_default()); draft.update(|value| { let removed_id = value.content.media.get(index).map(|item| item.id.clone()); if index < value.content.media.len() { value.content.media.remove(index); } if let Some(removed_id) = removed_id { for section in &mut value.content.sections { if section.media_id.as_deref() == Some(removed_id.as_str()) { section.media_id = None; } } } }); forget_staged_media(removed_staged, staged_media_publisher.get_value()); } else { pending_removal.set(Some(("media", index))); } }>{move || if pending_removal.get() == Some(("media", index)) { "Confirm remove draft reference" } else { "Remove reference" }}</button></div><div class="v2-store-form-grid"><label>"Type"<select class="v2-input" prop:value=item.media_type.clone() on:change=move |event| draft.update(|value| if let Some(item) = value.content.media.get_mut(index) { item.media_type = event_target_value(&event); })><option value="image">"Image"</option><option value="video">"Video"</option></select></label><label>"Role"<select class="v2-input" prop:value=item.role.clone() on:change=move |event| { let role = event_target_value(&event); if matches!(role.as_str(), "hero" | "capsule") && draft.get_untracked().content.media.iter().enumerate().any(|(other, item)| other != index && item.role == role) { form_error.set(Some(format!("Only one {role} is allowed."))); } else { draft.update(|value| if let Some(item) = value.content.media.get_mut(index) { item.role = role; }); } }><option value="hero">"Hero"</option><option value="capsule">"Capsule"</option><option value="screenshot">"Screenshot"</option><option value="trailer">"Trailer"</option><option value="feature">"Feature"</option></select></label>{if media_slot_state(&item) == MediaSlotState::Pending { view! { <p class="v2-store-span-all v2-store-help">"Picked from this device. It uploads to your Blossom server when you publish."</p> }.into_any() } else { view! { <label class="v2-store-span-all">"Media URL"<input type="url" class="v2-input" prop:value=item.url.clone() on:input=move |event| draft.update(|value| if let Some(item) = value.content.media.get_mut(index) { item.url = event_target_value(&event); }) /></label> }.into_any() }}<label>"Alternative text"<input class="v2-input" prop:value=item.alt.clone().unwrap_or_default() on:input=move |event| draft.update(|value| if let Some(item) = value.content.media.get_mut(index) { item.alt = optional(event_target_value(&event)); }) /></label>{(item.media_type == "video").then(|| view! { <TrailerPosterEditor draft=draft input_dirty=input_dirty item_id=item.id.clone() video_url=crate::ui_v2::components::trailer_poster::playable_video_url(&item.url, |url| pending_previews.and_then(|previews| previews.preview(url))) thumbnail_url=item.thumbnail_url.clone() publisher_hex=staged_media_publisher.get_value() /> })}</div><details class="v2-store-media-more"><summary>"More details"</summary><div class="v2-store-form-grid"><label>"Caption"<input class="v2-input" prop:value=item.caption.clone().unwrap_or_default() on:input=move |event| draft.update(|value| if let Some(item) = value.content.media.get_mut(index) { item.caption = optional(event_target_value(&event)); }) /></label>{arcadestr_core::store_page::pending_thumbnail_id(&item).is_none().then(|| view! { <label>{if item.media_type == "video" { "Poster URL" } else { "Thumbnail URL" }}<input type="url" class="v2-input" prop:value=item.thumbnail_url.clone().unwrap_or_default() on:input=move |event| draft.update(|value| if let Some(item) = value.content.media.get_mut(index) { item.thumbnail_url = optional(event_target_value(&event)); }) /></label> })}<label>"Width"<input type="number" min="1" class="v2-input" prop:value=item.width.map(|value| value.to_string()).unwrap_or_default() on:input=move |event| draft.update(|value| if let Some(item) = value.content.media.get_mut(index) { item.width = event_target_value(&event).parse().ok(); }) /></label><label>"Height"<input type="number" min="1" class="v2-input" prop:value=item.height.map(|value| value.to_string()).unwrap_or_default() on:input=move |event| draft.update(|value| if let Some(item) = value.content.media.get_mut(index) { item.height = event_target_value(&event).parse().ok(); }) /></label></div></details>{(!embedded).then(|| view! { <div class="v2-store-canonical-placeholder"><strong>{media_slot_state(&item).label()}</strong><p>"Media is rendered only after canonical validation in Preview. A completed upload is not a published Store Page."</p></div> })}</article> }).collect_view()}</section></Show>

                <Show when=move || shows("sections")><section role="tabpanel" class=format!("{panel}")><div class="v2-store-section-heading"><h2>"Feature Sections"</h2><button type="button" class="v2-btn-secondary" on:click=move |_| draft.update(|value| { let id = unique_editor_id("section", value.content.sections.iter().map(|section| section.id.as_str())); value.content.sections.push(StorePageSection { id, heading: String::new(), body_markdown: String::new(), media_id: None, layout: "text".into() }); })>"Add section"</button></div>{move || { let media = draft.get().content.media; draft.get().content.sections.into_iter().enumerate().map(|(index, section)| { let options = media.clone(); view! { <article class="v2-store-card"><div class="v2-store-card-actions"><button type="button" aria-label="Move section up" disabled=index == 0 on:click=move |_| { pending_removal.set(None); draft.update(|value| move_item(&mut value.content.sections, index, -1)); }>"↑"</button><button type="button" aria-label="Move section down" on:click=move |_| { pending_removal.set(None); draft.update(|value| move_item(&mut value.content.sections, index, 1)); }>"↓"</button><button type="button" aria-label="Remove section" on:click=move |_| { if pending_removal.get_untracked() == Some(("section", index)) { pending_removal.set(None); draft.update(|value| { if index < value.content.sections.len() { value.content.sections.remove(index); } }); } else { pending_removal.set(Some(("section", index))); } }>{move || if pending_removal.get() == Some(("section", index)) { "Confirm remove" } else { "Remove" }}</button></div><label>"Layout"<select class="v2-input" prop:value=section.layout on:change=move |event| draft.update(|value| if let Some(section) = value.content.sections.get_mut(index) { section.layout = event_target_value(&event); })><option value="text">"Text"</option><option value="media-left">"Media left"</option><option value="media-right">"Media right"</option><option value="media-wide">"Media wide"</option></select></label><label>"Heading"<input class="v2-input" prop:value=section.heading on:input=move |event| draft.update(|value| if let Some(section) = value.content.sections.get_mut(index) { section.heading = event_target_value(&event); }) /></label><label>"Media"<select class="v2-input" prop:value=section.media_id.unwrap_or_default() on:change=move |event| draft.update(|value| if let Some(section) = value.content.sections.get_mut(index) { section.media_id = optional(event_target_value(&event)); })><option value="">"No media"</option>{options.into_iter().map(|item| view! { <option value=item.id.clone()>{format!("{} · {}", item.role, item.id)}</option> }).collect_view()}</select></label><label>"Section Markdown"<textarea class="v2-input v2-store-textarea-md" prop:value=section.body_markdown on:input=move |event| draft.update(|value| if let Some(section) = value.content.sections.get_mut(index) { section.body_markdown = event_target_value(&event); }) /></label>{(!embedded).then(|| view! { <button type="button" class="v2-btn-secondary" on:click=move |_| on_preview.run(())>"Preview canonical section"</button> })}</article> } }).collect_view() }}</section></Show>

                <Show when=move || shows("requirements")><section role="tabpanel" class=format!("{panel}")><h2>"Requirements"</h2><p class="v2-store-help">{if embedded { "Minimum and recommended requirements for each platform your game supports. Nothing is detected from the build." } else { "Platforms come from the selected linked authoritative listing; no compatibility is inferred." }}</p>{move || { let platforms = linked_platforms.get(); if platforms.is_empty() { view! { <p class="v2-store-help">{if embedded { "Your game has no platforms yet. Add them in Delivery & builds; each platform then gets its own requirements here." } else { requirements_empty_message(&listing_platforms.get()) }}</p> }.into_any() } else { platforms.into_iter().map(|platform| { let label = platform_label(&platform); let platform_min = platform.clone(); let platform_rec = platform.clone(); view! { <article class="v2-store-card"><h3>{label}</h3>{[("Minimum", true), ("Recommended", false)].into_iter().map(|(name, minimum)| { let key = if minimum { platform_min.clone() } else { platform_rec.clone() }; view! { <fieldset class="v2-store-tier"><legend>{name}</legend>{[("Operating system", "os"), ("Processor", "processor"), ("Memory", "memory"), ("Graphics", "graphics"), ("Storage", "storage"), ("Additional", "additional")].into_iter().map(|(label, field)| { let key = key.clone(); let value_key = key.clone(); view! { <label>{label}<input class="v2-input" prop:value=move || { let requirement = draft.get().content.requirements.get(&value_key).cloned().unwrap_or_default(); let tier = if minimum { requirement.minimum } else { requirement.recommended }; tier.and_then(|tier| match field { "os" => tier.os, "processor" => tier.processor, "memory" => tier.memory, "graphics" => tier.graphics, "storage" => tier.storage, _ => tier.additional }).unwrap_or_default() } on:input=move |event| { let input = optional(event_target_value(&event)); draft.update(|value| { let requirement = value.content.requirements.entry(key.clone()).or_default(); let tier = if minimum { requirement.minimum.get_or_insert_default() } else { requirement.recommended.get_or_insert_default() }; match field { "os" => tier.os = input, "processor" => tier.processor = input, "memory" => tier.memory = input, "graphics" => tier.graphics = input, "storage" => tier.storage = input, _ => tier.additional = input } }); } /></label> } }).collect_view()}</fieldset> } }).collect_view()}</article> } }).collect_view().into_any() } }}</section></Show>

                <Show when=move || shows("languages")><section role="tabpanel" class=format!("{panel}")><div class="v2-store-section-heading"><h2>"Languages"</h2><div class="v2-store-add-row"><label>"Language"<select class="v2-input" prop:value=move || locale_input.get() on:change=move |event| locale_input.set(event_target_value(&event))><option value="en">"English (en)"</option><option value="es">"Spanish (es)"</option><option value="pt-BR">"Portuguese — Brazil (pt-BR)"</option><option value="fr">"French (fr)"</option><option value="de">"German (de)"</option><option value="ja">"Japanese (ja)"</option><option value="zh-CN">"Chinese — Simplified (zh-CN)"</option></select></label><button type="button" class="v2-btn-secondary" on:click=move |_| { let code = locale_input.get_untracked(); draft.update(|value| { let values = value.content.languages.get_or_insert_default(); if !values.iter().any(|entry| entry.code == code) { values.push(LanguageSupport { code, interface: true, audio: false, subtitles: false }); } }); }>"Add language"</button></div></div>{move || draft.get().content.languages.unwrap_or_default().into_iter().enumerate().map(|(index, language)| view! { <article class="v2-store-card v2-store-language-row"><strong>{format!("{} ({})", crate::ui_v2::components::store_page_detail::language_display_name(&language.code), language.code)}</strong><label><input type="checkbox" prop:checked=language.interface on:change=move |event| draft.update(|value| if let Some(entry) = value.content.languages.as_mut().and_then(|values| values.get_mut(index)) { entry.interface = event_target_checked(&event); }) />" Interface"</label><label><input type="checkbox" prop:checked=language.audio on:change=move |event| draft.update(|value| if let Some(entry) = value.content.languages.as_mut().and_then(|values| values.get_mut(index)) { entry.audio = event_target_checked(&event); }) />" Audio"</label><label><input type="checkbox" prop:checked=language.subtitles on:change=move |event| draft.update(|value| if let Some(entry) = value.content.languages.as_mut().and_then(|values| values.get_mut(index)) { entry.subtitles = event_target_checked(&event); }) />" Subtitles"</label><button type="button" on:click=move |_| draft.update(|value| if let Some(values) = &mut value.content.languages { values.remove(index); if values.is_empty() { value.content.languages = None; } })>"Remove"</button></article> }).collect_view()}</section></Show>

                <Show when=move || shows("accessibility")><section role="tabpanel" class=format!("{panel}")><h2>"Accessibility"</h2><p class="v2-store-help">"Publisher-provided accessibility information. Verify every claim."</p>{BUILT_IN_ACCESSIBILITY.into_iter().map(|(group, feature)| view! { <article class="v2-store-accessibility-row"><div><small>{group}</small><strong>{platform_label(feature)}</strong></div><label><input type="checkbox" prop:checked=move || draft.get().content.accessibility.iter().find(|entry| entry.feature == feature).is_some_and(|entry| entry.supported) on:change=move |event| { let supported = event_target_checked(&event); draft.update(|value| set_accessibility_supported(&mut value.content.accessibility, feature, supported)); } />" Supported"</label><label>"Optional notes"<input class="v2-input" prop:value=move || draft.get().content.accessibility.iter().find(|entry| entry.feature == feature).and_then(|entry| entry.notes.clone()).unwrap_or_default() on:input=move |event| { let notes = optional(event_target_value(&event)); draft.update(|value| set_accessibility_notes(&mut value.content.accessibility, feature, notes)); } /></label></article> }).collect_view()}{move || custom_accessibility_list.get().into_iter().map(|feature| { let checked_feature = feature.clone(); let toggle_feature = feature.clone(); let notes_feature = feature.clone(); let notes_value = feature.clone(); let remove_feature = feature.clone(); view! { <article class="v2-store-accessibility-row"><div><small>"Custom"</small><strong>{platform_label(&feature)}</strong></div><label><input type="checkbox" prop:checked=move || draft.with(|value| value.content.accessibility.iter().any(|entry| entry.feature == checked_feature && entry.supported)) on:change=move |event| { let supported = event_target_checked(&event); draft.update(|value| set_accessibility_supported(&mut value.content.accessibility, &toggle_feature, supported)); } />" Supported"</label><label>"Optional notes"<input class="v2-input" prop:value=move || draft.with(|value| value.content.accessibility.iter().find(|entry| entry.feature == notes_value).and_then(|entry| entry.notes.clone()).unwrap_or_default()) on:input=move |event| { let notes = optional(event_target_value(&event)); draft.update(|value| set_accessibility_notes(&mut value.content.accessibility, &notes_feature, notes)); } /></label><button type="button" class="v2-btn-secondary" aria-label=format!("Remove {}", platform_label(&feature)) on:click=move |_| draft.update(|value| remove_accessibility(&mut value.content.accessibility, &remove_feature))>"Remove"</button></article> } }).collect_view()}<details class="v2-publisher-diagnostics"><summary>"Advanced custom identifier"</summary><div class="v2-store-add-row"><input class="v2-input" placeholder="publisher-defined-feature" prop:value=move || custom_accessibility.get() on:input=move |event| custom_accessibility.set(event_target_value(&event)) /><button type="button" class="v2-btn-secondary" on:click=move |_| { let feature = custom_accessibility.get_untracked(); if !feature.trim().is_empty() { draft.update(|value| add_custom_accessibility(&mut value.content.accessibility, &feature)); custom_accessibility.set(String::new()); } }>"Add"</button></div></details></section></Show>

                <Show when=move || shows("links")><section role="tabpanel" class=format!("{panel} v2-store-form-grid")><h2 class="v2-store-span-all">"Links"</h2>
                    <p class="v2-store-help v2-store-span-all">"Use full HTTPS addresses. An invalid link blocks publishing instead of being left out."</p>
                    {(0..LINK_COUNT).map(|index| {
                        let label = store_page_links(&draft.get_untracked().content.links)[index].0;
                        let error_id = format!("store-editor-link-error-{index}");
                        let invalid = move || store_page_links(&draft.get().content.links)[index].1.is_some_and(|url| !store_page_url_valid(url));
                        view! { <label>{label}<input class="v2-input" type="url" inputmode="url" placeholder="https://" aria-invalid=move || aria_bool(invalid()) aria-describedby=error_id.clone() prop:value=move || store_page_links(&draft.get().content.links)[index].1.unwrap_or_default().to_string() on:input=move |event| { let value = optional(event_target_value(&event)); draft.update(|draft| *link_slot(&mut draft.content.links, index) = value); } /><span id=error_id.clone() class="v2-store-alert" hidden=move || !invalid()>"Not a valid HTTPS address, for example https://example.com/page"</span></label> }
                    }).collect_view()}
                </section></Show>
                <Show when=move || !embedded && shows("sections")>
                    <button type="button" class="v2-btn-secondary" on:click=move |_| on_preview.run(())>"Preview sections with canonical validation"</button>
                </Show>
                </fieldset>
    }
}

#[cfg(test)]
mod accessibility_tests {
    use super::*;

    fn entry(feature: &str, supported: bool) -> AccessibilityFeature {
        AccessibilityFeature {
            feature: feature.into(),
            supported,
            notes: None,
        }
    }

    #[test]
    fn custom_features_get_their_own_rows_once_each() {
        let entries = vec![
            entry("subtitles", true),
            entry("haptic-cues", true),
            entry("one-handed", true),
            entry("haptic-cues", true),
        ];
        assert_eq!(
            custom_accessibility_features(&entries),
            ["haptic-cues", "one-handed"]
        );
    }

    #[test]
    fn adding_a_custom_feature_twice_lists_it_once() {
        let mut entries = Vec::new();
        add_custom_accessibility(&mut entries, " haptic-cues ");
        add_custom_accessibility(&mut entries, "haptic-cues");
        add_custom_accessibility(&mut entries, "   ");
        assert_eq!(entries, vec![entry("haptic-cues", true)]);
    }

    #[test]
    fn removing_a_feature_removes_every_copy_and_nothing_else() {
        let mut entries = vec![
            entry("haptic-cues", true),
            entry("subtitles", true),
            entry("haptic-cues", false),
        ];
        remove_accessibility(&mut entries, "haptic-cues");
        assert_eq!(entries, vec![entry("subtitles", true)]);
        assert!(custom_accessibility_features(&entries).is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dismissing_the_discard_confirmation_keeps_the_user_in_the_editor() {
        use crate::ui_v2::components::{resolve_close, DialogCloseAction, DialogCloseSource};

        let (policy, dismissal) = discard_close_contract();
        for source in [DialogCloseSource::Escape, DialogCloseSource::CloseButton] {
            assert_eq!(
                resolve_close(policy, dismissal, false, source),
                DialogCloseAction::Dismiss,
                "{source:?} cancels the discard, it never performs it"
            );
        }
        assert_eq!(
            resolve_close(policy, dismissal, false, DialogCloseSource::Backdrop),
            DialogCloseAction::Ignore
        );
    }

    #[test]
    fn keep_editing_receives_initial_focus_on_the_discard_confirmation() {
        let source = include_str!("store_page_publish.rs");
        assert!(source.contains("initial_focus=DialogInitialFocus::Button(discard_keep_ref)"));
        assert!(source.contains(r#">"Keep editing"</button>"#));
    }

    #[test]
    fn discarding_publisher_drafts_only_removes_dirty_ones() {
        PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| drafts.borrow_mut().clear());
        let empty = || StorePageDraft::new("presentation".to_string(), Vec::new());
        let clean = CachedDraft {
            draft: empty(),
            baseline: empty(),
            associations: Vec::new(),
            input_dirty: false,
        };
        let mut dirty = clean.clone();
        dirty.input_dirty = true;
        PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| {
            let mut drafts = drafts.borrow_mut();
            drafts.insert(draft_key("npub-a", "dirty-listing"), dirty);
            drafts.insert(draft_key("npub-a", "clean-listing"), clean.clone());
            drafts.insert(draft_key("npub-b", "other-listing"), clean);
        });

        discard_publisher_store_page_drafts("npub-a");

        assert!(publisher_store_page_dirty_coordinates("npub-a").is_empty());
        PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| {
            let drafts = drafts.borrow();
            // Clean cached drafts survive: there was nothing unsaved to lose.
            assert!(drafts.contains_key(&draft_key("npub-a", "clean-listing")));
            // Another publisher's drafts are never touched.
            assert!(drafts.contains_key(&draft_key("npub-b", "other-listing")));
            assert!(!drafts.contains_key(&draft_key("npub-a", "dirty-listing")));
        });
        PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| drafts.borrow_mut().clear());
    }
    use crate::tauri_bridge::{EventPublishOutcome, ListingPointerPublishOutcome};

    #[test]
    fn typed_adapter_preserves_supported_v1_fields() {
        let mut draft = StorePageDraft::new("page".into(), Vec::new());
        draft.content.media.push(StorePageMediaItem {
            id: "hero".into(),
            media_type: "image".into(),
            role: "hero".into(),
            url: "https://cdn.example/hero.png".into(),
            sha256: None,
            mime_type: None,
            size: None,
            thumbnail_url: None,
            alt: Some("alt | text".into()),
            caption: None,
            width: Some(1920),
            height: Some(1080),
        });
        draft.content.sections.push(StorePageSection {
            id: "section-1".into(),
            heading: "Intro".into(),
            body_markdown: "Hello **world**".into(),
            media_id: Some("hero".into()),
            layout: "media-wide".into(),
        });
        draft.content.languages = Some(vec![LanguageSupport {
            code: "en".into(),
            interface: true,
            audio: false,
            subtitles: true,
        }]);
        draft.content.accessibility.push(AccessibilityFeature {
            feature: "subtitles".into(),
            supported: true,
            notes: Some("Configurable".into()),
        });
        let associations = vec![AssociationRow {
            listing_coordinate: "listing".into(),
            event_id: "event".into(),
            reciprocal: true,
            action: ListingPointerMutation::Link,
            relay_hint: None,
        }];
        let (adapted, mutations) = adapter_requests(draft, &associations).expect("typed adapter");
        assert_eq!(adapted.content.media[0].width, Some(1920));
        assert_eq!(
            adapted.content.sections[0].media_id.as_deref(),
            Some("hero")
        );
        assert_eq!(adapted.content.languages.as_ref().map(Vec::len), Some(1));
        assert!(adapted.content.accessibility[0].supported);
        assert_eq!(mutations[0].action, ListingPointerMutation::Link);
    }

    #[test]
    fn editor_text_preserves_spaces_while_typing() {
        assert_eq!(
            optional_editor_text("Arcade ".into()).as_deref(),
            Some("Arcade ")
        );
        assert_eq!(
            optional_editor_text("Arcade Studio".into()).as_deref(),
            Some("Arcade Studio")
        );
        assert_eq!(optional_editor_text(String::new()), None);
    }

    #[test]
    fn manual_url_change_clears_stale_integrity_assertions() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let mut draft = StorePageDraft::new("page".into(), Vec::new());
        draft.content.media.push(StorePageMediaItem {
            id: "uploaded".into(),
            media_type: "image".into(),
            role: "screenshot".into(),
            url: format!("https://cdn.example/{hash}.png"),
            sha256: Some(hash.into()),
            mime_type: Some("image/png".into()),
            size: Some(42),
            thumbnail_url: None,
            alt: None,
            caption: None,
            width: None,
            height: None,
        });
        let previous_urls = media_url_snapshot(&draft);

        draft.content.media[0].url = format!("https://other.example/{hash}.png");
        assert!(clear_changed_media_integrity(&mut draft, &previous_urls));
        let media = &draft.content.media[0];
        assert_eq!(
            (media.sha256.as_ref(), media.mime_type.as_ref(), media.size),
            (None, None, None)
        );
    }

    #[test]
    fn association_editor_distinguishes_link_unlink_and_review() {
        let rows = [
            ListingPointerMutation::Link,
            ListingPointerMutation::Unlink,
            ListingPointerMutation::Review,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, action)| AssociationRow {
            listing_coordinate: format!("listing-{index}"),
            event_id: format!("event-{index}"),
            reciprocal: false,
            action,
            relay_hint: None,
        })
        .collect::<Vec<_>>();
        let (_, values) = adapter_requests(StorePageDraft::new("page".into(), Vec::new()), &rows)
            .expect("adapter");
        assert_eq!(
            values.iter().map(|value| value.action).collect::<Vec<_>>(),
            vec![
                ListingPointerMutation::Link,
                ListingPointerMutation::Unlink,
                ListingPointerMutation::Review
            ]
        );
    }

    #[test]
    fn media_reorder_and_singular_roles_are_enforced() {
        let item = |id: &str, role: &str| StorePageMediaItem {
            id: id.into(),
            media_type: "image".into(),
            role: role.into(),
            url: format!("https://cdn.example/{id}.png"),
            sha256: None,
            mime_type: None,
            size: None,
            thumbnail_url: None,
            alt: None,
            caption: None,
            width: None,
            height: None,
        };
        let mut media = vec![item("a", "screenshot"), item("b", "screenshot")];
        move_item(&mut media, 1, -1);
        assert_eq!(media[0].id, "b");
        let mut draft = StorePageDraft::new("page".into(), Vec::new());
        draft.content.media = vec![item("hero-a", "hero"), item("hero-b", "hero")];
        assert!(adapter_requests(draft, &[]).is_err());
    }

    #[test]
    fn section_media_selection_must_reference_typed_media() {
        let mut draft = StorePageDraft::new("page".into(), Vec::new());
        draft.content.sections.push(StorePageSection {
            id: "section-1".into(),
            heading: "Details".into(),
            body_markdown: String::new(),
            media_id: Some("missing".into()),
            layout: "media-left".into(),
        });
        assert!(adapter_requests(draft, &[]).is_err());
    }

    #[test]
    fn publisher_draft_cache_is_scoped_by_account() {
        let mut draft = StorePageDraft::new("page".into(), vec!["listing".into()]);
        let baseline = draft.clone();
        draft.content.description_markdown = "unsaved".into();
        save_cached_draft("npub-a|listing", draft.clone(), baseline, Vec::new(), true);
        assert!(cached_draft("npub-a|listing").is_some());
        assert!(cached_draft("npub-b|listing").is_none());
        assert_eq!(
            publisher_store_page_dirty_coordinates("npub-a"),
            vec!["listing".to_string()]
        );
        assert!(publisher_store_page_dirty_coordinates("npub-b").is_empty());
        PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| drafts.borrow_mut().clear());
    }

    #[test]
    fn publisher_dashboard_sees_only_dirty_in_session_store_page_drafts() {
        let clean = StorePageDraft::new("clean".into(), vec!["clean-listing".into()]);
        save_cached_draft(
            "npub-dashboard|clean-listing",
            clean.clone(),
            clean,
            Vec::new(),
            false,
        );
        let baseline = StorePageDraft::new("dirty".into(), vec!["dirty-listing".into()]);
        let mut dirty = baseline.clone();
        dirty.content.description_markdown = "Unsaved".into();
        save_cached_draft(
            "npub-dashboard|dirty-listing",
            dirty,
            baseline,
            Vec::new(),
            true,
        );

        assert_eq!(
            publisher_store_page_dirty_coordinates("npub-dashboard"),
            vec!["dirty-listing".to_string()]
        );
        assert!(publisher_store_page_dirty_coordinates("npub-other").is_empty());
        PUBLISHER_STORE_PAGE_DRAFTS.with(|drafts| drafts.borrow_mut().clear());
    }

    #[test]
    fn new_draft_keeps_selected_listing_association_before_load() {
        let coordinate = "30402:publisher:game";
        let mut draft = StorePageDraft::new("game".into(), Vec::new());
        let mut associations = Vec::new();

        seed_new_draft_association(
            &mut draft,
            &mut associations,
            coordinate,
            Some("listing-event"),
        );

        assert_eq!(draft.listing_coordinates, vec![coordinate.to_string()]);
        assert_eq!(associations[0].listing_coordinate, coordinate);
    }

    #[test]
    fn linked_platforms_use_only_selected_authoritative_listing_values() {
        let platforms = vec!["linux-x86_64".to_string(), "windows-x86_64".to_string()];
        let mut associations = vec![AssociationRow {
            listing_coordinate: "selected".into(),
            event_id: "event".into(),
            reciprocal: true,
            action: ListingPointerMutation::Unlink,
            relay_hint: None,
        }];
        assert!(linked_platforms(&platforms, &associations, "selected").is_empty());
        associations[0].action = ListingPointerMutation::Link;
        assert_eq!(
            linked_platforms(&platforms, &associations, "selected"),
            platforms
        );
        assert_eq!(platform_label("linux-x86_64"), "Linux X86 64");
    }

    #[test]
    fn typed_languages_accessibility_and_readiness_remain_recommendations() {
        let mut draft = StorePageDraft::new("page".into(), Vec::new());
        draft.content.basic.title = Some("Game".into());
        draft.content.languages = Some(vec![LanguageSupport {
            code: "pt-BR".into(),
            interface: true,
            audio: false,
            subtitles: true,
        }]);
        draft.content.accessibility.push(AccessibilityFeature {
            feature: "subtitles".into(),
            supported: true,
            notes: Some("Publisher provided".into()),
        });
        let associations = vec![AssociationRow {
            listing_coordinate: "listing".into(),
            event_id: "event".into(),
            reciprocal: true,
            action: ListingPointerMutation::Link,
            relay_hint: None,
        }];
        let status = readiness(&draft, &associations, &["linux-x86_64".into()], &[]);
        assert!(status.blockers.is_empty());
        assert!(!status
            .recommendations
            .iter()
            .any(|item| item.contains("language")));
        assert!(!status
            .recommendations
            .iter()
            .any(|item| item.contains("accessibility")));
        assert!(status
            .recommendations
            .iter()
            .any(|item| item.contains("requirements")));
    }

    #[test]
    fn diagnostic_mapping_preview_source_and_responsive_tab_state_are_stable() {
        assert_eq!(diagnostic_tab("media URL is invalid"), "media");
        assert_eq!(diagnostic_tab("unknown protocol issue"), "basic");
        assert_eq!(CANONICAL_PREVIEW_SOURCE, "canonical-validation");
        assert_eq!(adjacent_tab("basic", -1), "links");
        assert_eq!(adjacent_tab("links", 1), "basic");
    }

    fn media(id: &str, media_type: &str, url: &str) -> StorePageMediaItem {
        StorePageMediaItem {
            id: id.into(),
            media_type: media_type.into(),
            role: if media_type == "video" {
                "trailer"
            } else {
                "screenshot"
            }
            .into(),
            url: url.into(),
            sha256: None,
            mime_type: None,
            size: None,
            thumbnail_url: None,
            alt: None,
            caption: None,
            width: None,
            height: None,
        }
    }

    #[test]
    fn editor_url_checks_match_the_published_page_policy() {
        assert!(store_page_url_valid("https://arcadestr.example/support"));
        assert!(!store_page_url_valid("https://"));
        assert!(!store_page_url_valid("javascript:alert(1)"));
        assert!(!store_page_url_valid("not a url"));
        assert!(!store_page_url_valid(" https://example.com"));
        assert!(!store_page_url_valid("http://cdn.example/shot.png"));
        // Debug builds accept loopback Blossom servers, exactly like core.
        assert_eq!(
            store_page_url_valid("http://localhost:3000/abc.jpeg"),
            cfg!(debug_assertions)
        );
    }

    #[test]
    fn an_uploaded_blob_url_is_ready_not_invalid() {
        // Blossom URLs carry no image extension guarantee; the published page
        // accepts them, so the editor must not call them invalid.
        let blob = media("hero", "image", "https://blossom.example/0a1b2c.jpeg");
        assert_eq!(media_slot_state(&blob), MediaSlotState::Referenced);
        let extensionless = media("shot", "image", "https://blossom.example/0a1b2c");
        assert_eq!(media_slot_state(&extensionless), MediaSlotState::Referenced);

        let page_video = media("trailer", "video", "https://cdn.example/watch?v=1");
        assert_eq!(media_slot_state(&page_video), MediaSlotState::Invalid);
        let direct_video = media("trailer", "video", "https://cdn.example/trailer.webm");
        assert_eq!(media_slot_state(&direct_video), MediaSlotState::Referenced);
        assert_eq!(
            media_slot_state(&media("x", "image", "  ")),
            MediaSlotState::Empty
        );
    }

    #[test]
    fn readiness_blocks_links_and_media_the_page_would_drop() {
        let mut draft = StorePageDraft::new("page".into(), vec!["30402:a:b".into()]);
        draft.content.basic.title = Some("Title".into());
        draft.content.links.website = Some("https://example.com".into());
        draft.content.links.support = Some("not a url".into());
        draft.content.media = vec![
            media("ok", "image", "https://cdn.example/a.png"),
            media("empty", "image", ""),
        ];
        let rows = vec![AssociationRow {
            listing_coordinate: "30402:a:b".into(),
            event_id: "event".into(),
            reciprocal: true,
            action: ListingPointerMutation::Link,
            relay_hint: None,
        }];

        let state = readiness(&draft, &rows, &[], &[]);
        assert_eq!(
            state.blockers,
            vec![
                "The Support link is not a valid HTTPS address.".to_string(),
                "Media ‘empty’ has no URL yet.".to_string(),
            ]
        );
        assert_eq!(diagnostic_tab(&state.blockers[0]), "links");
        assert_eq!(diagnostic_tab(&state.blockers[1]), "media");

        // The backend's longer version of the same problem is not listed twice.
        let backend = vec![
            "The Support link is not a valid HTTPS address (for example https://example.com/page). Fix or clear it before publishing.".to_string(),
        ];
        assert_eq!(readiness(&draft, &rows, &[], &backend).blockers.len(), 2);
    }

    #[test]
    fn unticking_accessibility_does_not_leave_a_not_supported_entry() {
        let mut entries = Vec::new();
        set_accessibility_supported(&mut entries, "subtitles", true);
        set_accessibility_supported(&mut entries, "subtitles", false);
        assert!(entries.is_empty(), "nothing declared, nothing published");

        // An explained limitation is real information and is kept.
        set_accessibility_notes(&mut entries, "colorblind-modes", Some("Planned".into()));
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].supported);
        set_accessibility_notes(&mut entries, "colorblind-modes", None);
        assert!(entries.is_empty());

        set_accessibility_notes(&mut entries, "subtitles", Some("Configurable size".into()));
        set_accessibility_supported(&mut entries, "subtitles", true);
        set_accessibility_notes(&mut entries, "subtitles", None);
        assert_eq!(
            entries.len(),
            1,
            "a supported feature survives losing its notes"
        );
    }

    #[test]
    fn small_images_get_a_size_recommendation_and_unknown_sizes_do_not() {
        let mut hero = media("hero", "image", "https://cdn.example/hero.jpg");
        hero.role = "hero".into();
        assert_eq!(media_size_advice(&hero), None, "unknown size: no guess");
        hero.width = Some(460);
        hero.height = Some(215);
        assert_eq!(
            media_size_advice(&hero).as_deref(),
            Some("The hero image ‘hero’ is 460×215; use at least 1920×620 so it stays sharp.")
        );
        hero.width = Some(3840);
        hero.height = Some(1240);
        assert_eq!(media_size_advice(&hero), None);

        let mut capsule = media("capsule", "image", "https://cdn.example/capsule.jpg");
        capsule.role = "capsule".into();
        capsule.width = Some(460);
        capsule.height = Some(215);
        assert_eq!(media_size_advice(&capsule), None);
    }

    #[test]
    fn empty_requirements_explain_missing_platforms_separately_from_unlinked() {
        assert!(requirements_empty_message(&[]).contains("doesn't declare any platforms"));
        assert!(requirements_empty_message(&["linux".into()]).contains("Link"));
    }

    #[test]
    fn toolbar_formats_the_selection_instead_of_appending() {
        let text = "Intro line\nPower sources\nPropulsion";
        let start = text.find("Power").expect("word");
        let end = start + "Power".len();

        let (bold, s, e) = apply_markdown_format(text, start, end, MarkdownFormat::Bold);
        assert_eq!(bold, "Intro line\n**Power** sources\nPropulsion");
        assert_eq!(&bold[s..e], "Power");

        let (heading, _, _) = apply_markdown_format(text, start, end, MarkdownFormat::Heading);
        assert_eq!(heading, "Intro line\n## Power sources\nPropulsion");
        let (again, _, _) =
            apply_markdown_format(&heading, start + 3, end + 3, MarkdownFormat::Heading);
        assert_eq!(again, heading, "a heading is not prefixed twice");

        let (list, s, e) = apply_markdown_format(text, start, text.len(), MarkdownFormat::List);
        assert_eq!(list, "Intro line\n- Power sources\n- Propulsion");
        assert_eq!(&list[s..e], "Power sources\n- Propulsion");

        let (empty_bold, s, e) = apply_markdown_format("", 0, 0, MarkdownFormat::Bold);
        assert_eq!(empty_bold, "**bold text**");
        assert_eq!(&empty_bold[s..e], "bold text");
    }

    #[test]
    fn browser_selection_offsets_are_utf16_not_bytes() {
        let text = "Café 🤖 robots";
        let robots_utf16 = text.encode_utf16().count() - "robots".len();
        let byte = utf16_to_byte(text, robots_utf16);
        assert_eq!(&text[byte..], "robots");
        assert_eq!(byte_to_utf16(text, byte), robots_utf16);
        assert_eq!(utf16_to_byte(text, 10_000), text.len());
    }

    #[test]
    fn previewing_a_saved_draft_does_not_mark_it_unsaved() {
        let mut draft = StorePageDraft::new("page".into(), Vec::new());
        draft.content.basic.title = Some("Saved title".into());
        let rows = vec![AssociationRow {
            listing_coordinate: "30402:a:b".into(),
            event_id: "event".into(),
            reciprocal: true,
            action: ListingPointerMutation::Link,
            relay_hint: None,
        }];
        let saved = (draft.clone(), rows.clone());

        // Preview replaces the editor draft with its normalized form.
        let (previewed, _) = adapter_requests(draft, &rows).expect("valid draft");
        assert!(matches_saved_draft(&saved, &previewed, &rows));

        let mut edited = previewed;
        edited.content.basic.title = Some("Edited title".into());
        assert!(!matches_saved_draft(&saved, &edited, &rows));
    }

    #[test]
    fn backend_messages_route_to_the_tab_that_owns_the_field() {
        assert_eq!(
            diagnostic_tab(
                "The Support link is not a valid HTTPS address. Fix or clear it before publishing."
            ),
            "links"
        );
        assert_eq!(
            diagnostic_tab(
                "The media choice of section ‘intro’ refers to media that is not in the page."
            ),
            "sections"
        );
        assert_eq!(
            diagnostic_tab("Add requirements for linked platforms."),
            "requirements"
        );
        assert_eq!(
            diagnostic_tab("At least one listing association is required."),
            "basic"
        );
    }

    #[test]
    fn editor_ids_fill_first_available_gap_and_reject_duplicates() {
        assert_eq!(unique_editor_id("media", ["media-1", "media-3"]), "media-2");
        assert_eq!(
            unique_editor_id("section", std::iter::empty::<&str>()),
            "section-1"
        );

        let mut draft = StorePageDraft::new("page".into(), Vec::new());
        let media = |id: &str| StorePageMediaItem {
            id: id.into(),
            media_type: "image".into(),
            role: "screenshot".into(),
            url: "https://cdn.example/image.png".into(),
            sha256: None,
            mime_type: None,
            size: None,
            thumbnail_url: None,
            alt: None,
            caption: None,
            width: None,
            height: None,
        };
        draft.content.media = vec![media("media-1"), media("media-1")];
        assert!(validate_editor_ids(&draft).is_err());
    }

    #[test]
    fn markdown_destinations_are_rejected_by_typed_adapter() {
        assert!(description_contains_link(
            "Read [the guide](https://example.org)"
        ));
        assert!(description_contains_link(
            "![cover](https://example.org/a.png)"
        ));
        assert!(!description_contains_link("Use **bold** and headings."));

        let mut draft = StorePageDraft::new("page".into(), Vec::new());
        draft.content.description_markdown = "[link](https://example.org)".into();
        assert!(adapter_requests(draft, &[]).is_err());
    }

    #[test]
    fn valid_validation_diagnostics_and_relationship_diagnostics_are_warnings() {
        let mut draft = StorePageDraft::new("page".into(), Vec::new());
        draft.content.basic.title = Some("Game".into());
        let associations = vec![AssociationRow {
            listing_coordinate: "listing".into(),
            event_id: "event".into(),
            reciprocal: true,
            action: ListingPointerMutation::Link,
            relay_hint: None,
        }];
        let status = readiness(
            &draft,
            &associations,
            &[],
            &[
                "Warning: sanitized Markdown".into(),
                "Association: incomplete".into(),
            ],
        );
        assert!(status.blockers.is_empty());
        assert_eq!(status.warnings.len(), 2);
    }

    #[test]
    fn retry_after_partial_success_only_targets_incomplete_pointers() {
        let mutations = vec![
            StorePageListingMutation {
                listing_coordinate: "listing-a".into(),
                expected_event_id: "a".into(),
                action: ListingPointerMutation::Link,
                relay_hint: None,
                published_event_id: None,
            },
            StorePageListingMutation {
                listing_coordinate: "listing-b".into(),
                expected_event_id: "b".into(),
                action: ListingPointerMutation::Link,
                relay_hint: None,
                published_event_id: None,
            },
        ];
        let result = PublishStorePageResponse {
            store_page_coordinate: "page".into(),
            store_page: Some(EventPublishOutcome {
                event_id: "page-event".into(),
                success_count: 2,
                failure_count: 0,
                propagation_confirmed: true,
            }),
            listing_updates: vec![
                ListingPointerPublishOutcome {
                    listing_coordinate: "listing-a".into(),
                    action: ListingPointerMutation::Link,
                    replacement_event_id: Some("new-a".into()),
                    published: true,
                    propagation_confirmed: true,
                    error: None,
                },
                ListingPointerPublishOutcome {
                    listing_coordinate: "listing-b".into(),
                    action: ListingPointerMutation::Link,
                    replacement_event_id: None,
                    published: false,
                    propagation_confirmed: false,
                    error: Some("failed".into()),
                },
            ],
            complete: false,
            retryable: true,
            cache_error: None,
            retry_scope_complete: false,
        };

        let retry = retryable_mutations(&result, &mutations);
        assert_eq!(retry, vec![mutations[1].clone()]);
        assert_eq!(
            selected_replacement_event_id(&result, "listing-a").as_deref(),
            Some("new-a")
        );
        assert!(selected_replacement_event_id(&result, "listing-b").is_none());
    }

    #[test]
    fn preview_commerce_is_derived_only_from_listing_values() {
        assert_eq!(
            preview_commerce_label(19.99, "USD", &crate::models::AcquisitionPolicy::Gated),
            "19.99 USD · Gated"
        );
    }

    #[test]
    fn account_generation_rejects_late_editor_response() {
        assert!(!accepts_account_response(
            Some("npub-new"),
            "npub-old",
            Some(2),
            1
        ));
    }

    fn publication_response(
        page: Option<(usize, bool)>,
        pointers: &[(bool, bool)],
    ) -> PublishStorePageResponse {
        PublishStorePageResponse {
            store_page_coordinate: "page".into(),
            store_page: page.map(
                |(success_count, propagation_confirmed)| EventPublishOutcome {
                    event_id: "page-event".into(),
                    success_count,
                    failure_count: if success_count == 0 { 1 } else { 0 },
                    propagation_confirmed,
                },
            ),
            listing_updates: pointers
                .iter()
                .enumerate()
                .map(
                    |(index, (published, propagation_confirmed))| ListingPointerPublishOutcome {
                        listing_coordinate: format!("listing-{index}"),
                        action: ListingPointerMutation::Link,
                        replacement_event_id: published.then(|| format!("event-{index}")),
                        published: *published,
                        propagation_confirmed: *propagation_confirmed,
                        error: (!published).then(|| "failed".to_string()),
                    },
                )
                .collect(),
            complete: false,
            retryable: true,
            cache_error: None,
            retry_scope_complete: false,
        }
    }

    #[test]
    fn store_page_and_pointer_publication_never_collapse_into_one_state() {
        let both_done = publication_response(Some((2, true)), &[(true, true)]);
        let lifecycle = publication_lifecycle(false, Some(&both_done));
        assert_eq!(lifecycle.store_page, StageOutcome::Complete);
        assert_eq!(lifecycle.pointers, StageOutcome::Complete);
        assert_eq!(
            overall_publication_label(lifecycle),
            "Store Page and listing pointers published"
        );

        // Store Page accepted, pointer failed: never reported as published.
        let pointer_failed = publication_response(Some((2, true)), &[(false, false)]);
        let lifecycle = publication_lifecycle(false, Some(&pointer_failed));
        assert_eq!(lifecycle.store_page, StageOutcome::Complete);
        assert_eq!(lifecycle.pointers, StageOutcome::Failed);
        assert_eq!(
            overall_publication_label(lifecycle),
            "Store Page published; listing pointer update failed"
        );

        // Mixed pointer results stay partial rather than complete.
        let pointer_partial = publication_response(Some((2, true)), &[(true, true), (true, false)]);
        assert_eq!(
            pointer_stage(false, Some(&pointer_partial)),
            StageOutcome::Partial
        );

        // Store Page accepted by relays without propagation confirmation is partial.
        let page_partial = publication_response(Some((1, false)), &[]);
        assert_eq!(
            store_page_stage(false, Some(&page_partial)),
            StageOutcome::Partial
        );
        assert_eq!(
            pointer_stage(false, Some(&page_partial)),
            StageOutcome::NotAttempted
        );

        // Zero relay acceptances is a failure, not a partial success.
        let page_failed = publication_response(Some((0, false)), &[]);
        assert_eq!(
            store_page_stage(false, Some(&page_failed)),
            StageOutcome::Failed
        );
    }

    #[test]
    fn publication_stages_report_pending_while_busy_and_idle_before_any_attempt() {
        let idle = publication_lifecycle(false, None);
        assert_eq!(idle.store_page, StageOutcome::NotAttempted);
        assert_eq!(idle.pointers, StageOutcome::NotAttempted);
        assert_eq!(
            overall_publication_label(idle),
            "Not published from this editor"
        );

        let busy = publication_lifecycle(true, None);
        assert_eq!(busy.store_page, StageOutcome::Pending);
        assert_eq!(overall_publication_label(busy), "Publishing");
    }

    #[test]
    fn in_memory_editor_state_is_never_labelled_saved() {
        assert_eq!(draft_persistence_label(true), "Unsaved in-memory changes");
        assert_eq!(draft_persistence_label(false), "No in-memory changes");
        for dirty in [true, false] {
            assert!(!draft_persistence_label(dirty)
                .to_ascii_lowercase()
                .contains("saved revision"));
        }
        assert!(revision_label(None).contains("No published Store Page revision"));
        assert!(revision_label(Some("abc")).contains("abc"));

        // The source must not reintroduce a bare "Saved" state label.
        let source = include_str!("store_page_publish.rs");
        assert!(!source.contains(concat!("{ \"Saved", "\" }")));
        assert!(!source.contains(concat!("\"Saved ", "revision\"")));
    }

    #[test]
    fn tab_state_follows_authoritative_readiness_output() {
        let blockers = vec!["media: unsupported URL".to_string()];
        let warnings = vec!["Association: listing needs review".to_string()];
        assert_eq!(
            editor_tab_state("media", &blockers, &warnings),
            EditorTabState::Blocked
        );
        assert_eq!(
            editor_tab_state("basic", &[], &warnings),
            EditorTabState::Warned
        );
        assert_eq!(
            editor_tab_state("links", &blockers, &warnings),
            EditorTabState::Neutral
        );
    }

    #[test]
    fn blockers_warnings_and_recommendations_stay_separate() {
        let draft = StorePageDraft::new(String::new(), Vec::new());
        let state = readiness(&draft, &[], &[], &[]);
        // Missing optional media is advisory, never a blocker.
        assert!(state
            .recommendations
            .iter()
            .any(|item| item.contains("hero")));
        assert!(!state.blockers.iter().any(|item| item.contains("hero")));
        // A missing association blocks publication.
        assert!(state
            .blockers
            .iter()
            .any(|item| item.contains("listing association")));
        assert!(state
            .recommendations
            .iter()
            .all(|item| !state.blockers.contains(item)));
    }

    #[test]
    fn media_slots_never_describe_a_local_reference_as_published() {
        assert_eq!(
            media_slot_state(&media("a", "image", "")),
            MediaSlotState::Empty
        );
        assert_eq!(
            media_slot_state(&media("a", "image", "http://insecure.example/a.png")),
            MediaSlotState::Invalid
        );
        for state in [
            MediaSlotState::Empty,
            MediaSlotState::Invalid,
            MediaSlotState::Referenced,
        ] {
            assert!(!state.label().to_ascii_lowercase().contains("published to"));
        }
        assert!(MediaSlotState::Referenced
            .label()
            .contains("after you publish"));
    }

    #[test]
    fn first_blocker_routes_to_the_owning_tab_with_a_focus_fallback() {
        let blockers = vec![
            "media: unsupported URL".to_string(),
            "Title is required.".to_string(),
        ];
        let target = first_blocker_target(&blockers).expect("a blocker target");
        assert_eq!(target.tab, "media");
        assert_eq!(target.message, "media: unsupported URL");
        // Media has no stable in-panel target, so focus falls back to its tab.
        assert_eq!(target.element_id, None);

        // Basic Info exposes a stable panel id and is used directly.
        let basic =
            first_blocker_target(&["Title is required.".to_string()]).expect("a blocker target");
        assert_eq!(basic.tab, "basic");
        assert_eq!(basic.element_id.as_deref(), Some("store-editor-basic"));

        // No blockers means no navigation action at all.
        assert_eq!(first_blocker_target(&[]), None);
    }

    #[test]
    fn first_blocker_navigation_does_not_resolve_the_blocker() {
        let blockers = vec!["Title is required.".to_string()];
        let before = first_blocker_target(&blockers);
        // Selecting the target is presentation only; the same blocker remains.
        let after = first_blocker_target(&blockers);
        assert_eq!(before, after);
        assert!(after.is_some());
    }

    #[test]
    fn retry_targets_only_incomplete_pointer_work_and_keeps_published_identifiers() {
        let mutations = vec![
            StorePageListingMutation {
                listing_coordinate: "listing-0".into(),
                expected_event_id: "a".into(),
                action: ListingPointerMutation::Link,
                relay_hint: None,
                published_event_id: None,
            },
            StorePageListingMutation {
                listing_coordinate: "listing-1".into(),
                expected_event_id: "b".into(),
                action: ListingPointerMutation::Link,
                relay_hint: None,
                published_event_id: None,
            },
        ];
        // listing-0 published but unconfirmed, listing-1 not published at all.
        let response = publication_response(Some((2, true)), &[(true, false), (false, false)]);
        let retry = retryable_mutations(&response, &mutations);
        assert_eq!(retry.len(), 2);
        assert_eq!(retry[0].published_event_id.as_deref(), Some("event-0"));
        assert_eq!(retry[1].published_event_id, None);
    }
}
