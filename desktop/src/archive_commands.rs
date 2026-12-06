//! Tauri command adapters for the account-bound archive registry.

use std::sync::Arc;

use arcadestr_core::archive_inspection_contract::*;
use arcadestr_core::nip46::AppSignerState;
use arcadestr_core::signers::NostrSigner;
use nostr::nips::nip19::ToBech32;
use tauri::{Emitter, State};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::oneshot;

use crate::adp_commands::resolve_active_signer;
use crate::archive_selection::ArchiveSelectionService;
use crate::AppState;

pub(crate) fn account_check(
    state: &State<'_, AppState>,
    signer_state: &State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
) -> crate::archive_selection::AccountCheck {
    let auth = Arc::clone(&state.auth);
    let signer_state = Arc::clone(signer_state.inner());
    let session = state.settlement_recovery.session_fence();
    Arc::new(move || {
        let auth = Arc::clone(&auth);
        let signer_state = Arc::clone(&signer_state);
        let session = session.clone();
        Box::pin(async move {
            let stale = || ArchiveSelectionError::Account {
                failure: ArchiveAccountFailure::AccountMismatch,
            };
            let session = session.map_err(|_| stale())?;
            session.ensure_current().map_err(|_| stale())?;
            let snapshot = { auth.lock().await.clone() };
            let signer = resolve_active_signer(&signer_state, &snapshot)
                .await
                .map_err(|_| ArchiveSelectionError::Account {
                    failure: ArchiveAccountFailure::NotAuthenticated,
                })?;
            let publisher = signer
                .get_public_key()
                .await
                .map_err(|_| ArchiveSelectionError::Account {
                    failure: ArchiveAccountFailure::NotAuthenticated,
                })?
                .to_bech32()
                .map_err(|_| ArchiveSelectionError::Account {
                    failure: ArchiveAccountFailure::InvalidHandle,
                })?;
            session.ensure_current().map_err(|_| stale())?;
            Ok(publisher)
        })
    })
}

async fn active_publisher(
    state: &State<'_, AppState>,
    signer_state: &State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
) -> Result<String, ArchiveSelectionError> {
    let auth = { state.auth.lock().await.clone() };
    let signer = resolve_active_signer(signer_state.inner(), &auth)
        .await
        .map_err(|_| ArchiveSelectionError::Account {
            failure: ArchiveAccountFailure::NotAuthenticated,
        })?;
    signer
        .get_public_key()
        .await
        .map_err(|_| ArchiveSelectionError::Account {
            failure: ArchiveAccountFailure::NotAuthenticated,
        })?
        .to_bech32()
        .map_err(|_| ArchiveSelectionError::Account {
            failure: ArchiveAccountFailure::InvalidHandle,
        })
}

fn verify_expected(expected: &str, active: &str) -> Result<(), ArchiveSelectionError> {
    if expected == active {
        Ok(())
    } else {
        Err(ArchiveSelectionError::Account {
            failure: ArchiveAccountFailure::AccountMismatch,
        })
    }
}

#[tauri::command]
pub async fn select_archive_build<R: tauri::Runtime>(
    request: SelectArchiveRequest,
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    signer_state: State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
    service: State<'_, ArchiveSelectionService>,
) -> Result<SelectArchiveResponse, ArchiveSelectionError> {
    let before = active_publisher(&state, &signer_state).await?;
    verify_expected(&request.expected_publisher_npub, &before)?;
    let (sender, receiver) = oneshot::channel();
    app.dialog()
        .file()
        .add_filter("Archives", &["zip", "gz", "tgz", "zst", "tzst"])
        .pick_file(move |selected| {
            let _ = sender.send(selected);
        });
    let selected = receiver
        .await
        .map_err(|_| ArchiveSelectionError::PickerFailed)?;
    let after = active_publisher(&state, &signer_state).await?;
    verify_expected(&request.expected_publisher_npub, &after)?;
    let selection = match selected {
        Some(path) => Some(
            service
                .select_source(
                    path.into_path()
                        .map_err(|_| ArchiveSelectionError::PickerFailed)?,
                    &after,
                    account_check(&state, &signer_state),
                )
                .await?,
        ),
        None => None,
    };
    Ok(SelectArchiveResponse { selection })
}

macro_rules! archive_command {
    ($name:ident, $method:ident, $request:ty, $response:ty) => {
        #[tauri::command]
        pub async fn $name(
            request: $request,
            state: State<'_, AppState>,
            signer_state: State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
            service: State<'_, ArchiveSelectionService>,
        ) -> Result<$response, ArchiveSelectionError> {
            let active = active_publisher(&state, &signer_state).await?;
            service.$method(request, &active).await
        }
    };
}

#[tauri::command]
pub async fn inspect_archive(
    request: InspectArchiveRequest,
    state: State<'_, AppState>,
    signer_state: State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
    service: State<'_, ArchiveSelectionService>,
) -> Result<InspectArchiveResponse, ArchiveSelectionError> {
    let active = active_publisher(&state, &signer_state).await?;
    service
        .inspect(request, &active, account_check(&state, &signer_state))
        .await
}

/// Prepares a picked build for publishing: copies it into staging while
/// hashing it, then checks the copy, emitting byte progress as it goes.
#[tauri::command]
pub async fn hash_selected_archive<R: tauri::Runtime>(
    request: HashSelectedArchiveRequest,
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    signer_state: State<'_, Arc<tokio::sync::Mutex<AppSignerState>>>,
    service: State<'_, ArchiveSelectionService>,
) -> Result<HashSelectedArchiveResponse, ArchiveSelectionError> {
    let active = active_publisher(&state, &signer_state).await?;
    let progress: crate::archive_selection::PrepareProgress =
        Arc::new(move |progress: ArchivePrepareProgress| {
            let _ = app.emit(ARCHIVE_PREPARE_PROGRESS_EVENT, progress);
        });
    service
        .hash_with_progress(
            request,
            &active,
            account_check(&state, &signer_state),
            progress,
        )
        .await
}
archive_command!(
    query_archive_files,
    query_files,
    QueryArchiveFilesRequest,
    QueryArchiveFilesResponse
);
archive_command!(
    query_archive_working_directories,
    query_working_directories,
    QueryArchiveWorkingDirectoriesRequest,
    QueryArchiveWorkingDirectoriesResponse
);
archive_command!(
    query_archive_candidates,
    query_candidates,
    QueryArchiveCandidatesRequest,
    QueryArchiveCandidatesResponse
);
archive_command!(
    query_archive_hazards,
    query_hazards,
    QueryArchiveHazardsRequest,
    QueryArchiveHazardsResponse
);
archive_command!(
    query_archive_warnings,
    query_warnings,
    QueryArchiveWarningsRequest,
    QueryArchiveWarningsResponse
);
archive_command!(
    discard_archive_selection,
    discard,
    DiscardArchiveSelectionRequest,
    DiscardArchiveSelectionResponse
);
