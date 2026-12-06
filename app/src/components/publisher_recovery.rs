use crate::tauri_bridge::{
    self, BuildSelectionRef, HashSelectedArchiveRequest, InspectArchiveRequest,
    SelectArchiveRequest,
};
use arcadestr_core::archive_inspection_contract::{ArchiveFileSelection, ArchivePrepareProgress};
use arcadestr_core::publisher_recovery::ArtifactPins;

#[cfg(debug_assertions)]
#[component]
pub fn PublisherRecoveryPreview() -> impl IntoView {
    use nostr::nips::nip19::ToBech32;
    let auth = crate::AuthContext::new();
    let public = nostr::PublicKey::from_hex(
        "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
    )
    .ok();
    auth.npub.set(public.and_then(|key| key.to_bech32().ok()));
    auth.begin_auth_flow();
    provide_context(auth.clone());
    view! {
        <PublisherRecoveryPanel />
        <button type="button" data-testid="publisher-recovery-account-switch" on:click=move |_| { auth.begin_auth_flow(); auth.npub.set(None); }>"Mock account switch"</button>
    }
}
use arcadestr_core::publisher_recovery::PublisherRecoveryState;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
fn archive_error(
    error: arcadestr_core::archive_inspection_contract::ArchiveSelectionError,
) -> String {
    super::publish::archive_error_message(&error)
}

/// Whether a retained operation belongs to the game with this identifier.
/// Listing and store page coordinates both end in the game's `d` tag.
fn operation_matches_game(coordinate: &str, d_tag: &str) -> bool {
    coordinate
        .splitn(3, ':')
        .nth(2)
        .is_some_and(|value| !value.is_empty() && value == d_tag)
}

/// Unfinished publishes the publisher can resume. On the dashboard it lists
/// every game; inside a game (`game_d_tag`) it only shows that game's.
#[component]
pub fn PublisherRecoveryPanel(
    /// Only show operations for this game.
    #[prop(optional, into)]
    game_d_tag: Option<Signal<Option<String>>>,
    /// Bump to reload after a publish attempt.
    #[prop(optional, into)]
    refresh_key: Option<Signal<u64>>,
    /// Runs after an operation finished successfully.
    #[prop(optional)]
    on_finished: Option<Callback<()>>,
    /// Build files picked in the open editor. With the files saved in the
    /// game's drafts, they are tried before asking for a file: one whose
    /// fingerprint matches a build of the interrupted publish is used.
    #[prop(optional, into)]
    current_selections: Option<Signal<Vec<ArchiveFileSelection>>>,
) -> impl IntoView {
    let auth = use_context::<crate::AuthContext>().expect("AuthContext not provided");
    let scoped = game_d_tag.is_some();
    let in_scope = move |coordinate: &str| match game_d_tag {
        None => true,
        Some(d_tag) => d_tag
            .get()
            .is_some_and(|d_tag| operation_matches_game(coordinate, &d_tag)),
    };
    let state = RwSignal::new(None::<PublisherRecoveryState>);
    let message = RwSignal::new(None::<String>);
    let authorized = RwSignal::new(false);
    let uncertain = RwSignal::new(false);
    let busy = RwSignal::new(false);
    // Reselected archives, one per build the interrupted publish leased.
    let selection = RwSignal::new(Vec::<BuildSelectionRef>::new());
    // Byte progress while a remembered build file is copied and checked.
    let prepare_progress = RwSignal::new(None::<ArchivePrepareProgress>);
    let preparing_id =
        RwSignal::new(None::<arcadestr_core::archive_inspection_contract::ArchiveSelectionId>);
    let refresh = RwSignal::new(0_u64);
    let query_auth = auth.clone();
    let loaded_epoch = StoredValue::new(None::<u64>);
    Effect::new(move |_| {
        refresh.track();
        if let Some(key) = refresh_key {
            key.track();
        }
        let epoch = query_auth.current_auth_flow();
        let publisher = query_auth.npub.get();
        // A reload keeps the last result visible; only another account clears it.
        let account_changed = loaded_epoch.get_value() != Some(epoch);
        loaded_epoch.set_value(Some(epoch));
        if account_changed {
            state.set(None);
            message.set(None);
        }
        selection.set(Vec::new());
        authorized.set(false);
        uncertain.set(false);
        busy.set(false);
        let Some(publisher) = publisher else { return };
        let response_auth = query_auth.clone();
        spawn_local(async move {
            let result = tauri_bridge::invoke_publisher_recovery_state(publisher).await;
            if !response_auth.is_current_auth_flow(epoch) {
                return;
            }
            match result {
                Ok(result) => state.set(Some(result)),
                Err(error) => message.set(Some(error)),
            }
        });
    });
    let picker_auth = auth.clone();
    let select_archive = Callback::new(move |_: ()| {
        if busy.get_untracked() {
            return;
        }
        let Some(publisher) = picker_auth.npub.get_untracked() else {
            return;
        };
        let epoch = picker_auth.current_auth_flow();
        let response_auth = picker_auth.clone();
        busy.set(true);
        spawn_local(async move {
            let result = async {
                let selected = tauri_bridge::invoke_select_archive_build(SelectArchiveRequest {
                    request_id: super::publish::archive_request_id().map_err(archive_error)?,
                    expected_publisher_npub: publisher.clone(),
                })
                .await
                .map_err(archive_error)?;
                let selected = selected.selection.ok_or("No file was selected")?;
                let inspected = tauri_bridge::invoke_inspect_archive(InspectArchiveRequest {
                    request_id: super::publish::archive_request_id().map_err(archive_error)?,
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: publisher.clone(),
                    expected_format: None,
                })
                .await
                .map_err(archive_error)?;
                if inspected.summary.blocking_hazards {
                    return Err("This archive has problems and can't be used.".to_string());
                }
                let hash = tauri_bridge::invoke_hash_selected_archive(HashSelectedArchiveRequest {
                    request_id: super::publish::archive_request_id().map_err(archive_error)?,
                    selection_id: selected.selection_id,
                    expected_publisher_npub: publisher,
                })
                .await
                .map_err(archive_error)?;
                Ok(BuildSelectionRef {
                    selection_id: hash.selection_id,
                    sha256: hash.sha256,
                })
            }
            .await;
            if !response_auth.is_current_auth_flow(epoch) {
                return;
            }
            busy.set(false);
            match result {
                Ok(build) => {
                    message.set(Some(
                        "Build file selected. Resuming checks that it matches one of the original builds; select another file for each build that needs it."
                            .into(),
                    ));
                    selection.update(|selected| {
                        if !selected
                            .iter()
                            .any(|existing| existing.sha256 == build.sha256)
                        {
                            selected.push(build);
                        }
                    });
                }
                Err(error) => message.set(Some(error)),
            }
        });
    });
    let resume_auth = auth.clone();
    let resume = Callback::new(move |(operation_id, needs_archive): (String, bool)| {
        if !authorized.get_untracked() || busy.get_untracked() {
            return;
        }
        let Some(publisher) = resume_auth.npub.get_untracked() else {
            return;
        };
        let epoch = resume_auth.current_auth_flow();
        let response_auth = resume_auth.clone();
        let allow_uncertain = uncertain.get_untracked();
        let (pins, remembered) = state.with_untracked(|state| {
            let Some(state) = state.as_ref() else {
                return (ArtifactPins::new(), Vec::new());
            };
            let operation = state
                .operations
                .iter()
                .find(|operation| operation.operation_id == operation_id);
            let pins = operation
                .and_then(|operation| operation.artifact_hash.clone())
                .and_then(|pins| {
                    arcadestr_core::publisher_recovery::decode_artifact_pins(&pins).ok()
                })
                .unwrap_or_default();
            // Files saved with this game's drafts.
            let remembered = operation
                .and_then(|operation| {
                    operation
                        .coordinate
                        .splitn(3, ':')
                        .nth(2)
                        .map(str::to_owned)
                })
                .map(|d_tag| super::publish::draft_build_selections_for_game(&state.drafts, &d_tag))
                .unwrap_or_default();
            (pins, remembered)
        });
        let mut candidates = current_selections
            .map(|selections| selections.get_untracked())
            .unwrap_or_default();
        for selection in remembered {
            if !candidates
                .iter()
                .any(|known| known.selection_id == selection.selection_id)
            {
                candidates.push(selection);
            }
        }
        let chosen = selection.get_untracked();
        busy.set(true);
        authorized.set(false);
        spawn_local(async move {
            let mut matched = if needs_archive {
                match_pins(&pins, &chosen)
            } else {
                Vec::new()
            };
            if needs_archive
                && !unmatched_pins(&pins, &matched).is_empty()
                && !candidates.is_empty()
            {
                // Copy and hash remembered files until every build has its
                // file; one that matches no build is simply not used.
                let stop_listening =
                    tauri_bridge::listen_archive_prepare_progress(move |progress| {
                        let current = preparing_id.try_get_untracked().flatten();
                        if current.as_ref() == Some(&progress.selection_id) {
                            let _ = prepare_progress.try_set(Some(progress));
                        }
                    })
                    .await
                    .ok();
                for candidate in candidates {
                    if unmatched_pins(&pins, &matched).is_empty()
                        || !response_auth.is_current_auth_flow(epoch)
                    {
                        break;
                    }
                    let _ = message.try_set(Some(format!(
                        "Checking {} against the interrupted publish…",
                        candidate.safe_filename.as_str()
                    )));
                    let _ = prepare_progress.try_set(None);
                    let _ = preparing_id.try_set(Some(candidate.selection_id.clone()));
                    if let Ok(build) = prepare_remembered(candidate, publisher.clone()).await {
                        matched.extend(match_pins_excluding(&pins, &[build], &matched));
                    }
                }
                if let Some(stop_listening) = stop_listening {
                    stop_listening();
                }
                let _ = preparing_id.try_set(None);
                let _ = prepare_progress.try_set(None);
            }
            if !response_auth.is_current_auth_flow(epoch) {
                return;
            }
            let missing = if needs_archive {
                unmatched_pins(&pins, &matched)
            } else {
                Vec::new()
            };
            if !missing.is_empty() {
                busy.set(false);
                message.set(Some(format!(
                    "Select the build file for {} — it must be the same file that was being published.",
                    missing.join(", ")
                )));
                return;
            }
            let result = tauri_bridge::invoke_resume_publisher_operation(
                publisher,
                operation_id,
                allow_uncertain,
                matched,
            )
            .await;
            if !response_auth.is_current_auth_flow(epoch) {
                return;
            }
            busy.set(false);
            match result {
                Ok(_) => {
                    refresh.update(|v| *v = v.wrapping_add(1));
                    message.set(Some(if scoped {
                        "Publishing finished.".into()
                    } else {
                        "Publish finished. Open the game to see its current state.".into()
                    }));
                    if let Some(on_finished) = on_finished {
                        on_finished.run(());
                    }
                }
                Err(error) => message.set(Some(super::publish::publish_error_message(&error))),
            }
        });
    });
    let pending = move || {
        state.with(|state| {
            state.as_ref().map_or(0, |state| {
                state
                    .operations
                    .iter()
                    .filter(|operation| {
                        operation.state != "complete" && in_scope(&operation.coordinate)
                    })
                    .count()
            })
        })
    };
    let has_work = move || message.get().is_some() || pending() > 0;
    view! {
        <Show when=has_work>
        <section class="v2-hub-card v2-publisher-recovery" aria-labelledby="publisher-recovery-title">
            <div class="v2-create-row-between">
                <h2 id="publisher-recovery-title" class="v2-create-section-title" data-testid="publisher-recovery-summary">{move || if scoped { scoped_summary(pending()) } else { recovery_summary(state.get().as_ref()) }}</h2>
                <button type="button" class="v2-btn-secondary" disabled=move || busy.get() on:click=move |_| refresh.update(|v| *v = v.wrapping_add(1))>"Check again"</button>
            </div>
            <p class="v2-create-help">{if scoped {
                "A publish of this game stopped before it finished. Finishing it re-sends exactly what was signed before and skips the steps that already worked. Nothing is retried automatically."
            } else {
                "These publishes stopped before they finished. Nothing is retried automatically. Resuming re-sends exactly what was signed before; it can't publish different content. To publish changes instead, open the game."
            }}</p>
            {move || state.get().map(|state| {
                let checkpoints = state.checkpoints;
                state.operations.into_iter().filter(|operation| operation.state != "complete" && in_scope(&operation.coordinate)).map(|operation| {
                    let id = operation.operation_id.clone();
                    let steps = checkpoints.iter().find(|(key, _)| key == &id).map(|(_, steps)| steps.clone()).unwrap_or_default();
                    let needs_archive = operation.artifact_hash.is_some();
                    view! {
                        <article class="v2-hub-role-row">
                            <p class="v2-hub-row-title">{operation_label(&operation.kind)}</p>
                            {needs_archive.then(|| view! {
                                <p class="v2-create-help">"This publish included a build. The build files saved with this game are checked first; select a file only if they don't match. A different file is rejected."</p>
                            })}
                            <details class="v2-create-disclosure">
                                <summary class="v2-create-disclosure-summary">"Technical details"</summary>
                                <p class="v2-create-mono-value">{format!("{} · {}", operation.coordinate, operation.state)}</p>
                                <p class="v2-create-mono-value">{format!("Operation {} · build fingerprints {}", operation.operation_id, pin_summary(operation.artifact_hash.as_deref()))}</p>
                                {steps.into_iter().map(|step| view! { <p class="v2-create-mono-value">{format!("{} · {} · {}{}", step.kind, step.target, checkpoint_label(false, &step.kind, &step.state), step.last_error.map(|error| format!(" · previous attempt: {error}")).unwrap_or_default())}</p> }).collect_view()}
                            </details>
                            <div class="v2-publisher-actions">
                                {needs_archive.then(|| view! {
                                    <button type="button" class="v2-btn-secondary" disabled=move || busy.get() on:click=move |_| select_archive.run(())>"Select build file"</button>
                                })}
                                <button type="button" class="v2-btn-primary" disabled=move || busy.get() || !authorized.get() on:click=move |_| resume.run((id.clone(), needs_archive))>{if scoped { "Finish publishing" } else { "Resume publish" }}</button>
                            </div>
                        </article>
                    }
                }).collect_view()
            })}
            <label class="v2-create-checkbox-row"><input type="checkbox" prop:checked=move || authorized.get() on:change:target=move |event| authorized.set(event.target().checked()) />"Resume with my active account."</label>
            <label class="v2-create-checkbox-row"><input type="checkbox" prop:checked=move || uncertain.get() on:change:target=move |event| uncertain.set(event.target().checked()) />"If it's unclear whether an upload finished, it's OK to send the same build again."</label>
            {move || message.get().map(|message| view! { <p class="v2-create-inline-note" role="status">{message}</p> })}
            {move || prepare_progress.get().map(|progress| view! {
                <p class="v2-create-help">{format!("{} {}%", match progress.phase {
                    arcadestr_core::archive_inspection_contract::ArchivePreparePhase::Copying => "Copying the build file…",
                    arcadestr_core::archive_inspection_contract::ArchivePreparePhase::Verifying => "Checking the copy…",
                }, progress.percent())}</p>
            })}
        </section>
        </Show>
    }
}

/// Each candidate serves the build whose pinned fingerprint it reproduces;
/// one file never serves two builds, and a build takes the first match.
fn match_pins(
    pins: &ArtifactPins,
    builds: &[BuildSelectionRef],
) -> Vec<(String, BuildSelectionRef)> {
    let mut matched = Vec::new();
    let found = match_pins_excluding(pins, builds, &matched);
    matched.extend(found);
    matched
}

fn match_pins_excluding(
    pins: &ArtifactPins,
    builds: &[BuildSelectionRef],
    already: &[(String, BuildSelectionRef)],
) -> Vec<(String, BuildSelectionRef)> {
    let mut found = Vec::<(String, BuildSelectionRef)>::new();
    for build in builds {
        let taken = |artifact_id: &str| {
            already
                .iter()
                .chain(found.iter())
                .any(|(id, _)| id == artifact_id)
        };
        if let Some((artifact_id, _)) = pins
            .iter()
            .find(|(id, digest)| digest.as_str() == build.sha256.as_str() && !taken(id))
        {
            found.push((artifact_id.clone(), build.clone()));
        }
    }
    found
}

/// Builds of the interrupted publish that still have no file.
fn unmatched_pins(pins: &ArtifactPins, matched: &[(String, BuildSelectionRef)]) -> Vec<String> {
    pins.keys()
        .filter(|artifact_id| !matched.iter().any(|(id, _)| id == *artifact_id))
        .cloned()
        .collect()
}

/// Inspects a remembered build file in place, then copies and hashes it.
/// Fails for a file that was moved, rebuilt or is unsafe to publish.
async fn prepare_remembered(
    selection: ArchiveFileSelection,
    publisher: String,
) -> Result<BuildSelectionRef, String> {
    let inspected = tauri_bridge::invoke_inspect_archive(InspectArchiveRequest {
        request_id: super::publish::archive_request_id().map_err(archive_error)?,
        selection_id: selection.selection_id.clone(),
        expected_publisher_npub: publisher.clone(),
        expected_format: None,
    })
    .await
    .map_err(archive_error)?;
    if inspected.summary.blocking_hazards {
        return Err("This archive has problems and can't be used.".to_string());
    }
    let hash = tauri_bridge::invoke_hash_selected_archive(HashSelectedArchiveRequest {
        request_id: super::publish::archive_request_id().map_err(archive_error)?,
        selection_id: selection.selection_id,
        expected_publisher_npub: publisher,
    })
    .await
    .map_err(archive_error)?;
    Ok(BuildSelectionRef {
        selection_id: hash.selection_id,
        sha256: hash.sha256,
    })
}

/// "linux: <digest>, win: <digest>" for an operation's pinned builds.
fn pin_summary(pins: Option<&str>) -> String {
    match pins.map(arcadestr_core::publisher_recovery::decode_artifact_pins) {
        None => "none".into(),
        Some(Ok(pins)) => pins
            .iter()
            .map(|(artifact_id, digest)| format!("{artifact_id}: {digest}"))
            .collect::<Vec<_>>()
            .join(", "),
        Some(Err(_)) => "unreadable".into(),
    }
}

/// Unfinished operations need publisher action; completed ones are history.
fn incomplete_operations(state: &PublisherRecoveryState) -> usize {
    state
        .operations
        .iter()
        .filter(|operation| operation.state != "complete")
        .count()
}

fn recovery_summary(state: Option<&PublisherRecoveryState>) -> String {
    match state.map(incomplete_operations) {
        Some(0) | None => "Unfinished publishing".into(),
        Some(1) => "Unfinished publishing · 1 to resolve".into(),
        Some(count) => format!("Unfinished publishing · {count} to resolve"),
    }
}

fn scoped_summary(pending: usize) -> String {
    match pending {
        0 | 1 => "Publishing didn't finish".into(),
        count => format!("{count} publishes didn't finish"),
    }
}

fn operation_label(kind: &str) -> String {
    match kind {
        "listing" => "Game publish".into(),
        "store_page" => "Store page update".into(),
        "campaign" => "Promotion publish".into(),
        kind if kind.starts_with("revoke") || kind.starts_with("cancel") => "Access change".into(),
        other => other.replace('_', " "),
    }
}

/// Recovery wording for one journal checkpoint. `prepared` rows are retained
/// intents: only on an unfinished operation can their remote outcome be
/// unknown, and `distribution` rows are declarations whose evidence comes from
/// the provision/upload steps.
fn checkpoint_label<'a>(operation_complete: bool, kind: &str, state: &'a str) -> &'a str {
    match state {
        "prepared" if operation_complete => "recorded · operation complete",
        "prepared" if kind == "distribution" => "declared; see provision/upload steps",
        "prepared" => "unacknowledged / outcome unknown",
        other => other,
    }
}

#[cfg(test)]
mod checkpoint_label_tests {
    use super::checkpoint_label;

    #[test]
    fn incomplete_operations_are_announced_and_completed_ones_are_not() {
        use super::*;
        let operation = |state: &str| arcadestr_core::publisher_recovery::PublisherOperation {
            operation_id: state.into(),
            kind: "listing".into(),
            coordinate: "c".into(),
            intent: serde_json::Value::Null,
            artifact_hash: None,
            state: state.into(),
            result: None,
        };
        let mut state = PublisherRecoveryState {
            drafts: vec![],
            operations: vec![operation("complete")],
            checkpoints: vec![],
        };
        assert_eq!(recovery_summary(Some(&state)), "Unfinished publishing");
        state.operations.push(operation("incomplete"));
        assert_eq!(incomplete_operations(&state), 1);
        assert_eq!(
            recovery_summary(Some(&state)),
            "Unfinished publishing · 1 to resolve"
        );
    }

    #[test]
    fn game_scoped_recovery_only_matches_that_game() {
        use super::operation_matches_game;
        assert!(operation_matches_game("30402:abc:neon", "neon"));
        assert!(operation_matches_game("30078:abc:neon", "neon"));
        assert!(!operation_matches_game("30402:abc:neon-2", "neon"));
        assert!(!operation_matches_game("30402:abc:", ""));
        assert!(!operation_matches_game("malformed", "malformed"));
        // Legacy identifiers may contain colons; everything after the second belongs to the tag.
        assert!(operation_matches_game("30402:abc:old:id", "old:id"));
    }

    fn build(digest: &str) -> super::BuildSelectionRef {
        super::BuildSelectionRef {
            selection_id: arcadestr_core::archive_inspection_contract::ArchiveSelectionId::parse(
                &uuid::Uuid::new_v4().to_string(),
            )
            .expect("selection"),
            sha256: arcadestr_core::distribution::Sha256Digest::parse(&digest.repeat(32))
                .expect("digest"),
        }
    }

    #[test]
    fn remembered_files_serve_only_the_builds_they_reproduce() {
        use super::{match_pins, match_pins_excluding, unmatched_pins};
        let pins = [("linux", "aa"), ("win", "bb")]
            .into_iter()
            .map(|(id, digest)| (id.to_string(), digest.repeat(32)))
            .collect::<arcadestr_core::publisher_recovery::ArtifactPins>();
        let linux = build("aa");
        let stranger = build("cc");

        let matched = match_pins(&pins, &[linux.clone(), stranger]);
        assert_eq!(matched, vec![("linux".to_string(), linux.clone())]);
        assert_eq!(unmatched_pins(&pins, &matched), vec!["win".to_string()]);

        // A second file with the same fingerprint doesn't take another build.
        assert!(match_pins_excluding(&pins, &[build("aa")], &matched).is_empty());
        let mut matched = matched;
        matched.extend(match_pins_excluding(&pins, &[build("bb")], &matched));
        assert!(unmatched_pins(&pins, &matched).is_empty());
    }

    #[test]
    fn a_game_s_drafts_supply_its_remembered_build_files() {
        let selection = |id: &str| {
            serde_json::json!([1, {
                "selection_id": id,
                "safe_filename": "game.zip",
                "file_size": 1,
                "expires_at_unix": 1
            }])
        };
        let draft = |draft_id: &str, kind: &str, identity: serde_json::Value, ids: &[&str]| {
            arcadestr_core::publisher_recovery::PublisherDraft {
                draft_id: draft_id.into(),
                kind: kind.into(),
                payload: serde_json::json!({
                    "identity": identity,
                    "selections": ids.iter().map(|id| selection(id)).collect::<Vec<_>>(),
                }),
                revision: 1,
            }
        };
        let a = "2f9a1c34-5b6d-4e7f-8a9b-0c1d2e3f4a5b";
        let b = "3f9a1c34-5b6d-4e7f-8a9b-0c1d2e3f4a5b";
        let c = "4f9a1c34-5b6d-4e7f-8a9b-0c1d2e3f4a5b";
        let drafts = vec![
            draft(
                "listing:neon",
                "listing",
                serde_json::json!({"d_tag": "neon"}),
                &[a],
            ),
            // A first publication only knows its pending identifier.
            draft(
                "local:x",
                "listing",
                serde_json::json!({"pending_d_tag": "neon"}),
                &[a, b],
            ),
            draft(
                "listing:other",
                "listing",
                serde_json::json!({"d_tag": "other"}),
                &[c],
            ),
            draft(
                "page",
                "store_page",
                serde_json::json!({"d_tag": "neon"}),
                &[c],
            ),
        ];

        let ids = crate::components::publish::draft_build_selections_for_game(&drafts, "neon")
            .into_iter()
            .map(|selection| selection.selection_id.as_str().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(ids, vec![a.to_string(), b.to_string()]);
        assert!(
            crate::components::publish::draft_build_selections_for_game(&drafts, "").is_empty()
        );
    }

    #[test]
    fn operation_kinds_use_plain_names() {
        assert_eq!(super::operation_label("listing"), "Game publish");
        assert_eq!(super::operation_label("revoke_grant"), "Access change");
        assert_eq!(super::operation_label("new_kind"), "new kind");
    }

    #[test]
    fn completed_operations_never_report_unknown_outcomes() {
        for kind in ["distribution", "revoke_grant", "upload", "provision"] {
            assert_eq!(
                checkpoint_label(true, kind, "prepared"),
                "recorded · operation complete"
            );
        }
        assert_eq!(
            checkpoint_label(true, "relay", "acknowledged"),
            "acknowledged"
        );
    }

    #[test]
    fn unfinished_operations_keep_unknown_outcomes_visible() {
        assert_eq!(
            checkpoint_label(false, "upload", "prepared"),
            "unacknowledged / outcome unknown"
        );
        assert_eq!(
            checkpoint_label(false, "provision", "prepared"),
            "unacknowledged / outcome unknown"
        );
        assert_eq!(
            checkpoint_label(false, "distribution", "prepared"),
            "declared; see provision/upload steps"
        );
        assert_eq!(checkpoint_label(false, "upload", "failed"), "failed");
    }
}
