use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use arcadestr_core::adp_protocol::EXPERIMENTAL_STORE_PAGE_KIND;
use arcadestr_core::nip46::AppSignerState;
use arcadestr_core::signers::NostrSigner;
use arcadestr_core::store_page::{
    build_listing_store_page_replacement, build_store_page_event_builder, clone_store_page_draft,
    listing_coordinate, parse_store_page_event, parse_store_page_pointers,
    resolve_store_page_events, store_page_coordinate, validate_listing_revision,
    validate_store_page_association, validate_store_page_draft, validate_store_page_revision,
    ParsedStorePage, StorePageDraft, StorePagePointerAction, StorePageValidationDiagnostic,
};
use arcadestr_core::store_page_discovery::{
    preview_store_page_detail, StorePageBatchEnrichment, StorePageBatchService,
    StorePageDetailEnrichment, StorePageDetailPresentation, StorePageListingRef,
};
use arcadestr_core::store_page_repository::StorePageRepository;
use nostr::nips::nip19::FromBech32;
use nostr::{Alphabet, Event, Filter, Kind, PublicKey, SingleLetterTag};
use serde::{Deserialize, Serialize};

use crate::adp_commands::{
    ensure_publish_account_current, resolve_active_signer, verify_expected_publisher,
};
use crate::AppState;

#[derive(Debug, Deserialize)]
pub struct StorePageEnrichmentRequest {
    pub generation: u64,
    pub listings: Vec<StorePageListingRef>,
    #[serde(default)]
    pub cache_only: bool,
}

#[derive(Debug, Deserialize)]
pub struct StorePageDetailRequest {
    pub generation: u64,
    pub listing: StorePageListingRef,
    #[serde(default)]
    pub cache_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorePageListingRevision {
    pub listing_coordinate: String,
    pub event_id: String,
    pub reciprocal: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LoadPublisherStorePageRequest {
    pub expected_publisher_npub: String,
    pub listing: StorePageListingRef,
    #[serde(default)]
    pub presentation_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublisherStorePageEditorState {
    pub draft: StorePageDraft,
    pub baseline_draft: StorePageDraft,
    pub listings: Vec<StorePageListingRevision>,
    pub diagnostics: Vec<String>,
    /// Set when no Store Page existed and the draft was started from the
    /// listing's own title, description, tags and images.
    pub started_from_listing: Option<StartedFromListing>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StartedFromListing {
    pub media_added: usize,
    /// Listing images the published page would reject, left out of the draft.
    pub skipped_images: Vec<String>,
}

/// The listing fields a new Store Page starts from, read from the signed event.
fn listing_presentation_fields(listing: &Event) -> (String, Vec<String>, Vec<String>) {
    let mut title = String::new();
    let mut tags = Vec::new();
    let mut images = Vec::new();
    for tag in listing.tags.iter() {
        match tag.as_slice() {
            [name, value, ..] if name == "title" && title.is_empty() => title = value.clone(),
            [name, value, ..] if name == "t" => tags.push(value.clone()),
            [name, value, ..] if name == "image" => images.push(value.clone()),
            _ => {}
        }
    }
    (title, tags, images)
}

/// A new Store Page draft started from the signed listing, so the publisher
/// does not retype what the listing already says.
fn draft_started_from_listing(
    presentation_id: String,
    listing_coordinate: String,
    listing: &Event,
) -> (StorePageDraft, StartedFromListing) {
    let (title, tags, images) = listing_presentation_fields(listing);
    let (draft, report) = arcadestr_core::store_page_seed::draft_from_listing(
        presentation_id,
        listing_coordinate,
        arcadestr_core::store_page_seed::ListingPresentation {
            title: &title,
            description: &listing.content,
            tags: &tags,
            images: &images,
        },
    );
    let skipped_images = report
        .invalid
        .into_iter()
        .chain(report.over_limit)
        .collect();
    (
        draft,
        StartedFromListing {
            media_added: report.added,
            skipped_images,
        },
    )
}

#[derive(Debug, Clone, Deserialize)]
pub struct ValidateStorePageDraftRequest {
    pub expected_publisher_npub: String,
    pub draft: StorePageDraft,
    pub preview_listing: StorePageListingRevision,
    pub listing_mutations: Vec<StorePageListingMutation>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidateStorePageDraftResponse {
    pub valid: bool,
    pub diagnostics: Vec<StorePageValidationDiagnostic>,
    pub preview: Option<StorePageDetailPresentation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListingPointerMutation {
    Link,
    Unlink,
    Review,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorePageListingMutation {
    pub listing_coordinate: String,
    pub expected_event_id: String,
    pub action: ListingPointerMutation,
    pub relay_hint: Option<String>,
    #[serde(default)]
    pub published_event_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishStorePageRequest {
    #[serde(default)]
    pub operation_id: Option<String>,
    pub expected_publisher_npub: String,
    pub draft: StorePageDraft,
    pub listing_mutations: Vec<StorePageListingMutation>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CloneStorePageRequest {
    pub source: StorePageDraft,
    pub presentation_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryStorePagePointersRequest {
    pub expected_publisher_npub: String,
    pub store_page_coordinate: String,
    pub store_page_event_id: String,
    pub listing_mutations: Vec<StorePageListingMutation>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventPublishOutcome {
    pub event_id: String,
    pub success_count: usize,
    pub failure_count: usize,
    pub propagation_confirmed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListingPointerPublishOutcome {
    pub listing_coordinate: String,
    pub action: ListingPointerMutation,
    pub replacement_event_id: Option<String>,
    pub published: bool,
    pub propagation_confirmed: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublishStorePageResponse {
    pub store_page_coordinate: String,
    pub store_page: Option<EventPublishOutcome>,
    pub listing_updates: Vec<ListingPointerPublishOutcome>,
    pub complete: bool,
    pub retryable: bool,
    pub cache_error: Option<String>,
    pub retry_scope_complete: bool,
}

#[tauri::command]
pub async fn enrich_store_pages(
    state: tauri::State<'_, AppState>,
    request: StorePageEnrichmentRequest,
) -> Result<StorePageBatchEnrichment, String> {
    let relay_manager = {
        let nostr = state.nostr.lock().await;
        nostr.relay_manager()
    };
    let repository = StorePageRepository::new(state.database.pool().clone());
    StorePageBatchService::new(&relay_manager, &repository)
        .enrich(request.generation, &request.listings, request.cache_only)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn enrich_store_page_detail(
    state: tauri::State<'_, AppState>,
    request: StorePageDetailRequest,
) -> Result<StorePageDetailEnrichment, String> {
    let relay_manager = {
        let nostr = state.nostr.lock().await;
        nostr.relay_manager()
    };
    let repository = StorePageRepository::new(state.database.pool().clone());
    StorePageBatchService::new(&relay_manager, &repository)
        .enrich_detail(request.generation, &request.listing, request.cache_only)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn load_publisher_store_page_editor(
    state: tauri::State<'_, AppState>,
    request: LoadPublisherStorePageRequest,
) -> Result<PublisherStorePageEditorState, String> {
    let publisher = PublicKey::from_bech32(&request.expected_publisher_npub)
        .map_err(|error| format!("invalid publisher npub: {error}"))?;
    let relay_manager = relay_manager(&state).await;
    let repository = StorePageRepository::new(state.database.pool().clone());
    let listing = fetch_current_listing(
        &relay_manager,
        &repository,
        &request.listing.listing_coordinate,
    )
    .await?;
    if listing.pubkey != publisher {
        return Err("the selected listing is not owned by the active publisher".to_string());
    }
    validate_listing_revision(
        &request.listing.listing_coordinate,
        &request.listing.listing_event_id,
        &listing.id.to_hex(),
    )
    .map_err(|error| error.to_string())?;

    let pointer_report = parse_store_page_pointers(&listing).map_err(|error| error.to_string())?;
    let mut diagnostics = pointer_report
        .diagnostics
        .iter()
        .map(|diagnostic| format!("{diagnostic:?}"))
        .collect::<Vec<_>>();
    let mut listings = vec![StorePageListingRevision {
        listing_coordinate: request.listing.listing_coordinate.clone(),
        event_id: listing.id.to_hex(),
        reciprocal: true,
    }];

    let mut started_from_listing = None;
    let requested_existing = request.presentation_id.clone();
    let target_presentation_id = requested_existing.clone().or_else(|| {
        pointer_report
            .active
            .as_ref()
            .map(|pointer| pointer.presentation_id.clone())
    });
    let (draft, baseline_draft) = if let Some(presentation_id) = target_presentation_id {
        let page =
            fetch_current_store_page(&relay_manager, &repository, publisher, &presentation_id)
                .await?
                .ok_or_else(|| "the requested Store Page could not be loaded".to_string())?;
        if requested_existing.is_none() {
            if let Err(error) = validate_store_page_association(&listing, &page) {
                diagnostics.push(format!("Reciprocal association is incomplete: {error}"));
            }
        }
        for coordinate in &page.listing_coordinates {
            if coordinate == &request.listing.listing_coordinate {
                continue;
            }
            let associated = fetch_current_listing(&relay_manager, &repository, coordinate).await?;
            if associated.pubkey != publisher {
                return Err(format!(
                    "associated listing is not owned by the publisher: {coordinate}"
                ));
            }
            let reciprocal = parse_store_page_pointers(&associated)
                .ok()
                .and_then(|report| report.active)
                .is_some_and(|associated_pointer| {
                    associated_pointer.coordinate
                        == store_page_coordinate(publisher, &page.presentation_id)
                });
            if !reciprocal {
                diagnostics.push(format!(
                    "Listing is no longer reciprocally linked and requires an explicit relink or removal decision: {coordinate}"
                ));
            }
            listings.push(StorePageListingRevision {
                listing_coordinate: coordinate.clone(),
                event_id: associated.id.to_hex(),
                reciprocal,
            });
        }
        let baseline_draft = StorePageDraft {
            presentation_id: page.presentation_id.clone(),
            listing_coordinates: page.listing_coordinates.clone(),
            content: page.content.clone(),
            compact_tags: page.compact_tags.clone(),
            loaded_event_id: Some(page.event.id.to_hex()),
        };
        let draft = StorePageDraft {
            presentation_id: page.presentation_id,
            listing_coordinates: listings
                .iter()
                .map(|listing| listing.listing_coordinate.clone())
                .collect(),
            content: page.content,
            compact_tags: page.compact_tags,
            loaded_event_id: Some(page.event.id.to_hex()),
        };
        (draft, baseline_draft)
    } else {
        let presentation_id = request
            .listing
            .listing_coordinate
            .splitn(3, ':')
            .nth(2)
            .unwrap_or("store-page")
            .to_string();
        let (draft, report) = draft_started_from_listing(
            presentation_id,
            request.listing.listing_coordinate,
            &listing,
        );
        started_from_listing = Some(report);
        // The starting draft is reproducible from the listing, so it is also the
        // baseline: leaving without edits loses nothing and needs no prompt.
        (draft.clone(), draft)
    };

    Ok(PublisherStorePageEditorState {
        draft,
        baseline_draft,
        listings,
        diagnostics,
        started_from_listing,
    })
}

#[tauri::command]
pub async fn validate_store_page_draft_command(
    state: tauri::State<'_, AppState>,
    request: ValidateStorePageDraftRequest,
) -> Result<ValidateStorePageDraftResponse, String> {
    let publisher = PublicKey::from_bech32(&request.expected_publisher_npub)
        .map_err(|error| format!("invalid publisher npub: {error}"))?;
    let params = request.draft.build_params(publisher);
    let validated = match validate_store_page_draft(&params) {
        Ok(validated) => validated,
        Err(error) => {
            return Ok(ValidateStorePageDraftResponse {
                valid: false,
                diagnostics: vec![StorePageValidationDiagnostic::from_error(&error)],
                preview: None,
            });
        }
    };
    let omitted_input = authoring_blockers(&validated.diagnostics);
    if !omitted_input.is_empty() {
        return Ok(ValidateStorePageDraftResponse {
            valid: false,
            diagnostics: omitted_input,
            preview: None,
        });
    }
    let policy_diagnostics = validated
        .diagnostics
        .iter()
        .map(|diagnostic| StorePageValidationDiagnostic {
            code: "sanitization_adjustment".to_string(),
            message: diagnostic.describe(),
        })
        .collect::<Vec<_>>();
    let relay_manager = relay_manager(&state).await;
    let repository = StorePageRepository::new(state.database.pool().clone());
    if let Err(message) = validate_association_mutations(&request.draft, &request.listing_mutations)
    {
        return Ok(ValidateStorePageDraftResponse {
            valid: false,
            diagnostics: vec![StorePageValidationDiagnostic {
                code: "invalid_associations".to_string(),
                message,
            }],
            preview: None,
        });
    }
    for mutation in &request.listing_mutations {
        let current =
            fetch_current_listing(&relay_manager, &repository, &mutation.listing_coordinate)
                .await?;
        if current.pubkey != publisher {
            return Ok(ValidateStorePageDraftResponse {
                valid: false,
                diagnostics: vec![StorePageValidationDiagnostic {
                    code: "wrong_listing_publisher".to_string(),
                    message: format!(
                        "Listing is not owned by the active publisher: {}",
                        mutation.listing_coordinate
                    ),
                }],
                preview: None,
            });
        }
        if let Err(error) = validate_listing_revision(
            &mutation.listing_coordinate,
            &mutation.expected_event_id,
            &current.id.to_hex(),
        ) {
            return Ok(ValidateStorePageDraftResponse {
                valid: false,
                diagnostics: vec![StorePageValidationDiagnostic {
                    code: "stale_listing".to_string(),
                    message: error.to_string(),
                }],
                preview: None,
            });
        }
    }
    let listing = fetch_current_listing(
        &relay_manager,
        &repository,
        &request.preview_listing.listing_coordinate,
    )
    .await?;
    if listing.pubkey != publisher {
        return Err("the preview listing is not owned by the active publisher".to_string());
    }
    validate_listing_revision(
        &request.preview_listing.listing_coordinate,
        &request.preview_listing.event_id,
        &listing.id.to_hex(),
    )
    .map_err(|error| error.to_string())?;
    match preview_store_page_detail(&params, &listing) {
        Ok(preview) => Ok(ValidateStorePageDraftResponse {
            valid: true,
            diagnostics: policy_diagnostics,
            preview: Some(preview),
        }),
        Err(error) => Ok(ValidateStorePageDraftResponse {
            valid: false,
            diagnostics: vec![StorePageValidationDiagnostic {
                code: "preview".to_string(),
                message: error.to_string(),
            }],
            preview: None,
        }),
    }
}

#[tauri::command]
pub async fn clone_store_page(request: CloneStorePageRequest) -> Result<StorePageDraft, String> {
    if request.presentation_id.trim().is_empty() {
        return Err("a new presentation ID is required".to_string());
    }
    Ok(clone_store_page_draft(
        &request.source,
        request.presentation_id,
    ))
}

#[tauri::command]
pub async fn publish_store_page(
    state: tauri::State<'_, AppState>,
    signer_state: tauri::State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
    request: PublishStorePageRequest,
) -> Result<PublishStorePageResponse, String> {
    publish_store_page_recoverable(state, signer_state, request, false).await
}

pub(crate) async fn publish_store_page_recoverable(
    state: tauri::State<'_, AppState>,
    signer_state: tauri::State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
    mut request: PublishStorePageRequest,
    resume: bool,
) -> Result<PublishStorePageResponse, String> {
    use arcadestr_core::publisher_recovery::{repository::PublisherRepository, PublisherOperation};
    let (publisher, session) =
        crate::publisher_commands::account(&state, &request.expected_publisher_npub).await?;
    let repo = PublisherRepository::new(state.database.pool().clone());
    let id = request
        .operation_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    uuid::Uuid::parse_str(&id).map_err(|_| "Invalid Store Page operation ID")?;
    request.operation_id = Some(id.clone());
    let journal = crate::publisher_commands::PublisherJournal {
        repo: repo.clone(),
        publisher: publisher.clone(),
        operation_id: id.clone(),
        allow_uncertain: false,
    };
    let coordinate = store_page_coordinate(
        PublicKey::from_hex(&publisher).map_err(|_| "Invalid publisher")?,
        &request.draft.presentation_id,
    );
    if !resume {
        repo.begin(
            &publisher,
            &PublisherOperation {
                operation_id: id.clone(),
                kind: "store_page".into(),
                coordinate,
                intent: serde_json::to_value(&request).map_err(|_| "Invalid Store Page intent")?,
                artifact_hash: None,
                state: "incomplete".into(),
                result: None,
            },
        )
        .await?;
    } else {
        let manager = relay_manager(&state).await;
        let pages = StorePageRepository::new(state.database.pool().clone());
        let retained = repo.steps(&publisher, &id).await?;
        for step in retained
            .into_iter()
            .filter(|step| step.kind == "signed_event")
        {
            let event: Event = serde_json::from_value(step.intent)
                .map_err(|_| "Invalid retained publisher event")?;
            event
                .verify()
                .map_err(|_| "Retained signature is invalid")?;
            if event.kind.as_u16() == EXPERIMENTAL_STORE_PAGE_KIND {
                let current = fetch_current_store_page(
                    &manager,
                    &pages,
                    event.pubkey,
                    &request.draft.presentation_id,
                )
                .await?;
                if current
                    .as_ref()
                    .is_some_and(|page| page.event.id == event.id)
                {
                    request.draft.loaded_event_id = Some(event.id.to_hex());
                }
            } else if event.kind.as_u16() == 30402 {
                let coordinate =
                    listing_coordinate(&event).map_err(|_| "Invalid retained pointer")?;
                let current = fetch_current_listing(&manager, &pages, &coordinate).await?;
                if current.id == event.id {
                    if let Some(mutation) = request
                        .listing_mutations
                        .iter_mut()
                        .find(|mutation| mutation.listing_coordinate == coordinate)
                    {
                        mutation.expected_event_id = event.id.to_hex();
                        mutation.published_event_id = Some(event.id.to_hex());
                    }
                }
            }
        }
    }
    session.ensure_current()?;
    let result = crate::publisher_commands::JOURNAL
        .scope(
            journal,
            publish_store_page_inner(state, signer_state, request),
        )
        .await?;
    if result.complete {
        repo.complete(
            &publisher,
            &id,
            &serde_json::to_value(&result).map_err(|_| "Invalid publication result")?,
        )
        .await?;
    }
    session.ensure_current()?;
    Ok(result)
}

async fn publish_store_page_inner(
    state: tauri::State<'_, AppState>,
    signer_state: tauri::State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
    request: PublishStorePageRequest,
) -> Result<PublishStorePageResponse, String> {
    let session = state.settlement_recovery.session_fence()?;
    let auth = { state.auth.lock().await.clone() };
    let signer = Arc::new(crate::adp_commands::PublicationSigner {
        signer: resolve_active_signer(signer_state.inner(), &auth).await?,
        session: session.clone(),
    });
    let publisher = signer
        .get_public_key()
        .await
        .map_err(|error| error.to_string())?;
    verify_expected_publisher(&request.expected_publisher_npub, publisher)?;
    let _coordinate_lease = state.settlement_recovery.claim(
        &publisher.to_hex(),
        &format!(
            "publish:{}",
            store_page_coordinate(publisher, &request.draft.presentation_id)
        ),
    )?;
    validate_publish_request(publisher, &request)?;
    let relay_manager = relay_manager(&state).await;
    let repository = StorePageRepository::new(state.database.pool().clone());
    preflight_publish(&relay_manager, &repository, publisher, &request).await?;

    let current_page = fetch_current_store_page(
        &relay_manager,
        &repository,
        publisher,
        &request.draft.presentation_id,
    )
    .await?;
    validate_store_page_revision(
        request.draft.loaded_event_id.as_deref(),
        current_page
            .as_ref()
            .map(|page| page.event.id.to_hex())
            .as_deref(),
    )
    .map_err(|error| error.to_string())?;
    for mutation in &request.listing_mutations {
        let current =
            fetch_current_listing(&relay_manager, &repository, &mutation.listing_coordinate)
                .await?;
        if current.pubkey != publisher {
            return Err(format!(
                "listing is not owned by the active publisher: {}",
                mutation.listing_coordinate
            ));
        }
        validate_listing_revision(
            &mutation.listing_coordinate,
            &mutation.expected_event_id,
            &current.id.to_hex(),
        )
        .map_err(|error| error.to_string())?;
    }
    ensure_publish_account_current(&state, signer_state.inner(), publisher, &session).await?;

    let StorePageEventOutcome {
        signed: signed_page,
        parsed: parsed_page,
        success_count,
        failure_count,
        confirmed: page_confirmed,
        cache_error,
    } = publish_store_page_event(
        &relay_manager,
        &repository,
        signer.as_ref(),
        publisher,
        &request.draft,
        current_page.as_ref(),
        &session,
    )
    .await?;

    let listing_updates = publish_pointer_updates(
        &state,
        signer_state.inner(),
        &relay_manager,
        &repository,
        signer.as_ref(),
        publisher,
        &parsed_page,
        &request.listing_mutations,
    )
    .await;
    let complete = page_confirmed
        && cache_error.is_none()
        && listing_updates
            .iter()
            .all(|outcome| outcome.published && outcome.propagation_confirmed);
    let retryable = !complete;
    session.ensure_current()?;
    Ok(PublishStorePageResponse {
        store_page_coordinate: store_page_coordinate(publisher, &request.draft.presentation_id),
        store_page: Some(EventPublishOutcome {
            event_id: signed_page.id.to_hex(),
            success_count,
            failure_count,
            propagation_confirmed: page_confirmed,
        }),
        listing_updates,
        complete,
        retryable,
        cache_error,
        retry_scope_complete: false,
    })
}

/// Result of signing and publishing one Store Page event.
pub(crate) struct StorePageEventOutcome {
    pub signed: Event,
    pub parsed: ParsedStorePage,
    pub success_count: usize,
    pub failure_count: usize,
    pub confirmed: bool,
    pub cache_error: Option<String>,
}

/// Sign and publish `draft` as the next revision of its Store Page.
///
/// Shared by the standalone Store Page publication and the combined game
/// publication. Under a publisher journal the signature is retained before it
/// leaves the device, and a retained signature's timestamp is reused so a
/// recovered operation republishes the same revision instead of a new one.
/// `current_page` is the revision the caller validated the draft against; a
/// concurrent replacement detected after signing aborts without publishing.
pub(crate) async fn publish_store_page_event(
    relay_manager: &arcadestr_core::relay_manager::RelayManager,
    repository: &StorePageRepository,
    signer: &dyn NostrSigner,
    publisher: PublicKey,
    draft: &StorePageDraft,
    current_page: Option<&ParsedStorePage>,
    session: &arcadestr_core::settlement_recovery::SessionFence,
) -> Result<StorePageEventOutcome, String> {
    let retained_timestamp = if let Some(journal) = crate::publisher_commands::journal() {
        journal
            .step(&format!("signed:30407:{}", draft.presentation_id))
            .await?
            .map(|step| serde_json::from_value::<Event>(step.intent))
            .transpose()
            .map_err(|_| "Invalid retained Store Page")?
            .map(|event| event.created_at)
    } else {
        None
    };
    let signed_page = signer
        .sign_event(
            build_store_page_event_builder(&draft.build_params(publisher))
                .map_err(|error| error.to_string())?
                .custom_created_at(match (retained_timestamp, current_page) {
                    (Some(timestamp), _) => timestamp,
                    (None, Some(page)) => {
                        arcadestr_core::marketplace::listing_replacement_timestamp(
                            &page.event,
                            nostr::Timestamp::now(),
                        )?
                    }
                    (None, None) => nostr::Timestamp::now(),
                })
                .build(publisher),
        )
        .await
        .map_err(|error| error.to_string())?;
    let parsed = parse_store_page_event(&signed_page).map_err(|error| error.to_string())?;
    let latest_page =
        fetch_current_store_page(relay_manager, repository, publisher, &draft.presentation_id)
            .await?;
    validate_store_page_revision(
        current_page.map(|page| page.event.id.to_hex()).as_deref(),
        latest_page
            .as_ref()
            .map(|page| page.event.id.to_hex())
            .as_deref(),
    )
    .map_err(|error| error.to_string())?;
    session.ensure_current()?;
    let (success_count, failure_count) = if latest_page
        .as_ref()
        .is_some_and(|page| page.event.id == signed_page.id)
    {
        if let Some(journal) = crate::publisher_commands::before_publish(&signed_page).await? {
            journal
                .ack(
                    &format!("relay:{}", signed_page.id),
                    serde_json::json!({"accepted":true}),
                )
                .await?;
        }
        (0, 0)
    } else {
        let journal = crate::publisher_commands::before_publish(&signed_page).await?;
        session.ensure_current()?;
        let send = relay_manager
            .send_event(&signed_page)
            .await
            .map_err(|error| error.to_string())?;
        if send.success_count == 0 {
            return Err("no relay accepted the Store Page event".to_string());
        }
        if let Some(journal) = journal {
            journal
                .ack(
                    &format!("relay:{}", signed_page.id),
                    serde_json::json!({"accepted":true}),
                )
                .await?;
        }
        (send.success_count, send.failure_count)
    };
    let confirmed = confirm_exact_event(
        relay_manager,
        store_page_filter(publisher, &draft.presentation_id),
        &signed_page.id.to_hex(),
    )
    .await;
    let cache_error = if confirmed {
        repository
            .upsert_valid(&parsed)
            .await
            .err()
            .map(|error| error.to_string())
    } else {
        None
    };
    Ok(StorePageEventOutcome {
        signed: signed_page,
        parsed,
        success_count,
        failure_count,
        confirmed,
        cache_error,
    })
}

/// Validate a Store Page draft that is published together with its listing.
///
/// The page must be associated with `listing_coordinate`; `draft` is returned
/// with that association added when missing and its compact tags synced. Any
/// draft input the published page would drop is rejected, exactly like the
/// standalone publication.
pub(crate) fn prepare_bundled_store_page(
    publisher: PublicKey,
    listing_coordinate: &str,
    mut draft: StorePageDraft,
) -> Result<StorePageDraft, String> {
    if !draft
        .listing_coordinates
        .iter()
        .any(|coordinate| coordinate == listing_coordinate)
    {
        draft
            .listing_coordinates
            .push(listing_coordinate.to_string());
    }
    draft.sync_compact_tags();
    let validated = validate_store_page_draft(&draft.build_params(publisher))
        .map_err(|error| format!("Store Page: {error}"))?;
    if let Some(blocker) = authoring_blockers(&validated.diagnostics)
        .into_iter()
        .next()
    {
        return Err(format!("Store Page: {}", blocker.message));
    }
    Ok(draft)
}

/// The combined game publication edits Store Page content only. A new page is
/// associated with exactly the listing being published; an existing page keeps
/// its current associations (plus this listing). Changing which listings share
/// a page stays an explicit action in the Store Page association tools.
fn bundled_associations_unchanged(
    draft_coordinates: &[String],
    current_coordinates: Option<&[String]>,
    listing_coordinate: &str,
) -> Result<(), String> {
    let expected = current_coordinates
        .unwrap_or_default()
        .iter()
        .map(String::as_str)
        .chain(std::iter::once(listing_coordinate))
        .collect::<HashSet<_>>();
    let requested = draft_coordinates
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    if requested == expected {
        Ok(())
    } else {
        Err("Store Page: listing associations changed. Use the Store Page association tools to link or unlink other listings.".to_string())
    }
}

/// The Store Page this publish already signed, when it is being resumed.
async fn retained_store_page_id(presentation_id: &str) -> Result<Option<String>, String> {
    let Some(journal) = crate::publisher_commands::journal() else {
        return Ok(None);
    };
    let Some(step) = journal
        .step(&format!("signed:30407:{presentation_id}"))
        .await?
    else {
        return Ok(None);
    };
    let event: Event =
        serde_json::from_value(step.intent).map_err(|_| "Invalid retained Store Page")?;
    event
        .verify()
        .map_err(|_| "Retained Store Page signature is invalid")?;
    Ok(Some(event.id.to_hex()))
}

/// The revision a bundled Store Page is published over. A page the editor
/// loaded is that revision. A new page normally expects none, except when a
/// resumed publish already published it: then the current revision is this
/// publish's own page, exactly as the standalone publication's resume treats
/// it. Any other current page still makes a new page a conflict.
fn expected_bundled_revision(
    loaded: Option<&str>,
    retained: Option<&str>,
    current: Option<&str>,
) -> Option<String> {
    match loaded {
        Some(loaded) => Some(loaded.to_owned()),
        None => retained
            .filter(|retained| Some(*retained) == current)
            .map(str::to_owned),
    }
}

/// Publish a bundled Store Page before its listing and return the reciprocal
/// pointer tag the listing must carry.
pub(crate) async fn publish_bundled_store_page(
    state: &tauri::State<'_, AppState>,
    signer: &dyn NostrSigner,
    publisher: PublicKey,
    listing_coordinate: &str,
    draft: &StorePageDraft,
    session: &arcadestr_core::settlement_recovery::SessionFence,
) -> Result<(StorePageEventOutcome, Vec<String>), String> {
    let relay_manager = relay_manager(state).await;
    let repository = StorePageRepository::new(state.database.pool().clone());
    let current_page = fetch_current_store_page(
        &relay_manager,
        &repository,
        publisher,
        &draft.presentation_id,
    )
    .await?;
    let current_id = current_page.as_ref().map(|page| page.event.id.to_hex());
    let retained_id = retained_store_page_id(&draft.presentation_id).await?;
    validate_store_page_revision(
        expected_bundled_revision(
            draft.loaded_event_id.as_deref(),
            retained_id.as_deref(),
            current_id.as_deref(),
        )
        .as_deref(),
        current_id.as_deref(),
    )
    .map_err(|error| format!("Store Page: {error}"))?;
    bundled_associations_unchanged(
        &draft.listing_coordinates,
        current_page
            .as_ref()
            .map(|page| page.listing_coordinates.as_slice()),
        listing_coordinate,
    )?;
    let outcome = publish_store_page_event(
        &relay_manager,
        &repository,
        signer,
        publisher,
        draft,
        current_page.as_ref(),
        session,
    )
    .await?;
    let pointer = vec![
        "store_page".to_string(),
        store_page_coordinate(publisher, &draft.presentation_id),
    ];
    Ok((outcome, pointer))
}

#[tauri::command]
pub async fn retry_store_page_pointer_sync(
    state: tauri::State<'_, AppState>,
    signer_state: tauri::State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
    request: RetryStorePagePointersRequest,
) -> Result<PublishStorePageResponse, String> {
    retry_store_page_pointer_sync_recoverable(state, signer_state, request, None).await
}

pub(crate) async fn retry_store_page_pointer_sync_recoverable(
    state: tauri::State<'_, AppState>,
    signer_state: tauri::State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
    mut request: RetryStorePagePointersRequest,
    resume_id: Option<String>,
) -> Result<PublishStorePageResponse, String> {
    use arcadestr_core::publisher_recovery::{repository::PublisherRepository, PublisherOperation};
    let (publisher, session) =
        crate::publisher_commands::account(&state, &request.expected_publisher_npub).await?;
    let repo = PublisherRepository::new(state.database.pool().clone());
    let resume = resume_id.is_some();
    let id = resume_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if !resume {
        repo.begin(
            &publisher,
            &PublisherOperation {
                operation_id: id.clone(),
                kind: "store_page_pointers".into(),
                coordinate: request.store_page_coordinate.clone(),
                intent: serde_json::to_value(&request).map_err(|_| "Invalid pointer intent")?,
                artifact_hash: None,
                state: "incomplete".into(),
                result: None,
            },
        )
        .await?;
    } else {
        for step in repo
            .steps(&publisher, &id)
            .await?
            .into_iter()
            .filter(|step| step.kind == "signed_event")
        {
            let event: Event =
                serde_json::from_value(step.intent).map_err(|_| "Invalid retained pointer")?;
            let coordinate =
                listing_coordinate(&event).map_err(|_| "Invalid pointer coordinate")?;
            let (current, complete) =
                crate::adp_commands::recovery_current_listing(&state, &coordinate).await?;
            if !complete {
                return Err(
                    "Recovery lookup is incomplete; no external action was retried".to_string(),
                );
            }
            if current
                .as_ref()
                .is_some_and(|current| current.id == event.id)
            {
                if let Some(mutation) = request
                    .listing_mutations
                    .iter_mut()
                    .find(|mutation| mutation.listing_coordinate == coordinate)
                {
                    mutation.published_event_id = Some(event.id.to_hex());
                }
            }
        }
    }
    let journal = crate::publisher_commands::PublisherJournal {
        repo: repo.clone(),
        publisher: publisher.clone(),
        operation_id: id.clone(),
        allow_uncertain: false,
    };
    let result = crate::publisher_commands::JOURNAL
        .scope(
            journal,
            retry_store_page_pointer_sync_inner(state, signer_state, request),
        )
        .await?;
    if result.retry_scope_complete {
        repo.complete(
            &publisher,
            &id,
            &serde_json::to_value(&result).map_err(|_| "Invalid pointer result")?,
        )
        .await?;
    }
    session.ensure_current()?;
    Ok(result)
}

async fn retry_store_page_pointer_sync_inner(
    state: tauri::State<'_, AppState>,
    signer_state: tauri::State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
    request: RetryStorePagePointersRequest,
) -> Result<PublishStorePageResponse, String> {
    let session = state.settlement_recovery.session_fence()?;
    let auth = { state.auth.lock().await.clone() };
    let signer = Arc::new(crate::adp_commands::PublicationSigner {
        signer: resolve_active_signer(signer_state.inner(), &auth).await?,
        session: session.clone(),
    });
    let publisher = signer
        .get_public_key()
        .await
        .map_err(|error| error.to_string())?;
    verify_expected_publisher(&request.expected_publisher_npub, publisher)?;
    let (_, coordinate_publisher, presentation_id) =
        parse_coordinate(&request.store_page_coordinate, EXPERIMENTAL_STORE_PAGE_KIND)?;
    let _coordinate_lease = state.settlement_recovery.claim(
        &publisher.to_hex(),
        &format!("publish:{}", request.store_page_coordinate),
    )?;
    if coordinate_publisher != publisher {
        return Err("the Store Page is not owned by the active publisher".to_string());
    }
    let relay_manager = relay_manager(&state).await;
    let repository = StorePageRepository::new(state.database.pool().clone());
    let page = fetch_current_store_page(&relay_manager, &repository, publisher, &presentation_id)
        .await?
        .ok_or_else(|| "the Store Page no longer exists".to_string())?;
    validate_store_page_revision(
        Some(&request.store_page_event_id),
        Some(&page.event.id.to_hex()),
    )
    .map_err(|error| error.to_string())?;
    validate_retry_mutations(&page, &request.listing_mutations)?;
    let page_confirmed = confirm_exact_event(
        &relay_manager,
        store_page_filter(publisher, &presentation_id),
        &request.store_page_event_id,
    )
    .await;
    let cache_error = if page_confirmed {
        repository
            .upsert_valid(&page)
            .await
            .err()
            .map(|error| error.to_string())
    } else {
        None
    };
    let listing_updates = publish_pointer_updates(
        &state,
        signer_state.inner(),
        &relay_manager,
        &repository,
        signer.as_ref(),
        publisher,
        &page,
        &request.listing_mutations,
    )
    .await;
    session.ensure_current()?;
    let retry_scope_complete = page_confirmed
        && cache_error.is_none()
        && listing_updates
            .iter()
            .all(|outcome| outcome.published && outcome.propagation_confirmed);
    Ok(PublishStorePageResponse {
        store_page_coordinate: request.store_page_coordinate,
        store_page: Some(EventPublishOutcome {
            event_id: request.store_page_event_id,
            success_count: 0,
            failure_count: 0,
            propagation_confirmed: page_confirmed,
        }),
        retryable: !retry_scope_complete,
        listing_updates,
        complete: false,
        cache_error,
        retry_scope_complete,
    })
}

async fn relay_manager(
    state: &tauri::State<'_, AppState>,
) -> arcadestr_core::relay_manager::RelayManager {
    let relay_manager = {
        let nostr = state.nostr.lock().await;
        nostr.relay_manager()
    };
    let manager = relay_manager.lock().await.clone();
    manager
}

fn parse_coordinate(
    coordinate: &str,
    expected_kind: u16,
) -> Result<(u16, PublicKey, String), String> {
    let mut parts = coordinate.splitn(3, ':');
    let kind = parts
        .next()
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| "invalid coordinate kind".to_string())?;
    let publisher = parts
        .next()
        .and_then(|value| PublicKey::from_hex(value).ok())
        .ok_or_else(|| "invalid coordinate publisher".to_string())?;
    let identifier = parts
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "invalid coordinate identifier".to_string())?
        .to_string();
    if kind != expected_kind {
        return Err(format!("coordinate must use kind:{expected_kind}"));
    }
    Ok((kind, publisher, identifier))
}

async fn fetch_current_listing(
    relay_manager: &arcadestr_core::relay_manager::RelayManager,
    repository: &StorePageRepository,
    coordinate: &str,
) -> Result<Event, String> {
    let (_, publisher, identifier) = parse_coordinate(coordinate, 30402)?;
    let mut events = relay_manager
        .fetch_events(
            Filter::new()
                .kind(Kind::Custom(30402))
                .author(publisher)
                .custom_tags(
                    SingleLetterTag::lowercase(Alphabet::D),
                    [identifier.clone()],
                ),
        )
        .await
        .map_err(|error| error.to_string())?;
    if events.is_empty() {
        return Err(format!(
            "no live relay evidence is available for listing: {coordinate}"
        ));
    }
    if let Some(cached) = repository
        .load_listing_event(coordinate)
        .await
        .map_err(|error| error.to_string())?
    {
        events.push(cached);
    }
    let current =
        arcadestr_core::marketplace::current_listing_revision(&events, publisher, &identifier)
            .ok_or_else(|| format!("current listing was not found: {coordinate}"))?;
    let _ = repository
        .upsert_listing_event(&current)
        .await
        .map_err(|error| error.to_string())?;
    Ok(current)
}

async fn fetch_current_store_page(
    relay_manager: &arcadestr_core::relay_manager::RelayManager,
    repository: &StorePageRepository,
    publisher: PublicKey,
    presentation_id: &str,
) -> Result<Option<ParsedStorePage>, String> {
    let mut events = relay_manager
        .fetch_events(store_page_filter(publisher, presentation_id))
        .await
        .map_err(|error| error.to_string())?;
    let coordinate = store_page_coordinate(publisher, presentation_id);
    let cached = repository
        .load(&coordinate)
        .await
        .map_err(|error| error.to_string())?;
    if events.is_empty()
        && matches!(
            &cached,
            arcadestr_core::store_page_repository::StorePageCacheLookup::Current(_)
        )
    {
        return Err(format!(
            "no live relay evidence is available for Store Page: {coordinate}"
        ));
    }
    if let arcadestr_core::store_page_repository::StorePageCacheLookup::Current(entry) = cached {
        events.push(entry.parsed.event);
    }
    Ok(resolve_store_page_events(
        events.iter(),
        publisher,
        presentation_id,
    ))
}

fn store_page_filter(publisher: PublicKey, presentation_id: &str) -> Filter {
    Filter::new()
        .kind(Kind::Custom(EXPERIMENTAL_STORE_PAGE_KIND))
        .author(publisher)
        .custom_tags(
            SingleLetterTag::lowercase(Alphabet::D),
            [presentation_id.to_string()],
        )
}

fn validate_publish_request(
    publisher: PublicKey,
    request: &PublishStorePageRequest,
) -> Result<(), String> {
    let validated = validate_store_page_draft(&request.draft.build_params(publisher))
        .map_err(|error| error.to_string())?;
    // Publishing must not go around Preview: refuse a draft whose publisher
    // input would be silently dropped from the published page.
    if let Some(blocker) = authoring_blockers(&validated.diagnostics)
        .into_iter()
        .next()
    {
        return Err(blocker.message);
    }
    validate_association_mutations(&request.draft, &request.listing_mutations)
}

/// Diagnostics that mean the published page would differ from the publisher's
/// input, as blocking validation messages.
fn authoring_blockers(
    diagnostics: &[arcadestr_core::store_page::StorePageDiagnostic],
) -> Vec<StorePageValidationDiagnostic> {
    diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.blocks_authoring())
        .map(|diagnostic| StorePageValidationDiagnostic {
            code: "omitted_input".to_string(),
            message: diagnostic.describe(),
        })
        .collect()
}

fn validate_association_mutations(
    draft: &StorePageDraft,
    mutations: &[StorePageListingMutation],
) -> Result<(), String> {
    if mutations
        .iter()
        .any(|mutation| mutation.action == ListingPointerMutation::Review)
    {
        return Err(
            "every nonreciprocal listing requires an explicit link or unlink decision".to_string(),
        );
    }
    let links = mutations
        .iter()
        .filter(|mutation| mutation.action == ListingPointerMutation::Link)
        .map(|mutation| mutation.listing_coordinate.clone())
        .collect::<HashSet<_>>();
    let associations = draft
        .listing_coordinates
        .iter()
        .cloned()
        .collect::<HashSet<_>>();
    if links != associations {
        return Err(
            "Store Page associations must exactly match requested listing links".to_string(),
        );
    }
    if mutations.len()
        != mutations
            .iter()
            .map(|mutation| &mutation.listing_coordinate)
            .collect::<HashSet<_>>()
            .len()
    {
        return Err("duplicate listing pointer mutations are not allowed".to_string());
    }
    Ok(())
}

fn validate_retry_mutations(
    page: &ParsedStorePage,
    mutations: &[StorePageListingMutation],
) -> Result<(), String> {
    for mutation in mutations {
        let associated = page
            .listing_coordinates
            .contains(&mutation.listing_coordinate);
        match mutation.action {
            ListingPointerMutation::Link if !associated => {
                return Err(format!(
                    "retry link is absent from the published Store Page: {}",
                    mutation.listing_coordinate
                ));
            }
            ListingPointerMutation::Unlink if associated => {
                return Err(format!(
                    "retry unlink is still present in the published Store Page: {}",
                    mutation.listing_coordinate
                ));
            }
            ListingPointerMutation::Review => {
                return Err("retry contains an unresolved association decision".to_string());
            }
            _ => {}
        }
    }
    Ok(())
}

async fn preflight_publish(
    relay_manager: &arcadestr_core::relay_manager::RelayManager,
    repository: &StorePageRepository,
    publisher: PublicKey,
    request: &PublishStorePageRequest,
) -> Result<(), String> {
    let current_page = fetch_current_store_page(
        relay_manager,
        repository,
        publisher,
        &request.draft.presentation_id,
    )
    .await?;
    validate_store_page_revision(
        request.draft.loaded_event_id.as_deref(),
        current_page
            .as_ref()
            .map(|page| page.event.id.to_hex())
            .as_deref(),
    )
    .map_err(|error| error.to_string())?;
    if let Some(current_page) = &current_page {
        let desired = request
            .draft
            .listing_coordinates
            .iter()
            .collect::<HashSet<_>>();
        for removed in current_page
            .listing_coordinates
            .iter()
            .filter(|coordinate| !desired.contains(coordinate))
        {
            let listing = fetch_current_listing(relay_manager, repository, removed).await?;
            let points_to_current_page = parse_store_page_pointers(&listing)
                .ok()
                .and_then(|report| report.active)
                .is_some_and(|pointer| {
                    pointer.coordinate
                        == store_page_coordinate(publisher, &current_page.presentation_id)
                });
            if points_to_current_page
                && !request.listing_mutations.iter().any(|mutation| {
                    mutation.listing_coordinate == *removed
                        && mutation.action == ListingPointerMutation::Unlink
                })
            {
                return Err(format!(
                    "removing Store Page association requires an explicit unlink: {removed}"
                ));
            }
        }
    }
    for mutation in &request.listing_mutations {
        let listing =
            fetch_current_listing(relay_manager, repository, &mutation.listing_coordinate).await?;
        if listing.pubkey != publisher {
            return Err(format!(
                "listing is not owned by the active publisher: {}",
                mutation.listing_coordinate
            ));
        }
        validate_listing_revision(
            &mutation.listing_coordinate,
            &mutation.expected_event_id,
            &listing.id.to_hex(),
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn publish_pointer_updates(
    state: &tauri::State<'_, AppState>,
    signer_state: &Arc<tokio::sync::Mutex<AppSignerState>>,
    relay_manager: &arcadestr_core::relay_manager::RelayManager,
    repository: &StorePageRepository,
    signer: &crate::adp_commands::PublicationSigner,
    publisher: PublicKey,
    page: &ParsedStorePage,
    mutations: &[StorePageListingMutation],
) -> Vec<ListingPointerPublishOutcome> {
    let mut outcomes = Vec::with_capacity(mutations.len());
    for mutation in mutations {
        let result = publish_pointer_update(
            state,
            signer_state,
            relay_manager,
            repository,
            signer,
            publisher,
            page,
            mutation,
        )
        .await;
        outcomes.push(match result {
            Ok((event_id, confirmed)) => ListingPointerPublishOutcome {
                listing_coordinate: mutation.listing_coordinate.clone(),
                action: mutation.action,
                replacement_event_id: Some(event_id),
                published: true,
                propagation_confirmed: confirmed,
                error: (!confirmed).then(|| "listing propagation was not confirmed".to_string()),
            },
            Err(error) => ListingPointerPublishOutcome {
                listing_coordinate: mutation.listing_coordinate.clone(),
                action: mutation.action,
                replacement_event_id: None,
                published: false,
                propagation_confirmed: false,
                error: Some(error),
            },
        });
    }
    outcomes
}

async fn publish_pointer_update(
    state: &tauri::State<'_, AppState>,
    signer_state: &Arc<tokio::sync::Mutex<AppSignerState>>,
    relay_manager: &arcadestr_core::relay_manager::RelayManager,
    repository: &StorePageRepository,
    signer: &crate::adp_commands::PublicationSigner,
    publisher: PublicKey,
    page: &ParsedStorePage,
    mutation: &StorePageListingMutation,
) -> Result<(String, bool), String> {
    signer.session.ensure_current()?;
    let _coordinate_lease = state.settlement_recovery.claim(
        &publisher.to_hex(),
        &format!("publish:{}", mutation.listing_coordinate),
    )?;
    let listing =
        fetch_current_listing(relay_manager, repository, &mutation.listing_coordinate).await?;
    if listing.pubkey != publisher {
        return Err("listing is not owned by the active publisher".to_string());
    }
    if let Some(published_event_id) = &mutation.published_event_id {
        ensure_store_page_current(relay_manager, repository, publisher, page).await?;
        if listing.id.to_hex() != *published_event_id {
            return Err(
                "the listing changed after its pointer replacement was published".to_string(),
            );
        }
        if let Some(journal) = crate::publisher_commands::before_publish(&listing).await? {
            journal
                .ack(
                    &format!("relay:{}", listing.id),
                    serde_json::json!({"accepted":true}),
                )
                .await?;
        }
        match mutation.action {
            ListingPointerMutation::Link => {
                validate_store_page_association(&listing, page)
                    .map_err(|error| error.to_string())?;
            }
            ListingPointerMutation::Unlink => {
                let page_coordinate = store_page_coordinate(publisher, &page.presentation_id);
                if parse_store_page_pointers(&listing)
                    .ok()
                    .and_then(|report| report.active)
                    .is_some_and(|pointer| pointer.coordinate == page_coordinate)
                {
                    return Err("the published listing still points to the Store Page".to_string());
                }
            }
            ListingPointerMutation::Review => {
                return Err("listing association still requires review".to_string())
            }
        }
        let (_, author, identifier) = parse_coordinate(&mutation.listing_coordinate, 30402)?;
        let confirmed = confirm_exact_event(
            relay_manager,
            Filter::new()
                .kind(Kind::Custom(30402))
                .author(author)
                .custom_tags(SingleLetterTag::lowercase(Alphabet::D), [identifier]),
            published_event_id,
        )
        .await;
        return Ok((published_event_id.clone(), confirmed));
    }
    validate_listing_revision(
        &mutation.listing_coordinate,
        &mutation.expected_event_id,
        &listing.id.to_hex(),
    )
    .map_err(|error| error.to_string())?;
    if matches!(
        mutation.action,
        ListingPointerMutation::Unlink | ListingPointerMutation::Link
    ) {
        let expected_page = store_page_coordinate(publisher, &page.presentation_id);
        let current_pointer = parse_store_page_pointers(&listing)
            .map_err(|error| error.to_string())?
            .active;
        let points_here = current_pointer
            .as_ref()
            .is_some_and(|pointer| pointer.coordinate == expected_page);
        // Already in the requested state: re-signing the listing would only
        // churn its revision (and any purchase references to it) for nothing.
        let already_done = match mutation.action {
            ListingPointerMutation::Link => {
                points_here && validate_store_page_association(&listing, page).is_ok()
            }
            _ => !points_here,
        };
        if already_done {
            let (_, author, identifier) = parse_coordinate(&mutation.listing_coordinate, 30402)?;
            let confirmed = confirm_exact_event(
                relay_manager,
                Filter::new()
                    .kind(Kind::Custom(30402))
                    .author(author)
                    .custom_tags(SingleLetterTag::lowercase(Alphabet::D), [identifier]),
                &listing.id.to_hex(),
            )
            .await;
            return Ok((listing.id.to_hex(), confirmed));
        }
    }
    ensure_publish_account_current(state, signer_state, publisher, &signer.session).await?;
    ensure_store_page_current(relay_manager, repository, publisher, page).await?;
    ensure_publish_account_current(state, signer_state, publisher, &signer.session).await?;
    let action = match mutation.action {
        ListingPointerMutation::Link => StorePagePointerAction::Link {
            store_page_coordinate: store_page_coordinate(publisher, &page.presentation_id),
            relay_hint: mutation.relay_hint.clone(),
        },
        ListingPointerMutation::Unlink => StorePagePointerAction::Unlink,
        ListingPointerMutation::Review => {
            return Err("listing association still requires review".to_string())
        }
    };
    let replacement = signer
        .sign_event(
            build_listing_store_page_replacement(&listing, publisher, &action)
                .map_err(|error| error.to_string())?
                .custom_created_at(arcadestr_core::marketplace::listing_replacement_timestamp(
                    &listing,
                    nostr::Timestamp::now(),
                )?)
                .build(publisher),
        )
        .await
        .map_err(|error| error.to_string())?;
    if mutation.action == ListingPointerMutation::Link {
        validate_store_page_association(&replacement, page).map_err(|error| error.to_string())?;
    }
    let latest_listing =
        fetch_current_listing(relay_manager, repository, &mutation.listing_coordinate).await?;
    validate_listing_revision(
        &mutation.listing_coordinate,
        &listing.id.to_hex(),
        &latest_listing.id.to_hex(),
    )
    .map_err(|error| error.to_string())?;
    ensure_store_page_current(relay_manager, repository, publisher, page).await?;
    signer.session.ensure_current()?;
    let journal = crate::publisher_commands::before_publish(&replacement).await?;
    signer.session.ensure_current()?;
    let send = relay_manager
        .send_event(&replacement)
        .await
        .map_err(|error| error.to_string())?;
    if send.success_count == 0 {
        return Err("no relay accepted the listing pointer replacement".to_string());
    }
    if let Some(journal) = journal {
        journal
            .ack(
                &format!("relay:{}", replacement.id),
                serde_json::json!({"accepted":true}),
            )
            .await?;
    }
    let (_, author, identifier) = parse_coordinate(&mutation.listing_coordinate, 30402)?;
    let confirmed = confirm_exact_event(
        relay_manager,
        Filter::new()
            .kind(Kind::Custom(30402))
            .author(author)
            .custom_tags(SingleLetterTag::lowercase(Alphabet::D), [identifier]),
        &replacement.id.to_hex(),
    )
    .await;
    Ok((replacement.id.to_hex(), confirmed))
}

async fn ensure_store_page_current(
    relay_manager: &arcadestr_core::relay_manager::RelayManager,
    repository: &StorePageRepository,
    publisher: PublicKey,
    page: &ParsedStorePage,
) -> Result<(), String> {
    let current =
        fetch_current_store_page(relay_manager, repository, publisher, &page.presentation_id)
            .await?
            .ok_or_else(|| "the Store Page no longer exists".to_string())?;
    validate_store_page_revision(
        Some(&page.event.id.to_hex()),
        Some(&current.event.id.to_hex()),
    )
    .map_err(|error| error.to_string())
}

/// Confirms `event_id` is the current revision on enough independent relay
/// operators, under the same policy buyers apply at checkout. No relay is
/// privileged; relays that fail or time out simply don't hold it.
async fn confirm_exact_event(
    relay_manager: &arcadestr_core::relay_manager::RelayManager,
    filter: Filter,
    event_id: &str,
) -> bool {
    let policy = crate::adp_commands::evidence_policy(relay_manager);
    let evidence = relay_manager
        .fetch_relay_evidence(filter, std::time::Duration::from_secs(10), None)
        .await;
    exact_event_confirmed(&evidence, event_id, policy)
}

/// Confirmed when at least `policy.min_replica_operators()` operator groups
/// completed with `expected` as their current revision, one of them trusted.
fn exact_event_confirmed(
    evidence: &arcadestr_core::relay_evidence::RelayEvidence,
    expected: &str,
    policy: arcadestr_core::checkout_freshness::FreshnessPolicy,
) -> bool {
    let holders = evidence
        .observations
        .iter()
        .filter(|o| o.roles.is_evidence_source() && o.outcome.is_completed())
        .filter(|o| current_valid_replacement_id(&o.events, expected).as_deref() == Some(expected))
        .collect::<Vec<_>>();
    let operators = holders
        .iter()
        .map(|o| o.operator.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    operators.len() >= policy.min_replica_operators() && holders.iter().any(|o| o.roles.trusted)
}

fn current_valid_replacement_id(events: &[Event], expected_event_id: &str) -> Option<String> {
    let expected_identity = events
        .iter()
        .find(|event| event.id.to_hex() == expected_event_id)
        .and_then(event_identity)?;
    if expected_identity.0 == 30402 {
        return arcadestr_core::marketplace::current_listing_revision(
            events,
            expected_identity.1,
            &expected_identity.2,
        )
        .map(|event| event.id.to_hex());
    }
    events
        .iter()
        .filter(|event| {
            event_identity(event).as_ref() == Some(&expected_identity)
                && match event.kind.as_u16() {
                    EXPERIMENTAL_STORE_PAGE_KIND => parse_store_page_event(event).is_ok(),
                    30402 => event.verify().is_ok() && listing_coordinate(event).is_ok(),
                    _ => false,
                }
        })
        .reduce(|current, candidate| {
            if arcadestr_core::is_replaceable_event_newer(
                candidate.created_at.as_secs(),
                Some(candidate.id.to_hex().as_str()),
                current.created_at.as_secs(),
                Some(current.id.to_hex().as_str()),
            ) {
                candidate
            } else {
                current
            }
        })
        .map(|event| event.id.to_hex())
}

fn event_identity(event: &Event) -> Option<(u16, PublicKey, String)> {
    let identifiers = event
        .tags
        .iter()
        .filter_map(|tag| {
            let values = tag.clone().to_vec();
            (values.len() == 2 && values.first().is_some_and(|name| name == "d"))
                .then(|| values[1].clone())
        })
        .collect::<Vec<_>>();
    let [identifier] = identifiers.as_slice() else {
        return None;
    };
    Some((event.kind.as_u16(), event.pubkey, identifier.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Tag, Timestamp};

    #[test]
    fn store_page_batch_request_deserializes_generation_and_listing_refs() {
        let request: StorePageEnrichmentRequest = serde_json::from_value(serde_json::json!({
            "generation": 7,
            "listings": [{
                "listing_coordinate": "30402:publisher:game",
                "listing_event_id": "event"
            }]
        }))
        .expect("request");
        assert_eq!(request.generation, 7);
        assert_eq!(request.listings.len(), 1);
    }

    #[tokio::test]
    async fn clone_command_clears_associations_and_loaded_revision() {
        let keys = Keys::generate();
        let mut source = StorePageDraft::new(
            "source".to_string(),
            vec![format!("30402:{}:game", keys.public_key().to_hex())],
        );
        source.loaded_event_id = Some("loaded".to_string());
        source.content.basic.title = Some("Copied title".to_string());

        let cloned = clone_store_page(CloneStorePageRequest {
            source,
            presentation_id: "clone".to_string(),
        })
        .await
        .expect("clone");

        assert_eq!(cloned.presentation_id, "clone");
        assert!(cloned.listing_coordinates.is_empty());
        assert_eq!(cloned.loaded_event_id, None);
        assert_eq!(cloned.content.basic.title.as_deref(), Some("Copied title"));
    }

    #[test]
    fn publish_request_requires_pointer_links_to_match_page_associations() {
        let keys = Keys::generate();
        let coordinate = format!("30402:{}:game", keys.public_key().to_hex());
        let draft = StorePageDraft::new("page".to_string(), vec![coordinate.clone()]);
        let request = PublishStorePageRequest {
            operation_id: None,
            expected_publisher_npub: "unused".to_string(),
            draft,
            listing_mutations: vec![StorePageListingMutation {
                listing_coordinate: coordinate,
                expected_event_id: "event".to_string(),
                action: ListingPointerMutation::Unlink,
                relay_hint: None,
                published_event_id: None,
            }],
        };

        assert_eq!(
            validate_publish_request(keys.public_key(), &request),
            Err("Store Page associations must exactly match requested listing links".to_string())
        );
    }

    #[test]
    fn a_listing_without_a_store_page_starts_one_from_its_own_fields() {
        let keys = Keys::generate();
        let listing = EventBuilder::new(Kind::Custom(30402), "Build robots.\n\nMore detail.")
            .tags([
                nostr::Tag::parse(["d", "game"]).expect("tag"),
                nostr::Tag::parse(["title", "Cogmind"]).expect("tag"),
                nostr::Tag::parse(["t", "Roguelike"]).expect("tag"),
                nostr::Tag::parse(["image", "https://cdn.example/cover.png"]).expect("tag"),
                nostr::Tag::parse(["image", "https://cdn.example/shot.png"]).expect("tag"),
                nostr::Tag::parse(["image", "http://insecure.example/old.png"]).expect("tag"),
            ])
            .sign_with_keys(&keys)
            .expect("signed listing");
        let coordinate = format!("30402:{}:game", keys.public_key().to_hex());

        let (draft, report) =
            draft_started_from_listing("game".to_string(), coordinate.clone(), &listing);

        assert_eq!(draft.listing_coordinates, vec![coordinate]);
        assert_eq!(draft.content.basic.title.as_deref(), Some("Cogmind"));
        assert_eq!(
            draft.content.basic.summary.as_deref(),
            Some("Build robots.")
        );
        assert_eq!(
            draft.content.discovery.genres,
            Some(vec!["Roguelike".to_string()])
        );
        let roles = draft
            .content
            .media
            .iter()
            .map(|item| item.role.as_str())
            .collect::<Vec<_>>();
        assert_eq!(roles, ["capsule", "hero", "screenshot"]);
        assert_eq!(report.media_added, 3);
        assert_eq!(
            report.skipped_images,
            vec!["http://insecure.example/old.png"]
        );
    }

    #[test]
    fn bundled_page_is_associated_with_its_listing_and_validated_like_a_standalone_one() {
        let keys = Keys::generate();
        let listing = format!("30402:{}:game", keys.public_key().to_hex());
        let mut draft = StorePageDraft::new("game".to_string(), Vec::new());
        draft.content.basic.title = Some("Bundled".to_string());

        let prepared = prepare_bundled_store_page(keys.public_key(), &listing, draft.clone())
            .expect("valid bundled page");
        assert_eq!(prepared.listing_coordinates, vec![listing.clone()]);
        assert_eq!(prepared.compact_tags.title.as_deref(), Some("Bundled"));

        draft.content.links.support = Some("not a url".to_string());
        let error = prepare_bundled_store_page(keys.public_key(), &listing, draft)
            .expect_err("dropped input blocks the whole publication");
        assert!(error.starts_with("Store Page: The Support link"), "{error}");
    }

    #[test]
    fn bundled_publication_never_changes_which_listings_share_a_page() {
        let mine = "30402:pub:mine".to_string();
        let other = "30402:pub:other".to_string();
        // New page: exactly this listing.
        assert!(bundled_associations_unchanged(&[mine.clone()], None, &mine).is_ok());
        assert!(
            bundled_associations_unchanged(&[mine.clone(), other.clone()], None, &mine).is_err()
        );
        // Existing shared page: its listings stay, this one may be added.
        let current = [other.clone()];
        assert!(bundled_associations_unchanged(
            &[other.clone(), mine.clone()],
            Some(&current),
            &mine
        )
        .is_ok());
        assert!(bundled_associations_unchanged(&[mine.clone()], Some(&current), &mine).is_err());
    }

    #[test]
    fn publish_request_refuses_a_link_that_would_be_silently_dropped() {
        let keys = Keys::generate();
        let coordinate = format!("30402:{}:game", keys.public_key().to_hex());
        let mut draft = StorePageDraft::new("page".to_string(), vec![coordinate.clone()]);
        draft.content.links.support = Some("not a url".to_string());
        let mut request = PublishStorePageRequest {
            operation_id: None,
            expected_publisher_npub: "unused".to_string(),
            draft,
            listing_mutations: vec![StorePageListingMutation {
                listing_coordinate: coordinate,
                expected_event_id: "event".to_string(),
                action: ListingPointerMutation::Link,
                relay_hint: None,
                published_event_id: None,
            }],
        };

        let error = validate_publish_request(keys.public_key(), &request)
            .expect_err("invalid support link must block publishing");
        assert!(error.starts_with("The Support link is not a valid HTTPS address"));

        request.draft.content.links.support = Some("https://example.com/help".to_string());
        assert_eq!(
            validate_publish_request(keys.public_key(), &request),
            Ok(())
        );
    }

    #[test]
    fn partial_pointer_failure_is_retryable_and_never_complete() {
        let response = PublishStorePageResponse {
            store_page_coordinate: "30407:publisher:page".to_string(),
            store_page: Some(EventPublishOutcome {
                event_id: "page-event".to_string(),
                success_count: 2,
                failure_count: 0,
                propagation_confirmed: true,
            }),
            listing_updates: vec![ListingPointerPublishOutcome {
                listing_coordinate: "30402:publisher:game".to_string(),
                action: ListingPointerMutation::Link,
                replacement_event_id: None,
                published: false,
                propagation_confirmed: false,
                error: Some("relay rejected pointer".to_string()),
            }],
            complete: false,
            retryable: true,
            cache_error: None,
            retry_scope_complete: false,
        };

        assert!(!response.complete);
        assert!(response.retryable);
        assert_eq!(
            response.store_page.expect("published page").event_id,
            "page-event"
        );
    }

    #[test]
    fn propagation_requires_expected_event_to_be_current_replacement() {
        let keys = Keys::generate();
        let older = EventBuilder::new(Kind::Custom(30402), "older")
            .tags([
                Tag::parse(["d", "game"]).expect("d tag"),
                Tag::parse(["title", "Game"]).expect("title"),
            ])
            .custom_created_at(Timestamp::from(10))
            .sign_with_keys(&keys)
            .expect("older");
        let newer = EventBuilder::new(Kind::Custom(30402), "newer")
            .tags([
                Tag::parse(["d", "game"]).expect("d tag"),
                Tag::parse(["title", "Game"]).expect("title"),
            ])
            .custom_created_at(Timestamp::from(20))
            .sign_with_keys(&keys)
            .expect("newer");

        assert_eq!(
            current_valid_replacement_id(&[older.clone(), newer.clone()], &older.id.to_hex()),
            Some(newer.id.to_hex())
        );
    }

    #[test]
    fn a_resumed_publish_recognises_its_own_store_page() {
        use arcadestr_core::store_page::{validate_store_page_revision, StorePagePublishError};
        let check = |loaded, retained, current| {
            validate_store_page_revision(
                expected_bundled_revision(loaded, retained, current).as_deref(),
                current,
            )
        };
        // A new page with nothing published yet.
        assert_eq!(check(None, None, None), Ok(()));
        // The page this publish already sent is the current one: resume.
        assert_eq!(check(None, Some("ours"), Some("ours")), Ok(()));
        // Signed but never reached relays: still a new page.
        assert_eq!(check(None, Some("ours"), None), Ok(()));
        // Someone else's page sits there: a new page still conflicts.
        assert_eq!(
            check(None, None, Some("theirs")),
            Err(StorePagePublishError::StorePageAlreadyExists)
        );
        assert_eq!(
            check(None, Some("ours"), Some("theirs")),
            Err(StorePagePublishError::StorePageAlreadyExists)
        );
        // A loaded page keeps its own optimistic check.
        assert_eq!(check(Some("loaded"), None, Some("loaded")), Ok(()));
        assert_eq!(
            check(Some("loaded"), Some("ours"), Some("ours")),
            Err(StorePagePublishError::StaleStorePage)
        );
    }

    #[test]
    fn exact_current_event_needs_independent_operators() {
        let keys = Keys::generate();
        let event = |content: &str, at: u64| {
            EventBuilder::new(Kind::Custom(30402), content)
                .tags([
                    Tag::parse(["d", "game"]).expect("d tag"),
                    Tag::parse(["title", "Game"]).expect("title"),
                ])
                .custom_created_at(Timestamp::from(at))
                .sign_with_keys(&keys)
                .expect("event")
        };
        let current = event("current", 10);
        let newer = event("newer", 20);
        let expected = current.id.to_hex();
        use arcadestr_core::checkout_freshness::FreshnessPolicy;
        use arcadestr_core::relay_evidence::{
            RelayEvidence, RelayObservation, RelayOutcome, RelayRoles,
        };
        let seen = |entries: Vec<(&str, &str, RelayRoles, Vec<Event>)>| RelayEvidence {
            observations: entries
                .into_iter()
                .map(|(url, operator, roles, events)| RelayObservation {
                    url: url.into(),
                    operator: operator.into(),
                    roles,
                    outcome: RelayOutcome::Completed,
                    events,
                    elapsed_ms: 0,
                })
                .collect(),
            publisher_relays: None,
        };
        let policy = FreshnessPolicy::standard();
        let trusted = RelayRoles::TRUSTED;
        // Two independent operators hold the current revision.
        assert!(exact_event_confirmed(
            &seen(vec![
                (
                    "wss://relay-one.example",
                    "one",
                    trusted,
                    vec![current.clone()]
                ),
                (
                    "wss://relay-two.example",
                    "two",
                    trusted,
                    vec![current.clone()]
                ),
            ]),
            &expected,
            policy
        ));
        // No relay is privileged: Arcadestr's relay alone is one operator.
        assert!(!exact_event_confirmed(
            &seen(vec![
                (
                    "wss://relay.arcadestr.com/",
                    "arcadestr.com",
                    trusted,
                    vec![current.clone()]
                ),
                ("wss://relay-one.example", "one", trusted, vec![]),
            ]),
            &expected,
            policy
        ));
        // Superseded on one of them: not confirmed.
        assert!(!exact_event_confirmed(
            &seen(vec![
                (
                    "wss://relay-one.example",
                    "one",
                    trusted,
                    vec![current.clone(), newer.clone()]
                ),
                (
                    "wss://relay-two.example",
                    "two",
                    trusted,
                    vec![current.clone()]
                ),
            ]),
            &expected,
            policy
        ));
        // Two URLs of one operator count once; relays outside the query set never count.
        assert!(!exact_event_confirmed(
            &seen(vec![
                ("wss://a.example", "example", trusted, vec![current.clone()]),
                ("wss://b.example", "example", trusted, vec![current.clone()]),
                (
                    "wss://x.other",
                    "other",
                    RelayRoles::OTHER,
                    vec![current.clone()]
                ),
            ]),
            &expected,
            policy
        ));
        // The explicit development policy accepts one local operator.
        assert!(exact_event_confirmed(
            &seen(vec![(
                "ws://127.0.0.1:1",
                "127.0.0.1:1",
                trusted,
                vec![current]
            )]),
            &expected,
            FreshnessPolicy::development_single_operator()
        ));
    }
}
