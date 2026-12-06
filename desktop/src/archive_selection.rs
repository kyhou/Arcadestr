//! Account-bound build archive selections and their publication staging.
//!
//! Picking a build records only where it is and a cheap identity (size,
//! modification time, device/inode), and inspects it in place. Nothing is
//! copied or hashed until the publisher starts publishing: [`hash`] then
//! copies the archive into private staging, hashes the copy, and checks the
//! copy still has the contents that were inspected. Only that staged copy is
//! ever uploaded. With a store attached, selections outlive the app so a
//! restored draft keeps its build files.
//!
//! [`hash`]: ArchiveSelectionService::hash

use std::collections::{HashMap, VecDeque};
use std::fs::{File, Metadata, OpenOptions};
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arcadestr_core::archive_inspection::{
    detect_executable_candidates, inspect_detected_archive, ArchiveInspection, ArchiveWarning,
    CandidateConfidence, CandidateReason, DetectInspectError, EntryKind, InspectionError,
    ZipPreflightError,
};
use arcadestr_core::archive_inspection_contract::*;
use arcadestr_core::distribution::{
    normalize_arch, normalize_os, PackageFormat, PathError, PlatformTarget, RelativePath,
    Sha256Digest, WorkingDir,
};
use sha2::{Digest, Sha256};
use sysinfo::Disks;
use uuid::Uuid;

use crate::archive_selection_store::{
    from_unix_nanos, unix_nanos, ArchiveSelectionStore, StoreError, StoredIdentity, StoredSelection,
};

const SELECTION_TTL: Duration = Duration::from_secs(15 * 60);
const JANITOR_INTERVAL: Duration = Duration::from_secs(60);
const STORAGE_MARGIN: u64 = 512 * 1024 * 1024;
/// Selections are only references until publishing, so this bounds memory,
/// not disk: every build of a few open drafts fits comfortably.
const MAX_LIVE_SELECTIONS: usize = 32;
/// Ephemeral lifecycle retention; records are deterministically evicted oldest-first.
const MAX_TOMBSTONES: usize = 4096;
const STAGED_PREFIX: &str = "arcadestr-archive-v1-";
const STAGED_SUFFIX: &str = ".stage";
const SESSION_PREFIX: &str = "session-v2-";
const SESSION_LOCK_NAME: &str = "session.lock";
const ROOT_CLEANUP_LOCK_NAME: &str = "cleanup.lock";

pub(crate) type AccountCheck = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<String, ArchiveSelectionError>> + Send>>
        + Send
        + Sync,
>;

/// Receives progress while a picked build is prepared for publishing.
pub(crate) type PrepareProgress = Arc<dyn Fn(ArchivePrepareProgress) + Send + Sync>;

/// Turns byte counts into at most one report per whole percent per phase.
struct ProgressReporter {
    sink: PrepareProgress,
    selection_id: ArchiveSelectionId,
    total: u64,
    last: Option<(ArchivePreparePhase, u8)>,
}

impl ProgressReporter {
    fn new(sink: PrepareProgress, selection_id: ArchiveSelectionId, total: u64) -> Self {
        Self {
            sink,
            selection_id,
            total,
            last: None,
        }
    }

    fn report(&mut self, phase: ArchivePreparePhase, processed: u64) {
        let progress = ArchivePrepareProgress {
            selection_id: self.selection_id.clone(),
            phase,
            processed_bytes: processed.min(self.total),
            total_bytes: self.total,
        };
        let step = (phase, progress.percent());
        if self.last == Some(step) {
            return;
        }
        self.last = Some(step);
        (self.sink)(progress);
    }
}

/// Reports how far into the staged copy a re-inspection has read. Formats
/// that seek (ZIP reads its directory at the end) never move it backwards.
struct ProgressReader<'a, R> {
    inner: R,
    position: u64,
    furthest: u64,
    reporter: &'a mut ProgressReporter,
}

impl<R: Read> Read for ProgressReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.position = self.position.saturating_add(read as u64);
        self.furthest = self.furthest.max(self.position);
        self.reporter
            .report(ArchivePreparePhase::Verifying, self.furthest);
        Ok(read)
    }
}

impl<R: Seek> Seek for ProgressReader<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let position = self.inner.seek(pos)?;
        self.position = position;
        Ok(position)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileIdentity {
    size: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileIdentity {
    fn new(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            dev: metadata.dev(),
            #[cfg(unix)]
            ino: metadata.ino(),
        }
    }
    fn check(&self, actual: &Self) -> Result<(), ArchiveSelectionError> {
        if self.size != actual.size {
            return Err(ArchiveSelectionError::Mutation {
                failure: ArchiveMutationFailure::SizeChanged {
                    selected: self.size,
                    actual: actual.size,
                },
            });
        }
        if self.modified != actual.modified {
            return Err(ArchiveSelectionError::Mutation {
                failure: ArchiveMutationFailure::TimestampChanged,
            });
        }
        #[cfg(unix)]
        if self.dev != actual.dev || self.ino != actual.ino {
            return Err(ArchiveSelectionError::Mutation {
                failure: ArchiveMutationFailure::IdentityChanged,
            });
        }
        Ok(())
    }

    fn stored(&self) -> StoredIdentity {
        StoredIdentity {
            size: self.size,
            modified_unix_nanos: self.modified.and_then(unix_nanos),
            #[cfg(unix)]
            device: Some(self.dev),
            #[cfg(not(unix))]
            device: None,
            #[cfg(unix)]
            inode: Some(self.ino),
            #[cfg(not(unix))]
            inode: None,
        }
    }

    fn from_stored(stored: &StoredIdentity) -> Self {
        Self {
            size: stored.size,
            modified: stored.modified_unix_nanos.and_then(from_unix_nanos),
            #[cfg(unix)]
            dev: stored.device.unwrap_or_default(),
            #[cfg(unix)]
            ino: stored.inode.unwrap_or_default(),
        }
    }
}

/// The private copy that is hashed and uploaded.
#[derive(Debug)]
struct StagedCopy {
    path: PathBuf,
    file: Arc<File>,
    digest: Sha256Digest,
    /// The copy as written. Checks between the full hashes compare this
    /// instead of reading a possibly multi-GB file again.
    identity: FileIdentity,
}

#[derive(Debug)]
struct Selection {
    publisher: String,
    source_path: PathBuf,
    source_identity: FileIdentity,
    filename: SafeArchiveFilename,
    last_access: Instant,
    generation: u64,
    in_progress: bool,
    publication_token: Option<Uuid>,
    ready: Option<Arc<ReadySnapshot>>,
    /// Present from the start of publishing until the copy is released.
    staged: Option<StagedCopy>,
}

#[derive(Debug)]
struct ReadySnapshot {
    inspection: ArchiveInspection,
    summary: ArchiveSelectionSummary,
    files: Vec<SelectableArchiveFile>,
    directories: Vec<SelectableWorkingDirectory>,
    candidates: HashMap<String, Vec<ArchiveCandidate>>,
    hazards: HashMap<ArchiveHazardCategory, Vec<ArchiveHazardDetail>>,
    warnings: HashMap<ArchiveWarningCategory, Vec<ArchiveWarningDetail>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TombstoneState {
    Expired,
    Discarded,
}

#[derive(Debug)]
struct Tombstone {
    id: String,
    publisher: String,
    state: TombstoneState,
}

#[derive(Debug)]
struct Registry {
    selections: HashMap<String, Selection>,
    tombstones: VecDeque<Tombstone>,
    reservations: usize,
    /// Selections are stored and reload on demand, so idling only releases
    /// the staged copy instead of expiring the selection.
    persistent: bool,
}

impl Registry {
    fn new(persistent: bool) -> Self {
        Self {
            selections: HashMap::new(),
            tombstones: VecDeque::new(),
            reservations: 0,
            persistent,
        }
    }
}

#[derive(Clone)]
pub struct ArchiveSelectionService {
    registry: Arc<Mutex<Registry>>,
    staging_dir: Arc<PathBuf>,
    _session_lock: Arc<File>,
    store: Option<Arc<ArchiveSelectionStore>>,
}

impl std::fmt::Debug for ArchiveSelectionService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveSelectionService")
            .field("staging_dir", &self.staging_dir)
            .field("persistent", &self.store.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct PublicationLease {
    service: ArchiveSelectionService,
    id: ArchiveSelectionId,
    token: Uuid,
    pub(crate) digest: Sha256Digest,
    pub(crate) file_size: u64,
    released: bool,
}

#[derive(Debug)]
pub(crate) enum LeaseUploadError {
    Archive(ArchiveSelectionError),
    Upload(arcadestr_core::adp_client::AdpClientError),
}

impl PublicationLease {
    /// Re-hashes the whole staged copy. Done once per publication, right
    /// before the listing that commits to the digest is signed.
    pub(crate) async fn verify_digest(&self) -> Result<(), ArchiveSelectionError> {
        self.service.verify_lease_digest(self).await
    }

    /// Cheap check that the staged copy is still the file that was hashed:
    /// present at its path, with the size, modification time and (on Unix)
    /// device and inode it had when written.
    pub(crate) async fn verify_unchanged(&self) -> Result<(), ArchiveSelectionError> {
        let (file, path, identity) = self.service.private_lease_identity(self)?;
        let id = self.id.clone();
        tokio::task::spawn_blocking(move || check_staged(&file, &path, &identity, &id))
            .await
            .map_err(|_| registry_unavailable())?
    }

    pub(crate) async fn upload_with_progress<F>(
        &self,
        client: &arcadestr_core::adp_client::AdpClient,
        signer: &dyn arcadestr_core::signers::NostrSigner,
        listing: &nostr::Event,
        expected_publisher: &str,
        account_check: AccountCheck,
        session: &arcadestr_core::settlement_recovery::SessionFence,
        progress: F,
    ) -> Result<arcadestr_core::adp_client::UploadResponse, LeaseUploadError>
    where
        F: Fn(u64, u64) + Send + Sync + 'static,
    {
        let (file, filename) = self
            .service
            .private_lease_file(self)
            .map_err(LeaseUploadError::Archive)?;
        // Hashed in full before the listing was signed; here only confirm
        // nothing replaced or rewrote the copy since.
        self.verify_unchanged()
            .await
            .map_err(LeaseUploadError::Archive)?;
        let authorization = client
            .authorize_upload(signer)
            .await
            .map_err(LeaseUploadError::Upload)?;
        let active = (account_check)().await.map_err(LeaseUploadError::Archive)?;
        require_account(expected_publisher, &active).map_err(LeaseUploadError::Archive)?;
        let authorization = authorization.with_session(session.clone());
        let response = client
            .upload_authorized_file_with_progress(
                authorization,
                listing,
                &self.digest,
                file,
                &filename,
                progress,
            )
            .await
            .map_err(LeaseUploadError::Upload)?;
        arcadestr_core::adp_client::validate_upload_acknowledgement(
            listing,
            &self.digest,
            &response,
        )
        .map_err(LeaseUploadError::Upload)?;
        Ok(response)
    }

    /// The archive was published: the selection and its staged copy are done.
    pub(crate) async fn finish(mut self) {
        let removed = self.service.remove_selection_sync(&self.id, self.token);
        self.released = removed.is_some();
        if let Some((publisher, path)) = removed {
            if let Some(path) = path {
                best_effort_delete(path).await;
            }
            self.service.forget_stored(&self.id, &publisher).await;
        }
    }
}

impl Drop for PublicationLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut registry = match self.service.registry.lock() {
            Ok(registry) => registry,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(value) = registry.selections.get_mut(self.id.as_str()) {
            if value.publication_token == Some(self.token) {
                value.publication_token = None;
                value.last_access = Instant::now();
            }
        }
    }
}

struct PublicationReservationGuard {
    registry: Arc<Mutex<Registry>>,
    id: String,
    token: Uuid,
    held: bool,
}

impl PublicationReservationGuard {
    fn transfer(mut self) {
        self.held = false;
    }
}

impl Drop for PublicationReservationGuard {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        let mut registry = match self.registry.lock() {
            Ok(registry) => registry,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(entry) = registry.selections.get_mut(&self.id) {
            if entry.publication_token == Some(self.token) {
                entry.publication_token = None;
                entry.last_access = Instant::now();
            }
        }
    }
}

struct OperationGuard {
    registry: Arc<Mutex<Registry>>,
    id: String,
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        if let Ok(mut registry) = self.registry.lock() {
            if let Some(entry) = registry.selections.get_mut(&self.id) {
                entry.in_progress = false;
            }
        }
    }
}

struct ReservationGuard {
    registry: Arc<Mutex<Registry>>,
    held: bool,
}

impl ReservationGuard {
    fn release_into(&mut self, registry: &mut Registry) {
        if self.held {
            registry.reservations = registry.reservations.saturating_sub(1);
            self.held = false;
        }
    }

    fn release_fallback(&mut self) {
        if !self.held {
            return;
        }
        match self.registry.try_lock() {
            Ok(mut registry) => {
                registry.reservations = registry.reservations.saturating_sub(1);
                self.held = false;
            }
            Err(std::sync::TryLockError::Poisoned(error)) => {
                let mut registry = error.into_inner();
                registry.reservations = registry.reservations.saturating_sub(1);
                self.held = false;
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                tracing::error!(
                    "archive selection reservation leaked to avoid a registry self-deadlock"
                );
            }
        }
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        self.release_fallback();
    }
}

impl ArchiveSelectionService {
    /// A service whose selections outlive the app when `store` is given.
    pub fn new(store: Option<Arc<ArchiveSelectionStore>>) -> Result<Self, ArchiveSelectionError> {
        let root = dirs::cache_dir()
            .ok_or_else(registry_unavailable)?
            .join("arcadestr")
            .join("archive-selections");
        let (staging_dir, session_lock) = initialize_session(&root)?;
        let service = Self {
            registry: Arc::new(Mutex::new(Registry::new(store.is_some()))),
            staging_dir: Arc::new(staging_dir),
            _session_lock: Arc::new(session_lock),
            store,
        };
        service.start_janitor();
        Ok(service)
    }

    fn start_janitor(&self) {
        let service = self.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(store) = service.store.as_ref() {
                if store.prune_expired().await.is_err() {
                    tracing::warn!(name: "archive.selection.prune.failed", "abandoned build selections could not be pruned");
                }
            }
            loop {
                tokio::time::sleep(JANITOR_INTERVAL).await;
                service.prune_expired().await;
            }
        });
    }

    /// Records a picked build. Only its location and identity are kept; the
    /// file is neither copied nor hashed until publishing starts.
    pub async fn select_source(
        &self,
        source: PathBuf,
        expected_publisher: &str,
        account_check: AccountCheck,
    ) -> Result<ArchiveFileSelection, ArchiveSelectionError> {
        let filename = source
            .file_name()
            .and_then(|v| v.to_str())
            .and_then(|v| SafeArchiveFilename::parse(v).ok())
            .ok_or(ArchiveSelectionError::NonRegularFile)?;
        let mut reservation = {
            let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
            let removed = prune_locked(&mut registry, Instant::now());
            delete_paths_async(removed);
            if registry.selections.len() + registry.reservations >= MAX_LIVE_SELECTIONS {
                return Err(ArchiveSelectionError::Registry {
                    failure: ArchiveRegistryFailure::CapacityExceeded,
                });
            }
            registry.reservations += 1;
            ReservationGuard {
                registry: Arc::clone(&self.registry),
                held: true,
            }
        };
        let (source_path, source_identity) =
            tokio::task::spawn_blocking(move || open_source(&source))
                .await
                .map_err(|_| registry_unavailable())??;
        let actual = (account_check)().await?;
        require_account(expected_publisher, &actual)?;
        let id_text = Uuid::new_v4().to_string();
        let id = ArchiveSelectionId::parse(&id_text).map_err(|_| registry_unavailable())?;
        if let Some(store) = self.store.as_ref() {
            store
                .insert(&StoredSelection {
                    selection_id: id_text.clone(),
                    publisher_npub: actual.clone(),
                    source_path: source_path.clone(),
                    filename: filename.as_str().to_owned(),
                    identity: source_identity.stored(),
                    created_at: unix_now(),
                })
                .await
                .map_err(store_error)?;
        }
        let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
        reservation.release_into(&mut registry);
        let size = source_identity.size;
        registry.selections.insert(
            id_text,
            Selection {
                publisher: actual,
                source_path,
                source_identity,
                filename: filename.clone(),
                last_access: Instant::now(),
                generation: 0,
                in_progress: false,
                publication_token: None,
                ready: None,
                staged: None,
            },
        );
        Ok(ArchiveFileSelection {
            selection_id: id,
            safe_filename: filename,
            file_size: size,
            expires_at_unix: unix_now().saturating_add(SELECTION_TTL.as_secs()),
        })
    }

    /// Brings a stored selection back into memory after a restart, if the
    /// picked file is still the one that was selected. A moved or changed
    /// file ends the selection: the publisher has to pick it again.
    async fn ensure_loaded(
        &self,
        id: &ArchiveSelectionId,
        expected: &str,
        active: &str,
    ) -> Result<(), ArchiveSelectionError> {
        require_account(expected, active)?;
        let Some(store) = self.store.as_ref() else {
            return Ok(());
        };
        {
            let registry = self.registry.lock().map_err(|_| registry_unavailable())?;
            if registry.selections.contains_key(id.as_str())
                || registry
                    .tombstones
                    .iter()
                    .any(|value| value.id == id.as_str())
            {
                return Ok(());
            }
        }
        let Some(record) = store
            .get(id.as_str(), expected)
            .await
            .map_err(store_error)?
        else {
            return Ok(());
        };
        let filename =
            SafeArchiveFilename::parse(&record.filename).map_err(|_| registry_unavailable())?;
        let identity = FileIdentity::from_stored(&record.identity);
        let checked = tokio::task::spawn_blocking({
            let path = record.source_path.clone();
            let identity = identity.clone();
            let id = id.clone();
            move || restat_source(&path, &identity, &id)
        })
        .await
        .map_err(|_| registry_unavailable())?;
        if let Err(error) = checked {
            if source_gone(&error) {
                self.forget_stored(id, expected).await;
            }
            return Err(error);
        }
        let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
        registry
            .selections
            .entry(id.as_str().to_owned())
            .or_insert_with(|| Selection {
                publisher: record.publisher_npub,
                source_path: record.source_path,
                source_identity: identity,
                filename,
                last_access: Instant::now(),
                generation: 0,
                in_progress: false,
                publication_token: None,
                ready: None,
                staged: None,
            });
        Ok(())
    }

    async fn forget_stored(&self, id: &ArchiveSelectionId, publisher: &str) {
        if let Some(store) = self.store.as_ref() {
            if store.remove(id.as_str(), publisher).await.is_err() {
                tracing::warn!(name: "archive.selection.forget.failed", "a finished build selection could not be removed from storage");
            }
        }
    }

    pub async fn inspect(
        &self,
        request: InspectArchiveRequest,
        active: &str,
        account_check: AccountCheck,
    ) -> Result<InspectArchiveResponse, ArchiveSelectionError> {
        let id = request.selection_id.clone();
        self.ensure_loaded(&id, &request.expected_publisher_npub, active)
            .await?;
        let (generation, selection, cached, source) = {
            let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
            let entry = bound(&mut registry, &id, &request.expected_publisher_npub, active)?;
            if entry.in_progress || entry.publication_token.is_some() {
                return Err(ArchiveSelectionError::Busy {
                    request_id: request.request_id,
                });
            }
            let cached = entry.ready.clone();
            entry.in_progress = true;
            (
                entry.generation,
                selection_dto(&id, entry),
                cached,
                (entry.source_path.clone(), entry.source_identity.clone()),
            )
        };
        let _operation = OperationGuard {
            registry: Arc::clone(&self.registry),
            id: id.as_str().to_owned(),
        };
        let work = async {
            if let Some(ready) = cached {
                let checked_id = id.clone();
                tokio::task::spawn_blocking(move || {
                    restat_source(&source.0, &source.1, &checked_id)
                })
                .await
                .map_err(|_| registry_unavailable())??;
                let active_after_work = (account_check)().await?;
                require_account(&request.expected_publisher_npub, &active_after_work)?;
                return Ok((ready.summary.clone(), None, active_after_work));
            }
            // Read in place: the picked file is only opened, never copied.
            let checked_id = id.clone();
            let (format, inspection) = tokio::task::spawn_blocking(move || {
                let file = open_matching(&source.0, &source.1, &checked_id)?;
                let result = inspect_detected_archive(file).map_err(map_detect)?;
                restat_source(&source.0, &source.1, &checked_id)?;
                Ok(result)
            })
            .await
            .map_err(|_| registry_unavailable())??;
            let active_after_work = (account_check)().await?;
            require_account(&request.expected_publisher_npub, &active_after_work)?;
            let ready = build_ready(selection, format, request.expected_format, inspection);
            Ok((ready.summary.clone(), Some(ready), active_after_work))
        }
        .await;
        let (summary, result, active_after_work) = work?;
        let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
        let entry = bound(
            &mut registry,
            &id,
            &active_after_work,
            &request.expected_publisher_npub,
        )?;
        if entry.generation != generation {
            return Err(unknown(id));
        }
        if let Some(ready) = result {
            entry.ready = Some(Arc::new(ready));
        }
        Ok(InspectArchiveResponse {
            summary: entry.ready.as_ref().map_or(summary, |v| v.summary.clone()),
        })
    }

    /// [`Self::hash_with_progress`] without a progress listener.
    #[cfg(test)]
    pub async fn hash(
        &self,
        request: HashSelectedArchiveRequest,
        active: &str,
        account_check: AccountCheck,
    ) -> Result<HashSelectedArchiveResponse, ArchiveSelectionError> {
        self.hash_with_progress(request, active, account_check, Arc::new(|_| {}))
            .await
    }

    /// Prepares a picked build for publishing, reporting byte progress.
    pub async fn hash_with_progress(
        &self,
        request: HashSelectedArchiveRequest,
        active: &str,
        account_check: AccountCheck,
        progress: PrepareProgress,
    ) -> Result<HashSelectedArchiveResponse, ArchiveSelectionError> {
        let id = request.selection_id.clone();
        self.ensure_loaded(&id, &request.expected_publisher_npub, active)
            .await?;
        let (generation, source, staged, ready) = {
            let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
            let entry = bound(&mut registry, &id, &request.expected_publisher_npub, active)?;
            if entry.in_progress || entry.publication_token.is_some() {
                return Err(ArchiveSelectionError::Busy {
                    request_id: request.request_id,
                });
            }
            // Only an inspected archive without blocking hazards is staged.
            let ready = entry.ready.clone().ok_or_else(registry_unavailable)?;
            if ready.summary.blocking_hazards {
                return Err(ArchiveSelectionError::BlockingHazards {
                    counts: ready.summary.counts.hazards.clone(),
                });
            }
            entry.in_progress = true;
            (
                entry.generation,
                (entry.source_path.clone(), entry.source_identity.clone()),
                entry
                    .staged
                    .as_ref()
                    .map(|staged| (Arc::clone(&staged.file), staged.digest.clone())),
                ready,
            )
        };
        let _operation = OperationGuard {
            registry: Arc::clone(&self.registry),
            id: id.as_str().to_owned(),
        };
        let work = async {
            if let Some((file, digest)) = staged {
                // Already staged: the copy must be intact and the picked
                // file must not have been rebuilt since.
                let reporter =
                    ProgressReporter::new(Arc::clone(&progress), id.clone(), source.1.size);
                verify_staged_copy(file, &digest, reporter).await?;
                let checked_id = id.clone();
                tokio::task::spawn_blocking(move || {
                    restat_source(&source.0, &source.1, &checked_id)
                })
                .await
                .map_err(|_| registry_unavailable())??;
                let active_after_work = (account_check)().await?;
                require_account(&request.expected_publisher_npub, &active_after_work)?;
                return Ok((digest, None, active_after_work));
            }
            let staging = Arc::clone(&self.staging_dir);
            let checked_id = id.clone();
            let progress = Arc::clone(&progress);
            let copy = tokio::task::spawn_blocking(move || {
                stage_inspected(
                    &source.0,
                    &source.1,
                    &checked_id,
                    &staging,
                    &ready,
                    progress,
                )
            })
            .await
            .map_err(|_| registry_unavailable())??;
            let account = async {
                let active_after_work = (account_check)().await?;
                require_account(&request.expected_publisher_npub, &active_after_work)?;
                Ok(active_after_work)
            }
            .await;
            match account {
                Ok(active_after_work) => Ok((copy.digest.clone(), Some(copy), active_after_work)),
                Err(error) => {
                    best_effort_delete(copy.path).await;
                    Err(error)
                }
            }
        }
        .await;
        let (digest, copy, active_after_work) = work?;
        let stale_copy = {
            let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
            match bound(
                &mut registry,
                &id,
                &active_after_work,
                &request.expected_publisher_npub,
            ) {
                Ok(entry) if entry.generation == generation => {
                    if let Some(copy) = copy {
                        if let Some(previous) = entry.staged.replace(copy) {
                            delete_paths_async(vec![previous.path]);
                        }
                    }
                    None
                }
                Ok(_) => Some((copy, unknown(id.clone()))),
                Err(error) => Some((copy, error)),
            }
        };
        if let Some((copy, error)) = stale_copy {
            if let Some(copy) = copy {
                best_effort_delete(copy.path).await;
            }
            return Err(error);
        }
        Ok(HashSelectedArchiveResponse {
            selection_id: id,
            sha256: digest,
        })
    }

    pub async fn query_files(
        &self,
        r: QueryArchiveFilesRequest,
        active: &str,
    ) -> Result<QueryArchiveFilesResponse, ArchiveSelectionError> {
        let page = validate_page(r.page)?;
        let ready = self
            .ready(&r.selection_id, &r.expected_publisher_npub, active)
            .await?;
        Ok(QueryArchiveFilesResponse {
            page: page_filter(&ready.files, r.search.as_str(), page, |v| v.path.as_str())?,
        })
    }
    pub async fn query_working_directories(
        &self,
        r: QueryArchiveWorkingDirectoriesRequest,
        active: &str,
    ) -> Result<QueryArchiveWorkingDirectoriesResponse, ArchiveSelectionError> {
        let page = validate_page(r.page)?;
        let ready = self
            .ready(&r.selection_id, &r.expected_publisher_npub, active)
            .await?;
        Ok(QueryArchiveWorkingDirectoriesResponse {
            page: page_filter(&ready.directories, r.search.as_str(), page, |v| {
                v.directory.as_str()
            })?,
        })
    }
    pub async fn query_candidates(
        &self,
        r: QueryArchiveCandidatesRequest,
        active: &str,
    ) -> Result<QueryArchiveCandidatesResponse, ArchiveSelectionError> {
        let page = validate_page(r.page)?;
        let platform = canonical_platform(&r.platform)?;
        let ready = self
            .ready(&r.selection_id, &r.expected_publisher_npub, active)
            .await?;
        let key = format!("{}-{}", platform.os, platform.arch);
        let values = ready.candidates.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        Ok(QueryArchiveCandidatesResponse {
            page: page_filter(values, r.search.as_str(), page, |v| v.path.as_str())?,
        })
    }
    pub async fn query_hazards(
        &self,
        r: QueryArchiveHazardsRequest,
        active: &str,
    ) -> Result<QueryArchiveHazardsResponse, ArchiveSelectionError> {
        let page = validate_page(r.page)?;
        let ready = self
            .ready(&r.selection_id, &r.expected_publisher_npub, active)
            .await?;
        Ok(QueryArchiveHazardsResponse {
            page: page_all(
                ready
                    .hazards
                    .get(&r.category)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                page,
            )?,
        })
    }
    pub async fn query_warnings(
        &self,
        r: QueryArchiveWarningsRequest,
        active: &str,
    ) -> Result<QueryArchiveWarningsResponse, ArchiveSelectionError> {
        let page = validate_page(r.page)?;
        let ready = self
            .ready(&r.selection_id, &r.expected_publisher_npub, active)
            .await?;
        Ok(QueryArchiveWarningsResponse {
            page: page_all(
                ready
                    .warnings
                    .get(&r.category)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                page,
            )?,
        })
    }

    pub async fn discard(
        &self,
        r: DiscardArchiveSelectionRequest,
        active: &str,
    ) -> Result<DiscardArchiveSelectionResponse, ArchiveSelectionError> {
        require_account(&r.expected_publisher_npub, active)?;
        let value = {
            let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
            if registry.selections.contains_key(r.selection_id.as_str()) {
                let entry = bound(
                    &mut registry,
                    &r.selection_id,
                    &r.expected_publisher_npub,
                    active,
                )?;
                if entry.in_progress || entry.publication_token.is_some() {
                    return Err(ArchiveSelectionError::Busy {
                        request_id: r.request_id,
                    });
                }
                let value = registry.selections.remove(r.selection_id.as_str());
                if let Some(value) = value.as_ref() {
                    tombstone(
                        &mut registry,
                        r.selection_id.as_str().to_owned(),
                        value.publisher.clone(),
                        TombstoneState::Discarded,
                    );
                }
                value
            } else {
                None
            }
        };
        // A stored selection that was never reloaded is discarded too.
        let stored = match self.store.as_ref() {
            Some(store) => store
                .remove(r.selection_id.as_str(), &r.expected_publisher_npub)
                .await
                .map_err(store_error)?,
            None => false,
        };
        match value {
            Some(value) => {
                if let Some(staged) = value.staged {
                    best_effort_delete(staged.path).await;
                }
            }
            None if stored => {
                let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
                tombstone(
                    &mut registry,
                    r.selection_id.as_str().to_owned(),
                    r.expected_publisher_npub.clone(),
                    TombstoneState::Discarded,
                );
            }
            None => {
                // Unknown, expired or already discarded: report which.
                let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
                bound(
                    &mut registry,
                    &r.selection_id,
                    &r.expected_publisher_npub,
                    active,
                )?;
            }
        }
        Ok(DiscardArchiveSelectionResponse {
            selection_id: r.selection_id,
            discarded: true,
        })
    }

    pub async fn publication_lease(
        &self,
        reference: &BuildSelectionRef,
        expected: &str,
        active: &str,
        account_check: AccountCheck,
    ) -> Result<PublicationLease, ArchiveSelectionError> {
        let token = Uuid::new_v4();
        self.ensure_loaded(&reference.selection_id, expected, active)
            .await?;
        let (file, generation, file_size, path, staged_identity) = {
            let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
            let entry = bound(&mut registry, &reference.selection_id, expected, active)?;
            if entry.in_progress || entry.publication_token.is_some() {
                let request_id = ArchiveRequestId::parse(&Uuid::new_v4().to_string())
                    .map_err(|_| registry_unavailable())?;
                return Err(ArchiveSelectionError::Busy { request_id });
            }
            let ready = entry.ready.as_ref().ok_or_else(registry_unavailable)?;
            if ready.summary.blocking_hazards {
                return Err(ArchiveSelectionError::BlockingHazards {
                    counts: ready.summary.counts.hazards.clone(),
                });
            }
            let staged = entry
                .staged
                .as_ref()
                .ok_or_else(|| ArchiveSelectionError::Handle {
                    selection_id: reference.selection_id.clone(),
                    failure: ArchiveHandleFailure::MissingStaging,
                })?;
            if staged.digest != reference.sha256 {
                return Err(ArchiveSelectionError::DigestMismatch {
                    expected: reference.sha256.clone(),
                    actual: staged.digest.clone(),
                });
            }
            let staged = (
                Arc::clone(&staged.file),
                staged.path.clone(),
                staged.identity.clone(),
            );
            entry.publication_token = Some(token);
            (
                staged.0,
                entry.generation,
                entry.source_identity.size,
                staged.1,
                staged.2,
            )
        };
        let reservation = PublicationReservationGuard {
            registry: Arc::clone(&self.registry),
            id: reference.selection_id.as_str().to_owned(),
            token,
            held: true,
        };
        // The copy was hashed moments ago while being prepared; the full
        // re-hash happens once, before the listing is signed.
        let checked_id = reference.selection_id.clone();
        tokio::task::spawn_blocking(move || {
            check_staged(&file, &path, &staged_identity, &checked_id)
        })
        .await
        .map_err(|_| registry_unavailable())??;
        let active_after_work = (account_check)().await?;
        require_account(expected, &active_after_work)?;
        {
            let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
            let entry = bound(
                &mut registry,
                &reference.selection_id,
                expected,
                &active_after_work,
            )?;
            if entry.generation != generation || entry.publication_token != Some(token) {
                return Err(unknown(reference.selection_id.clone()));
            }
        }
        reservation.transfer();
        Ok(PublicationLease {
            service: self.clone(),
            id: reference.selection_id.clone(),
            token,
            digest: reference.sha256.clone(),
            file_size,
            released: false,
        })
    }

    async fn ready(
        &self,
        id: &ArchiveSelectionId,
        expected: &str,
        active: &str,
    ) -> Result<Arc<ReadySnapshot>, ArchiveSelectionError> {
        self.ensure_loaded(id, expected, active).await?;
        let ready = {
            let mut registry = self.registry.lock().map_err(|_| registry_unavailable())?;
            let entry = bound(&mut registry, id, expected, active)?;
            entry.ready.clone().ok_or_else(registry_unavailable)?
        };
        Ok(ready)
    }
    /// Ends a published selection: its publisher and staged copy, if any.
    fn remove_selection_sync(
        &self,
        id: &ArchiveSelectionId,
        token: Uuid,
    ) -> Option<(String, Option<PathBuf>)> {
        let mut registry = self.registry.lock().ok()?;
        let entry = registry.selections.get(id.as_str())?;
        if entry.publication_token != Some(token) {
            return None;
        }
        let value = registry.selections.remove(id.as_str())?;
        tombstone(
            &mut registry,
            id.as_str().to_owned(),
            value.publisher.clone(),
            TombstoneState::Discarded,
        );
        Some((value.publisher, value.staged.map(|staged| staged.path)))
    }
    async fn prune_expired(&self) {
        let paths = self
            .registry
            .lock()
            .map(|mut registry| prune_locked(&mut registry, Instant::now()))
            .unwrap_or_default();
        delete_paths_await(paths).await;
    }
    fn private_lease_file(
        &self,
        lease: &PublicationLease,
    ) -> Result<(Arc<File>, SafeArchiveFilename), ArchiveSelectionError> {
        let registry = self.registry.lock().map_err(|_| registry_unavailable())?;
        let entry = registry
            .selections
            .get(lease.id.as_str())
            .ok_or_else(|| unknown(lease.id.clone()))?;
        let staged = entry
            .staged
            .as_ref()
            .filter(|staged| staged.digest == lease.digest)
            .ok_or_else(|| unknown(lease.id.clone()))?;
        if entry.publication_token != Some(lease.token) {
            return Err(unknown(lease.id.clone()));
        }
        Ok((Arc::clone(&staged.file), entry.filename.clone()))
    }
    fn private_lease_identity(
        &self,
        lease: &PublicationLease,
    ) -> Result<(Arc<File>, PathBuf, FileIdentity), ArchiveSelectionError> {
        let registry = self.registry.lock().map_err(|_| registry_unavailable())?;
        let entry = registry
            .selections
            .get(lease.id.as_str())
            .ok_or_else(|| unknown(lease.id.clone()))?;
        let staged = entry
            .staged
            .as_ref()
            .filter(|staged| staged.digest == lease.digest)
            .ok_or_else(|| unknown(lease.id.clone()))?;
        if entry.publication_token != Some(lease.token) {
            return Err(unknown(lease.id.clone()));
        }
        Ok((
            Arc::clone(&staged.file),
            staged.path.clone(),
            staged.identity.clone(),
        ))
    }
    async fn verify_lease_digest(
        &self,
        lease: &PublicationLease,
    ) -> Result<(), ArchiveSelectionError> {
        let (file, _) = self.private_lease_file(lease)?;
        verify_file_digest(file, &lease.digest).await
    }
}

/// The picked file's canonical location and identity. Nothing is read.
fn open_source(source: &Path) -> Result<(PathBuf, FileIdentity), ArchiveSelectionError> {
    let canonical = std::fs::canonicalize(source)
        .map_err(|_| storage(ArchiveStorageOperation::Canonicalize))?;
    let input = File::open(&canonical).map_err(|_| storage(ArchiveStorageOperation::Open))?;
    let metadata = input
        .metadata()
        .map_err(|_| storage(ArchiveStorageOperation::Metadata))?;
    if !metadata.is_file() {
        return Err(ArchiveSelectionError::NonRegularFile);
    }
    Ok((canonical, FileIdentity::new(&metadata)))
}

/// Opens the picked file, only if it is still the one that was selected.
/// The check uses the opened handle, so a swap after the check can't slip in.
fn open_matching(
    path: &Path,
    identity: &FileIdentity,
    id: &ArchiveSelectionId,
) -> Result<File, ArchiveSelectionError> {
    let file = File::open(path).map_err(|error| source_error(&error, id))?;
    let metadata = file
        .metadata()
        .map_err(|_| storage(ArchiveStorageOperation::Metadata))?;
    if !metadata.is_file() {
        return Err(ArchiveSelectionError::NonRegularFile);
    }
    identity.check(&FileIdentity::new(&metadata))?;
    Ok(file)
}

/// Whether the picked file is still where it was and unchanged.
fn restat_source(
    path: &Path,
    identity: &FileIdentity,
    id: &ArchiveSelectionId,
) -> Result<(), ArchiveSelectionError> {
    let metadata = std::fs::metadata(path).map_err(|error| source_error(&error, id))?;
    if !metadata.is_file() {
        return Err(ArchiveSelectionError::NonRegularFile);
    }
    identity.check(&FileIdentity::new(&metadata))
}

fn source_error(error: &std::io::Error, id: &ArchiveSelectionId) -> ArchiveSelectionError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ArchiveSelectionError::Handle {
            selection_id: id.clone(),
            failure: ArchiveHandleFailure::SourceMissing,
        }
    } else {
        storage(ArchiveStorageOperation::Metadata)
    }
}

/// The picked file is gone or is no longer the selected one; the selection
/// can never become valid again.
fn source_gone(error: &ArchiveSelectionError) -> bool {
    matches!(
        error,
        ArchiveSelectionError::Handle {
            failure: ArchiveHandleFailure::SourceMissing,
            ..
        } | ArchiveSelectionError::Mutation { .. }
            | ArchiveSelectionError::NonRegularFile
    )
}

fn store_error(error: StoreError) -> ArchiveSelectionError {
    match error {
        StoreError::UnsupportedPath => storage(ArchiveStorageOperation::Canonicalize),
        StoreError::InvalidRecord | StoreError::Storage => registry_unavailable(),
    }
}

/// Copies the inspected archive into private staging and hashes the copy,
/// which is what gets uploaded. The picked file must be unchanged before and
/// after the copy, and the copy must hold the contents that were inspected.
fn stage_inspected(
    source: &Path,
    identity: &FileIdentity,
    id: &ArchiveSelectionId,
    staging: &Path,
    inspected: &ReadySnapshot,
    progress: PrepareProgress,
) -> Result<StagedCopy, ArchiveSelectionError> {
    let mut reporter = ProgressReporter::new(progress, id.clone(), identity.size);
    let (path, file, digest, staged_identity) =
        copy_to_staging(source, identity, id, staging, &mut reporter)?;
    let matches = (|| {
        let mut reader = file
            .try_clone()
            .map_err(|_| storage(ArchiveStorageOperation::Open))?;
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|_| storage(ArchiveStorageOperation::Seek))?;
        reporter.report(ArchivePreparePhase::Verifying, 0);
        let mut reader = ProgressReader {
            inner: reader,
            position: 0,
            furthest: 0,
            reporter: &mut reporter,
        };
        let (format, inspection) = inspect_detected_archive(&mut reader).map_err(map_detect)?;
        // ZIP checks read only part of the copy; the phase is done either way.
        reporter.report(ArchivePreparePhase::Verifying, identity.size);
        Ok::<_, ArchiveSelectionError>(same_contents(inspected, &format, &inspection))
    })();
    match matches {
        Ok(true) => Ok(StagedCopy {
            path,
            file: Arc::new(file),
            digest,
            identity: staged_identity,
        }),
        Ok(false) => {
            let _ = std::fs::remove_file(&path);
            Err(ArchiveSelectionError::Mutation {
                failure: ArchiveMutationFailure::IdentityChanged,
            })
        }
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            Err(error)
        }
    }
}

/// Whether a fresh inspection describes the archive that was inspected.
fn same_contents(
    inspected: &ReadySnapshot,
    format: &PackageFormat,
    inspection: &ArchiveInspection,
) -> bool {
    &inspected.summary.detected_format == format
        && inspected.files == selectable_files(inspection)
        && inspected.directories == selectable_directories(inspection)
        && inspected.summary.counts.hazards == hazard_counts(&map_hazards(inspection))
}

fn copy_to_staging(
    source: &Path,
    identity: &FileIdentity,
    id: &ArchiveSelectionId,
    staging: &Path,
    reporter: &mut ProgressReporter,
) -> Result<(PathBuf, File, Sha256Digest, FileIdentity), ArchiveSelectionError> {
    let mut input = open_matching(source, identity, id)?;
    let before = input
        .metadata()
        .map_err(|_| storage(ArchiveStorageOperation::Metadata))?;
    preflight_storage(staging, before.len())?;
    let path = staging.join(format!("{STAGED_PREFIX}{}{STAGED_SUFFIX}", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).read(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options
        .open(&path)
        .map_err(|error| copy_error(error, before.len(), staging))?;
    // One pass: the bytes written to the copy are the bytes hashed.
    reporter.report(ArchivePreparePhase::Copying, 0);
    let mut hashing = HashingWriter {
        inner: &mut output,
        hasher: Sha256::new(),
        written: 0,
        reporter,
    };
    let copied = match std::io::copy(&mut input, &mut hashing) {
        Ok(v) => v,
        Err(error) => {
            let mapped = copy_error(error, before.len(), staging);
            let _ = std::fs::remove_file(&path);
            return Err(mapped);
        }
    };
    let digest = format!("{:x}", hashing.hasher.finalize());
    output
        .flush()
        .and_then(|_| output.sync_all())
        .map_err(|error| {
            let mapped = copy_error(error, before.len(), staging);
            let _ = std::fs::remove_file(&path);
            mapped
        })?;
    drop(input);
    let checked = if copied == identity.size {
        restat_source(source, identity, id)
    } else {
        Err(ArchiveSelectionError::Mutation {
            failure: ArchiveMutationFailure::SizeChanged {
                selected: identity.size,
                actual: copied,
            },
        })
    };
    let finished = checked
        .and_then(|()| Sha256Digest::parse(&digest).map_err(|_| registry_unavailable()))
        .and_then(|digest| {
            output
                .seek(SeekFrom::Start(0))
                .map_err(|_| storage(ArchiveStorageOperation::Seek))?;
            Ok(digest)
        });
    match finished {
        Ok(digest) => match output.metadata() {
            Ok(metadata) => Ok((path, output, digest, FileIdentity::new(&metadata))),
            Err(_) => {
                let _ = std::fs::remove_file(&path);
                Err(storage(ArchiveStorageOperation::Metadata))
            }
        },
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            Err(error)
        }
    }
}

struct HashingWriter<'a> {
    inner: &'a mut File,
    hasher: Sha256,
    written: u64,
    reporter: &'a mut ProgressReporter,
}

impl Write for HashingWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.written = self.written.saturating_add(written as u64);
        self.reporter
            .report(ArchivePreparePhase::Copying, self.written);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn preflight_storage(staging: &Path, size: u64) -> Result<(), ArchiveSelectionError> {
    let required = size.saturating_add(STORAGE_MARGIN);
    let disks = Disks::new_with_refreshed_list();
    let found = disks
        .list()
        .iter()
        .filter(|disk| staging.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().components().count());
    if let Some(disk) = found {
        let available = disk.available_space();
        if available < required {
            return Err(ArchiveSelectionError::InsufficientStorage {
                required,
                available,
            });
        }
    } else {
        tracing::warn!(name: "archive.staging.mount.unmatched", "archive staging mount was not reported; proceeding without preflight");
    }
    Ok(())
}
fn copy_error(error: std::io::Error, size: u64, staging: &Path) -> ArchiveSelectionError {
    if matches!(error.raw_os_error(), Some(28 | 112)) {
        let available = Disks::new_with_refreshed_list()
            .list()
            .iter()
            .filter(|d| staging.starts_with(d.mount_point()))
            .max_by_key(|d| d.mount_point().components().count())
            .map_or(0, |d| d.available_space());
        ArchiveSelectionError::InsufficientStorage {
            required: size.saturating_add(STORAGE_MARGIN),
            available,
        }
    } else {
        storage(ArchiveStorageOperation::CopySource)
    }
}
fn initialize_session(root: &Path) -> Result<(PathBuf, File), ArchiveSelectionError> {
    std::fs::create_dir_all(root)
        .map_err(|_| storage(ArchiveStorageOperation::CreateStagingDirectory))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| storage(ArchiveStorageOperation::CreateStagingDirectory))?;
    }
    let root =
        std::fs::canonicalize(root).map_err(|_| storage(ArchiveStorageOperation::Canonicalize))?;
    let cleanup_path = root.join(ROOT_CLEANUP_LOCK_NAME);
    if cleanup_path
        .symlink_metadata()
        .is_ok_and(|metadata| !metadata.file_type().is_file())
    {
        return Err(storage(ArchiveStorageOperation::StartupCleanup));
    }
    let cleanup_lock = open_private_file(&cleanup_path, false)?;
    cleanup_lock
        .lock()
        .map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?;
    sweep_orphans(&root)?;

    for _ in 0..16 {
        let session_dir = root.join(format!("{SESSION_PREFIX}{}", Uuid::new_v4()));
        match std::fs::create_dir(&session_dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                return Err(storage(ArchiveStorageOperation::CreateStagingDirectory));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o700))
                .is_err()
            {
                let _ = std::fs::remove_dir(&session_dir);
                return Err(storage(ArchiveStorageOperation::CreateStagingDirectory));
            }
        }
        let lock_path = session_dir.join(SESSION_LOCK_NAME);
        let session_lock = match open_private_file(&lock_path, true) {
            Ok(file) => file,
            Err(error) => {
                let _ = std::fs::remove_file(&lock_path);
                let _ = std::fs::remove_dir(&session_dir);
                return Err(error);
            }
        };
        if session_lock.lock().is_err() {
            let _ = std::fs::remove_file(&lock_path);
            let _ = std::fs::remove_dir(&session_dir);
            return Err(storage(ArchiveStorageOperation::StartupCleanup));
        }
        return Ok((session_dir, session_lock));
    }
    Err(storage(ArchiveStorageOperation::CreateStagingDirectory))
}

fn open_private_file(path: &Path, create_new: bool) -> Result<File, ArchiveSelectionError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?;
    }
    Ok(file)
}

fn valid_session_name(name: &str) -> bool {
    name.strip_prefix(SESSION_PREFIX)
        .and_then(|value| Uuid::parse_str(value).ok().map(|uuid| (value, uuid)))
        .is_some_and(|(value, uuid)| value == uuid.to_string())
}

fn sweep_orphans(root: &Path) -> Result<(), ArchiveSelectionError> {
    for item in
        std::fs::read_dir(root).map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?
    {
        let item = item.map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?;
        let file_type = item
            .file_type()
            .map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?;
        let name = item.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if file_type.is_file() && owned_name(name) {
            remove_file_benign(&item.path())?;
            continue;
        }
        if !file_type.is_dir() || !valid_session_name(name) {
            continue;
        }
        let lock_path = item.path().join(SESSION_LOCK_NAME);
        let lock_metadata = match std::fs::symlink_metadata(&lock_path) {
            Ok(metadata) if metadata.file_type().is_file() => metadata,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(storage(ArchiveStorageOperation::StartupCleanup)),
        };
        let _ = lock_metadata;
        let session_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?;
        match session_lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => continue,
            Err(std::fs::TryLockError::Error(_)) => {
                return Err(storage(ArchiveStorageOperation::StartupCleanup));
            }
        }
        for child in std::fs::read_dir(item.path())
            .map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?
        {
            let child = child.map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?;
            let child_type = child
                .file_type()
                .map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?;
            let child_name = child.file_name();
            if child_type.is_file() && child_name.to_str().is_some_and(|value| owned_name(value)) {
                remove_file_benign(&child.path())?;
            }
        }
        let has_preserved_entries = std::fs::read_dir(item.path())
            .map_err(|_| storage(ArchiveStorageOperation::StartupCleanup))?
            .filter_map(Result::ok)
            .any(|child| child.file_name() != SESSION_LOCK_NAME);
        if !has_preserved_entries {
            drop(session_lock);
            remove_file_benign(&lock_path)?;
            match std::fs::remove_dir(item.path()) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(_) => return Err(storage(ArchiveStorageOperation::StartupCleanup)),
            }
        }
    }
    Ok(())
}
fn owned_name(name: &str) -> bool {
    name.strip_prefix(STAGED_PREFIX)
        .and_then(|value| value.strip_suffix(STAGED_SUFFIX))
        .and_then(|value| Uuid::parse_str(value).ok().map(|uuid| (value, uuid)))
        .is_some_and(|(value, uuid)| value == uuid.to_string())
}
fn remove_file_benign(path: &Path) -> Result<(), ArchiveSelectionError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(storage(ArchiveStorageOperation::StartupCleanup)),
    }
}

fn delete_paths(paths: Vec<PathBuf>) {
    for path in paths {
        if let Err(error) = std::fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(name: "archive.staging.cleanup.failed", "failed to remove owned staged archive");
            }
        }
    }
}
fn delete_paths_async(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    tauri::async_runtime::spawn_blocking(move || delete_paths(paths));
}
async fn delete_paths_await(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    if tokio::task::spawn_blocking(move || delete_paths(paths))
        .await
        .is_err()
    {
        tracing::warn!(name: "archive.staging.cleanup.failed", "staged archive cleanup task failed");
    }
}
async fn best_effort_delete(path: PathBuf) {
    let failed = tokio::task::spawn_blocking(move || match std::fs::remove_file(path) {
        Ok(()) => false,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    })
    .await
    .unwrap_or(true);
    if failed {
        tracing::warn!(name: "archive.staging.cleanup.failed", "failed to remove owned staged archive");
    }
}
fn verify_digest_text(text: String, expected: &Sha256Digest) -> Result<(), ArchiveSelectionError> {
    let actual = Sha256Digest::parse(&text).map_err(|_| registry_unavailable())?;
    if &actual == expected {
        Ok(())
    } else {
        Err(ArchiveSelectionError::DigestMismatch {
            expected: expected.clone(),
            actual,
        })
    }
}
async fn verify_file_digest(
    file: Arc<File>,
    expected: &Sha256Digest,
) -> Result<(), ArchiveSelectionError> {
    let expected = expected.clone();
    tokio::task::spawn_blocking(move || {
        let mut file = file
            .try_clone()
            .map_err(|_| storage(ArchiveStorageOperation::Open))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|_| storage(ArchiveStorageOperation::Seek))?;
        verify_digest_text(hash_reader(&mut file)?, &expected)
    })
    .await
    .map_err(|_| registry_unavailable())?
}

/// Whether a staged copy is still the file that was hashed: present at its
/// path (an open handle must not hide a deleted copy), and with the identity
/// it had when written, both through the held handle and the path.
fn check_staged(
    file: &File,
    path: &Path,
    identity: &FileIdentity,
    id: &ArchiveSelectionId,
) -> Result<(), ArchiveSelectionError> {
    let on_disk = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ArchiveSelectionError::Handle {
                selection_id: id.clone(),
                failure: ArchiveHandleFailure::MissingStaging,
            })
        }
        Err(_) => return Err(storage(ArchiveStorageOperation::Metadata)),
    };
    if !on_disk.file_type().is_file() {
        return Err(ArchiveSelectionError::NonRegularFile);
    }
    identity.check(&FileIdentity::new(&on_disk))?;
    let held = file
        .metadata()
        .map_err(|_| storage(ArchiveStorageOperation::Metadata))?;
    identity.check(&FileIdentity::new(&held))
}

/// Re-hashes a staged copy against its recorded digest, reporting progress.
async fn verify_staged_copy(
    file: Arc<File>,
    expected: &Sha256Digest,
    mut reporter: ProgressReporter,
) -> Result<(), ArchiveSelectionError> {
    let expected = expected.clone();
    tokio::task::spawn_blocking(move || {
        let mut file = file
            .try_clone()
            .map_err(|_| storage(ArchiveStorageOperation::Open))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|_| storage(ArchiveStorageOperation::Seek))?;
        reporter.report(ArchivePreparePhase::Verifying, 0);
        let mut reader = ProgressReader {
            inner: file,
            position: 0,
            furthest: 0,
            reporter: &mut reporter,
        };
        let mut hasher = Sha256::new();
        std::io::copy(&mut reader, &mut hasher)
            .map_err(|_| storage(ArchiveStorageOperation::Read))?;
        verify_digest_text(format!("{:x}", hasher.finalize()), &expected)
    })
    .await
    .map_err(|_| registry_unavailable())?
}

/// Releases what idle selections hold. A stored selection stays selected and
/// only drops its staged copy; a session-only one expires.
fn prune_locked(registry: &mut Registry, now: Instant) -> Vec<PathBuf> {
    if registry.persistent {
        return registry
            .selections
            .values_mut()
            .filter(|value| idle_expired(value, now))
            .filter_map(|value| value.staged.take().map(|staged| staged.path))
            .collect();
    }
    let ids = registry
        .selections
        .iter()
        .filter(|(_, value)| idle_expired(value, now))
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    ids.into_iter()
        .filter_map(|id| {
            let value = registry.selections.remove(&id)?;
            tombstone(
                registry,
                id,
                value.publisher.clone(),
                TombstoneState::Expired,
            );
            value.staged.map(|staged| staged.path)
        })
        .collect()
}
fn idle_expired(selection: &Selection, now: Instant) -> bool {
    !selection.in_progress
        && selection.publication_token.is_none()
        && now.duration_since(selection.last_access) >= SELECTION_TTL
}

fn bound<'a>(
    registry: &'a mut Registry,
    id: &ArchiveSelectionId,
    expected: &str,
    active: &str,
) -> Result<&'a mut Selection, ArchiveSelectionError> {
    require_account(expected, active)?;
    let persistent = registry.persistent;
    if let Some(tombstone) = registry
        .tombstones
        .iter()
        .find(|value| value.id == id.as_str() && value.publisher == expected)
    {
        return match tombstone.state {
            TombstoneState::Expired => Err(ArchiveSelectionError::Expired {
                selection_id: id.clone(),
            }),
            TombstoneState::Discarded => Err(ArchiveSelectionError::Handle {
                selection_id: id.clone(),
                failure: ArchiveHandleFailure::Discarded,
            }),
        };
    }
    let value = registry
        .selections
        .get_mut(id.as_str())
        .ok_or_else(|| unknown(id.clone()))?;
    if value.publisher != expected {
        return Err(unknown(id.clone()));
    }
    let now = Instant::now();
    // Never refresh an expired token while waiting for physical cleanup. A
    // stored selection doesn't expire; idling only releases its staged copy.
    if !persistent && idle_expired(value, now) {
        return Err(ArchiveSelectionError::Expired {
            selection_id: id.clone(),
        });
    }
    value.last_access = now;
    Ok(value)
}
fn tombstone(registry: &mut Registry, id: String, publisher: String, state: TombstoneState) {
    registry.tombstones.push_back(Tombstone {
        id,
        publisher,
        state,
    });
    while registry.tombstones.len() > MAX_TOMBSTONES {
        registry.tombstones.pop_front();
    }
}
fn require_account(expected: &str, active: &str) -> Result<(), ArchiveSelectionError> {
    if expected == active {
        Ok(())
    } else {
        Err(account_mismatch())
    }
}
fn account_mismatch() -> ArchiveSelectionError {
    ArchiveSelectionError::Account {
        failure: ArchiveAccountFailure::AccountMismatch,
    }
}
fn selection_dto(id: &ArchiveSelectionId, value: &Selection) -> ArchiveFileSelection {
    ArchiveFileSelection {
        selection_id: id.clone(),
        safe_filename: value.filename.clone(),
        file_size: value.source_identity.size,
        expires_at_unix: unix_now().saturating_add(SELECTION_TTL.as_secs()),
    }
}

fn selectable_files(inspection: &ArchiveInspection) -> Vec<SelectableArchiveFile> {
    inspection
        .index
        .entries
        .iter()
        .filter(|v| matches!(v.kind, EntryKind::File))
        .filter_map(|v| {
            RelativePath::parse(&v.raw_path)
                .ok()
                .map(|path| SelectableArchiveFile {
                    path,
                    declared_size: v.declared_size,
                })
        })
        .collect()
}

fn selectable_directories(inspection: &ArchiveInspection) -> Vec<SelectableWorkingDirectory> {
    inspection
        .index
        .working_directories()
        .into_iter()
        .filter_map(|v| {
            WorkingDir::parse(&v)
                .ok()
                .map(|directory| SelectableWorkingDirectory { directory })
        })
        .collect()
}

fn build_ready(
    selection: ArchiveFileSelection,
    format: PackageFormat,
    expected: Option<PackageFormat>,
    inspection: ArchiveInspection,
) -> ReadySnapshot {
    let extension = extension_format(selection.safe_filename.as_str());
    let mismatch = (expected.as_ref().is_some_and(|v| v != &format)
        || extension.as_ref().is_some_and(|v| v != &format))
    .then(|| ExtensionMismatchWarningDetail {
        extension_format: extension.clone(),
        detected_format: format.clone(),
    });
    let files = selectable_files(&inspection);
    let directories = selectable_directories(&inspection);
    let hazards = map_hazards(&inspection);
    let warnings = map_warnings(&inspection, mismatch.clone());
    let hc = hazard_counts(&hazards);
    let wc = warning_counts(&warnings);
    let mut candidates = HashMap::new();
    for os in ["windows", "linux", "macos"] {
        for arch in ["x86_64", "aarch64"] {
            let platform = PlatformTarget {
                os: os.into(),
                arch: arch.into(),
            };
            candidates.insert(
                format!("{os}-{arch}"),
                detect_executable_candidates(&inspection.index, &platform)
                    .into_iter()
                    .map(map_candidate)
                    .collect(),
            );
        }
    }
    let counts = ArchiveInspectionCounts {
        logical_entries: inspection.index.entries.len() as u64
            + inspection.hazards.undecodable_paths.len() as u64,
        indexed_entries: inspection.index.entries.len() as u64,
        undecodable_entries: inspection.hazards.undecodable_paths.len() as u64,
        files: files.len() as u64,
        directory_entries: inspection
            .index
            .entries
            .iter()
            .filter(|v| matches!(v.kind, EntryKind::Directory))
            .count() as u64,
        symlinks: inspection.hazards.symlinks.len() as u64,
        hardlinks: inspection.hazards.hard_links.len() as u64,
        other_entry_kinds: inspection.hazards.other_entry_kinds.len() as u64,
        working_directories: directories.len() as u64,
        hazards: hc,
        warnings: wc,
    };
    ReadySnapshot {
        summary: ArchiveSelectionSummary {
            selection,
            detected_format: format,
            extension_format: extension,
            extension_mismatch_warning: mismatch,
            counts,
            blocking_hazards: !inspection.hazards.is_empty(),
        },
        inspection,
        files,
        directories,
        candidates,
        hazards,
        warnings,
    }
}

fn canonical_platform(value: &PlatformTarget) -> Result<PlatformTarget, ArchiveSelectionError> {
    let os = normalize_os(&value.os).ok_or_else(|| ArchiveSelectionError::InvalidPlatform {
        platform: value.clone(),
        failure: ArchivePlatformFailure::UnsupportedOs {
            os: safe(&value.os),
        },
    })?;
    let arch =
        normalize_arch(&value.arch).ok_or_else(|| ArchiveSelectionError::InvalidPlatform {
            platform: value.clone(),
            failure: ArchivePlatformFailure::UnsupportedArch {
                arch: safe(&value.arch),
            },
        })?;
    let canonical = PlatformTarget { os, arch };
    if &canonical != value {
        return Err(ArchiveSelectionError::InvalidPlatform {
            platform: value.clone(),
            failure: ArchivePlatformFailure::NonCanonical { canonical },
        });
    }
    Ok(canonical)
}
fn extension_format(v: &str) -> Option<PackageFormat> {
    let v = v.to_lowercase();
    if v.ends_with(".zip") {
        Some(PackageFormat::Zip)
    } else if v.ends_with(".tar.gz") || v.ends_with(".tgz") {
        Some(PackageFormat::TarGz)
    } else if v.ends_with(".tar.zst") || v.ends_with(".tzst") {
        Some(PackageFormat::TarZstd)
    } else {
        None
    }
}
fn validate_page(page: ArchivePageRequest) -> Result<ArchivePageRequest, ArchiveSelectionError> {
    page.validate()
        .map_err(|failure| ArchiveSelectionError::Pagination { failure })
}

fn page_filter<T: Clone, F: Fn(&T) -> &str>(
    items: &[T],
    search: &str,
    page: ArchivePageRequest,
    path: F,
) -> Result<ArchivePage<T>, ArchiveSelectionError> {
    let needle = search.to_lowercase();
    let values = items
        .iter()
        .filter(|v| path(v).to_lowercase().contains(&needle))
        .cloned()
        .collect::<Vec<_>>();
    page_all(&values, page)
}
fn page_all<T: Clone>(
    items: &[T],
    page: ArchivePageRequest,
) -> Result<ArchivePage<T>, ArchiveSelectionError> {
    let page = validate_page(page)?;
    let total = items.len() as u64;
    let offset = page.offset();
    if offset > total {
        return Err(ArchiveSelectionError::Pagination {
            failure: ArchivePaginationFailure::OffsetOutOfRange { offset, total },
        });
    }
    let start = offset as usize;
    let end = start.saturating_add(page.limit() as usize).min(items.len());
    Ok(ArchivePage {
        offset,
        total,
        next_offset: (end < items.len()).then_some(end as u64),
        items: items[start..end].to_vec(),
    })
}
fn hash_reader(file: &mut File) -> Result<String, ArchiveSelectionError> {
    file.seek(SeekFrom::Start(0))
        .map_err(|_| storage(ArchiveStorageOperation::Seek))?;
    let mut h = Sha256::new();
    let mut b = [0; 65536];
    loop {
        let n = file
            .read(&mut b)
            .map_err(|_| storage(ArchiveStorageOperation::Read))?;
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}
fn map_candidate(v: arcadestr_core::archive_inspection::ExecutableCandidate) -> ArchiveCandidate {
    ArchiveCandidate {
        path: v.path,
        confidence: match v.confidence {
            CandidateConfidence::High => ArchiveCandidateConfidence::High,
            CandidateConfidence::Medium => ArchiveCandidateConfidence::Medium,
            CandidateConfidence::Low => ArchiveCandidateConfidence::Low,
        },
        reason: match v.reason {
            CandidateReason::GodotPackageBesideBinary => {
                ArchiveCandidateReason::GodotPackageBesideBinary
            }
            CandidateReason::UnityDataDirectoryBesideBinary => {
                ArchiveCandidateReason::UnityDataDirectoryBesideBinary
            }
            CandidateReason::UnrealWin64Layout => ArchiveCandidateReason::UnrealWin64Layout,
            CandidateReason::WindowsExecutableExtension { archive_root } => {
                ArchiveCandidateReason::WindowsExecutableExtension { archive_root }
            }
            CandidateReason::UnixExecutableMode { archive_root } => {
                ArchiveCandidateReason::UnixExecutableMode { archive_root }
            }
        },
    }
}
fn map_hazards(i: &ArchiveInspection) -> HashMap<ArchiveHazardCategory, Vec<ArchiveHazardDetail>> {
    let h = &i.hazards;
    let mut m = HashMap::new();
    m.insert(
        ArchiveHazardCategory::PathRule,
        h.invalid_paths
            .iter()
            .map(|(p, e)| ArchiveHazardDetail::PathRule {
                display_path: safe(p),
                code: map_path(e),
            })
            .collect(),
    );
    m.insert(
        ArchiveHazardCategory::Symlink,
        h.symlinks
            .iter()
            .map(|p| ArchiveHazardDetail::Symlink {
                display_path: safe(p),
            })
            .collect(),
    );
    m.insert(
        ArchiveHazardCategory::Hardlink,
        h.hard_links
            .iter()
            .map(|p| ArchiveHazardDetail::Hardlink {
                display_path: safe(p),
            })
            .collect(),
    );
    m.insert(
        ArchiveHazardCategory::Collision,
        h.case_collisions
            .iter()
            .map(|p| ArchiveHazardDetail::Collision {
                display_paths: p.iter().map(|v| safe(v)).collect(),
            })
            .collect(),
    );
    m.insert(
        ArchiveHazardCategory::Other,
        h.other_entry_kinds
            .iter()
            .map(|p| ArchiveHazardDetail::Other {
                display_path: safe(p),
            })
            .collect(),
    );
    m.insert(
        ArchiveHazardCategory::Undecodable,
        h.undecodable_paths
            .iter()
            .map(|p| ArchiveHazardDetail::Undecodable {
                lossy: safe(&p.lossy),
                byte_length: p.bytes.len() as u64,
            })
            .collect(),
    );
    m.insert(
        ArchiveHazardCategory::TypeConflict,
        h.container_type_name_conflicts
            .iter()
            .map(|p| ArchiveHazardDetail::TypeConflict {
                display_path: safe(&p.entry),
                container_kind: match p.kind {
                    EntryKind::File => ArchiveEntryKind::File,
                    EntryKind::Directory => ArchiveEntryKind::Directory,
                    EntryKind::Symlink => ArchiveEntryKind::Symlink,
                    EntryKind::HardLink => ArchiveEntryKind::Hardlink,
                    EntryKind::Other => ArchiveEntryKind::Other,
                },
            })
            .collect(),
    );
    m.insert(
        ArchiveHazardCategory::ZipCountMismatch,
        h.zip_declared_entry_count_mismatch
            .iter()
            .map(|p| ArchiveHazardDetail::ZipCountMismatch {
                declared: p.declared,
                parsed: p.parsed,
            })
            .collect(),
    );
    m
}
fn map_warnings(
    i: &ArchiveInspection,
    x: Option<ExtensionMismatchWarningDetail>,
) -> HashMap<ArchiveWarningCategory, Vec<ArchiveWarningDetail>> {
    let mut m = HashMap::new();
    m.insert(
        ArchiveWarningCategory::EfsDivergence,
        i.warnings
            .entries
            .iter()
            .map(|v| match v {
                ArchiveWarning::ZipEfsUnsetUtf8Cp437Divergence { bytes, utf8, cp437 } => {
                    ArchiveWarningDetail::EfsDivergence(EfsDivergenceWarningDetail {
                        utf8: safe(utf8),
                        cp437: safe(cp437),
                        byte_length: bytes.len() as u64,
                    })
                }
            })
            .collect(),
    );
    m.insert(
        ArchiveWarningCategory::ExtensionMismatch,
        x.into_iter()
            .map(ArchiveWarningDetail::ExtensionMismatch)
            .collect(),
    );
    m
}
fn hazard_counts(
    m: &HashMap<ArchiveHazardCategory, Vec<ArchiveHazardDetail>>,
) -> ArchiveHazardCounts {
    let n = |k| m.get(&k).map_or(0, |v| v.len() as u64);
    ArchiveHazardCounts {
        path_rule: n(ArchiveHazardCategory::PathRule),
        symlink: n(ArchiveHazardCategory::Symlink),
        hardlink: n(ArchiveHazardCategory::Hardlink),
        collision: n(ArchiveHazardCategory::Collision),
        other: n(ArchiveHazardCategory::Other),
        undecodable: n(ArchiveHazardCategory::Undecodable),
        type_conflict: n(ArchiveHazardCategory::TypeConflict),
        zip_count_mismatch: n(ArchiveHazardCategory::ZipCountMismatch),
    }
}
fn warning_counts(
    m: &HashMap<ArchiveWarningCategory, Vec<ArchiveWarningDetail>>,
) -> ArchiveWarningCounts {
    ArchiveWarningCounts {
        efs_divergence: m
            .get(&ArchiveWarningCategory::EfsDivergence)
            .map_or(0, |v| v.len() as u64),
        extension_mismatch: m
            .get(&ArchiveWarningCategory::ExtensionMismatch)
            .map_or(0, |v| v.len() as u64),
    }
}
fn map_path(e: &PathError) -> ArchivePathRuleCode {
    match e {
        PathError::Rule1Absolute => ArchivePathRuleCode::Rule1Absolute,
        PathError::Rule2ParentSegment => ArchivePathRuleCode::Rule2ParentSegment,
        PathError::Rule3Backslash => ArchivePathRuleCode::Rule3Backslash,
        PathError::Rule4ColonOrPrefix => ArchivePathRuleCode::Rule4ColonOrPrefix,
        PathError::Rule5ControlCharacter => ArchivePathRuleCode::Rule5ControlCharacter,
        PathError::Rule6EmptyOrDotSegment => ArchivePathRuleCode::Rule6EmptyOrDotSegment,
        PathError::Rule7TrailingSpaceOrPeriod => ArchivePathRuleCode::Rule7TrailingSpaceOrPeriod,
        PathError::Rule8ReservedDeviceName => ArchivePathRuleCode::Rule8ReservedDeviceName,
        PathError::Rule9LengthExceeded => ArchivePathRuleCode::Rule9LengthExceeded,
    }
}
fn map_detect(e: DetectInspectError) -> ArchiveSelectionError {
    match e{DetectInspectError::Detection(v)=>ArchiveSelectionError::Detection{failure:match v{arcadestr_core::archive_inspection::ArchiveFormatDetectionError::UnknownFormat=>ArchiveDetectionFailure::UnknownFormat,arcadestr_core::archive_inspection::ArchiveFormatDetectionError::AmbiguousFormat=>ArchiveDetectionFailure::AmbiguousFormat,arcadestr_core::archive_inspection::ArchiveFormatDetectionError::TruncatedSignature=>ArchiveDetectionFailure::TruncatedSignature}},DetectInspectError::Inspection(v)=>ArchiveSelectionError::Inspection{failure:map_inspection(v)},DetectInspectError::Read=>storage(ArchiveStorageOperation::Seek)}
}
fn map_inspection(e: InspectionError) -> ArchiveInspectionFailure {
    match e {
        InspectionError::UnsupportedCompressionMethod { entry: _, method } => {
            ArchiveInspectionFailure::UnsupportedCompressionMethod {
                entry: "archive entry".into(),
                method,
            }
        }
        InspectionError::EntryLimitExceeded { limit } => {
            ArchiveInspectionFailure::EntryLimitExceeded { limit }
        }
        InspectionError::EntryCountOverflow => ArchiveInspectionFailure::EntryCountOverflow,
        InspectionError::ZipCentralDirectoryLimitExceeded {
            declared_size,
            limit,
        } => ArchiveInspectionFailure::ZipCentralDirectoryLimitExceeded {
            declared_size,
            limit,
        },
        InspectionError::ZipPreflightMalformed { reason } => {
            ArchiveInspectionFailure::ZipPreflightMalformed {
                reason: match reason {
                    ZipPreflightError::EndOfCentralDirectoryNotFound => {
                        ArchiveZipPreflightFailure::EndOfCentralDirectoryNotFound
                    }
                    ZipPreflightError::Zip64LocatorMissing => {
                        ArchiveZipPreflightFailure::Zip64LocatorMissing
                    }
                    ZipPreflightError::Zip64RecordsMalformed => {
                        ArchiveZipPreflightFailure::Zip64RecordsMalformed
                    }
                    ZipPreflightError::MultiDiskUnsupported => {
                        ArchiveZipPreflightFailure::MultiDiskUnsupported
                    }
                    ZipPreflightError::ArithmeticOverflow => {
                        ArchiveZipPreflightFailure::ArithmeticOverflow
                    }
                },
            }
        }
        InspectionError::MeasuredInputOverflow => ArchiveInspectionFailure::MeasuredInputOverflow,
        InspectionError::MeasuredOutputOverflow => ArchiveInspectionFailure::MeasuredOutputOverflow,
        InspectionError::ZeroMeasuredInput { measured_output } => {
            ArchiveInspectionFailure::ZeroMeasuredInput { measured_output }
        }
        InspectionError::CompressionRatioExceeded {
            measured_input,
            measured_output,
            maximum_ratio,
        } => ArchiveInspectionFailure::CompressionRatioExceeded {
            measured_input,
            measured_output,
            maximum_ratio,
        },
        InspectionError::MeasuredInputCounterRegressed => {
            ArchiveInspectionFailure::MeasuredInputCounterRegressed
        }
        InspectionError::TarMetadataLimitExceeded {
            measured_metadata,
            limit,
        } => ArchiveInspectionFailure::TarMetadataLimitExceeded {
            measured_metadata,
            limit,
        },
        InspectionError::TarDecoder { .. } => ArchiveInspectionFailure::TarDecoder {
            message: "archive decoder failed".into(),
        },
        InspectionError::TarParser { .. } => ArchiveInspectionFailure::TarParser {
            message: "archive parser failed".into(),
        },
        InspectionError::ZipParser { .. } => ArchiveInspectionFailure::ZipParser {
            message: "archive parser failed".into(),
        },
        InspectionError::ZipIo { .. } => ArchiveInspectionFailure::ZipIo {
            message: "archive read failed".into(),
        },
    }
}
fn safe(v: &str) -> String {
    v.chars().filter(|c| !c.is_control()).take(256).collect()
}
fn storage(operation: ArchiveStorageOperation) -> ArchiveSelectionError {
    ArchiveSelectionError::Storage { operation }
}
fn registry_unavailable() -> ArchiveSelectionError {
    ArchiveSelectionError::Registry {
        failure: ArchiveRegistryFailure::Unavailable,
    }
}
fn unknown(selection_id: ArchiveSelectionId) -> ArchiveSelectionError {
    ArchiveSelectionError::Handle {
        selection_id,
        failure: ArchiveHandleFailure::Unknown,
    }
}
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |v| v.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcadestr_core::archive_inspection::{
        ArchiveEntry, ArchiveHazards, ArchiveIndex, ArchiveWarnings,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    const PUBLISHER: &str = "npub-test-publisher";

    fn service(root: &Path) -> ArchiveSelectionService {
        service_with(root, None)
    }

    fn service_with(
        root: &Path,
        store: Option<Arc<ArchiveSelectionStore>>,
    ) -> ArchiveSelectionService {
        let (staging_dir, session_lock) = initialize_session(root).expect("initialize session");
        ArchiveSelectionService {
            registry: Arc::new(Mutex::new(Registry::new(store.is_some()))),
            staging_dir: Arc::new(staging_dir),
            _session_lock: Arc::new(session_lock),
            store,
        }
    }

    async fn store(root: &Path) -> Arc<ArchiveSelectionStore> {
        let database = arcadestr_core::storage::Database::new(&root.join("selections.db"))
            .await
            .expect("database migrates");
        Arc::new(ArchiveSelectionStore::new(Arc::new(database)))
    }

    fn request_id() -> ArchiveRequestId {
        ArchiveRequestId::parse(&Uuid::new_v4().to_string()).expect("UUID v4 is a request ID")
    }

    fn account(value: &'static str) -> AccountCheck {
        Arc::new(move || Box::pin(async move { Ok(value.to_owned()) }))
    }

    #[test]
    fn reservation_release_under_held_guard_is_atomic_and_drop_is_noop() {
        let registry = Arc::new(Mutex::new(Registry {
            reservations: 1,
            ..Registry::new(false)
        }));
        let mut reservation = ReservationGuard {
            registry: Arc::clone(&registry),
            held: true,
        };

        {
            let mut held_registry = registry.lock().expect("registry");
            reservation.release_into(&mut held_registry);
            assert_eq!(held_registry.reservations, 0);
        }
        drop(reservation);

        assert_eq!(registry.lock().expect("registry").reservations, 0);
    }

    #[test]
    fn reservation_drop_after_staging_failure_restores_capacity() {
        let registry = Arc::new(Mutex::new(Registry {
            reservations: 1,
            ..Registry::new(false)
        }));
        let reservation = ReservationGuard {
            registry: Arc::clone(&registry),
            held: true,
        };

        drop(reservation);

        assert_eq!(registry.lock().expect("registry").reservations, 0);
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0_u32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & (0_u32.wrapping_sub(crc & 1)));
            }
        }
        !crc
    }

    fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = bytes.len() as u32;
            let crc = crc32(data);
            bytes.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
            bytes.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            bytes.extend_from_slice(&crc.to_le_bytes());
            bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
            bytes.extend_from_slice(&0_u16.to_le_bytes());
            bytes.extend_from_slice(name.as_bytes());
            bytes.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
            central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&[0; 8]);
            central.extend_from_slice(&0_u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let central_offset = bytes.len() as u32;
        let central_size = central.len() as u32;
        bytes.extend_from_slice(&central);
        bytes.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&central_size.to_le_bytes());
        bytes.extend_from_slice(&central_offset.to_le_bytes());
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        bytes
    }

    fn write_zip(root: &Path, name: &str, entries: &[(&str, &[u8])]) -> PathBuf {
        let path = root.join(name);
        std::fs::write(&path, zip(entries)).expect("write generated ZIP fixture");
        path
    }

    fn write_minimal_valid_archive(root: &Path, name: &str) -> PathBuf {
        write_zip(root, name, &[("game.exe", b"valid game bytes")])
    }

    fn inspect_request(selection_id: ArchiveSelectionId) -> InspectArchiveRequest {
        InspectArchiveRequest {
            request_id: request_id(),
            selection_id,
            expected_publisher_npub: PUBLISHER.into(),
            expected_format: Some(PackageFormat::Zip),
        }
    }

    async fn inspected(service: &ArchiveSelectionService, source: PathBuf) -> ArchiveFileSelection {
        let selected = service
            .select_source(source, PUBLISHER, account(PUBLISHER))
            .await
            .expect("stage fixture");
        service
            .inspect(
                inspect_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("inspect fixture");
        selected
    }

    fn hash_request(selection_id: ArchiveSelectionId) -> HashSelectedArchiveRequest {
        HashSelectedArchiveRequest {
            request_id: request_id(),
            selection_id,
            expected_publisher_npub: PUBLISHER.into(),
        }
    }

    /// The staged copy of a selection that publishing has prepared.
    async fn staged_path(service: &ArchiveSelectionService, id: &ArchiveSelectionId) -> PathBuf {
        service.registry.lock().expect("registry").selections[id.as_str()]
            .staged
            .as_ref()
            .expect("staged for publishing")
            .path
            .clone()
    }

    async fn prepared(service: &ArchiveSelectionService, id: &ArchiveSelectionId) -> Sha256Digest {
        service
            .hash(hash_request(id.clone()), PUBLISHER, account(PUBLISHER))
            .await
            .expect("staged for publishing")
            .sha256
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a3_5_2_stage_is_private_and_a_rebuilt_source_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        // Arrange
        let temp = TempDir::new().expect("temp dir");
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))
            .expect("set staging permissions");
        let source = write_zip(temp.path(), "source.zip", &[("bin/Game.EXE", b"original")]);
        let service = service(temp.path());

        // Act
        let selected = inspected(&service, source.clone()).await;
        let digest = prepared(&service, &selected.selection_id).await;
        let path = staged_path(&service, &selected.selection_id).await;
        std::fs::write(&source, b"changed source").expect("mutate original source");
        let after_rebuild = service
            .hash(
                hash_request(selected.selection_id),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await;

        // Assert
        assert_eq!(
            std::fs::metadata(temp.path())
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let staged_bytes = std::fs::read(&path).expect("staged copy");
        assert_eq!(
            format!("{:x}", Sha256::digest(&staged_bytes)),
            digest.as_str()
        );
        assert_eq!(staged_bytes, zip(&[("bin/Game.EXE", b"original")]));
        assert!(matches!(
            after_rebuild,
            Err(ArchiveSelectionError::Mutation { .. })
        ));
    }

    #[tokio::test]
    async fn preparing_reports_copy_then_check_progress_once_per_percent() {
        let temp = TempDir::new().expect("temp dir");
        // Large enough for the copy to span many writes.
        let payload = vec![7_u8; 3 * 1024 * 1024];
        let source = write_zip(temp.path(), "big.zip", &[("game.bin", payload.as_slice())]);
        let service = service(temp.path());
        let selected = inspected(&service, source.clone()).await;
        let total = std::fs::metadata(&source).expect("metadata").len();
        let reports = Arc::new(Mutex::new(Vec::<ArchivePrepareProgress>::new()));
        let sink: PrepareProgress = Arc::new({
            let reports = Arc::clone(&reports);
            move |progress| reports.lock().expect("reports").push(progress)
        });

        service
            .hash_with_progress(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
                Arc::clone(&sink),
            )
            .await
            .expect("prepared");

        let reports = reports.lock().expect("reports").clone();
        let phase = |phase| {
            reports
                .iter()
                .filter(|report| report.phase == phase)
                .map(ArchivePrepareProgress::percent)
                .collect::<Vec<_>>()
        };
        let copying = phase(ArchivePreparePhase::Copying);
        let verifying = phase(ArchivePreparePhase::Verifying);
        assert_eq!(copying.first(), Some(&0));
        assert_eq!(copying.last(), Some(&100));
        assert!(
            copying.windows(2).all(|pair| pair[0] < pair[1]),
            "{copying:?}"
        );
        assert_eq!(verifying.last(), Some(&100));
        assert!(
            verifying.windows(2).all(|pair| pair[0] < pair[1]),
            "{verifying:?}"
        );
        // Copying always comes first, then the check.
        let first_check = reports
            .iter()
            .position(|report| report.phase == ArchivePreparePhase::Verifying)
            .expect("check reported");
        assert!(reports[..first_check]
            .iter()
            .all(|report| report.phase == ArchivePreparePhase::Copying));
        assert!(reports
            .iter()
            .all(|report| report.total_bytes == total
                && report.selection_id == selected.selection_id));
    }

    #[tokio::test]
    async fn picking_a_build_neither_copies_nor_hashes_it() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let service = service(temp.path());

        let selected = inspected(&service, source).await;

        let registry = service.registry.lock().expect("registry");
        let entry = &registry.selections[selected.selection_id.as_str()];
        assert!(entry.staged.is_none());
        assert!(entry.ready.is_some());
        let staged_files = std::fs::read_dir(service.staging_dir.as_path())
            .expect("staging dir")
            .filter_map(Result::ok)
            .filter(|item| item.file_name().to_str().is_some_and(owned_name))
            .count();
        assert_eq!(staged_files, 0);
    }

    #[tokio::test]
    async fn a_file_changed_before_inspection_is_refused() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let service = service(temp.path());
        let selected = service
            .select_source(source.clone(), PUBLISHER, account(PUBLISHER))
            .await
            .expect("select");
        std::fs::write(&source, b"a different, longer build").expect("rebuild");

        let inspection = service
            .inspect(
                inspect_request(selected.selection_id),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await;

        assert!(matches!(
            inspection,
            Err(ArchiveSelectionError::Mutation { .. })
        ));
    }

    #[tokio::test]
    async fn a_moved_build_reports_its_source_missing() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let service = service(temp.path());
        let selected = inspected(&service, source.clone()).await;
        std::fs::rename(&source, temp.path().join("moved.zip")).expect("move");

        let hash = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await;

        assert_eq!(
            hash,
            Err(ArchiveSelectionError::Handle {
                selection_id: selected.selection_id,
                failure: ArchiveHandleFailure::SourceMissing,
            })
        );
    }

    #[tokio::test]
    async fn an_uninspected_or_hazardous_build_is_never_staged() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let service = service(temp.path());
        let selected = service
            .select_source(source, PUBLISHER, account(PUBLISHER))
            .await
            .expect("select");

        let hash = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await;

        assert!(hash.is_err());
        assert!(service.registry.lock().expect("registry").selections
            [selected.selection_id.as_str()]
        .staged
        .is_none());
    }

    #[tokio::test]
    async fn a_selection_survives_a_restart_and_publishes_the_picked_file() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let store = store(temp.path()).await;
        let selected = {
            let first = service_with(&temp.path().join("first"), Some(Arc::clone(&store)));
            inspected(&first, source.clone()).await
        };

        // A new process: nothing in memory, the store remembers the pick.
        let second = service_with(&temp.path().join("second"), Some(Arc::clone(&store)));
        second
            .inspect(
                inspect_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("restored selection inspects");
        let digest = prepared(&second, &selected.selection_id).await;
        let lease = second
            .publication_lease(
                &BuildSelectionRef {
                    selection_id: selected.selection_id.clone(),
                    sha256: digest.clone(),
                },
                PUBLISHER,
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("lease");
        assert_eq!(
            format!(
                "{:x}",
                Sha256::digest(std::fs::read(&source).expect("source"))
            ),
            digest.as_str()
        );
        lease.finish().await;

        // Published selections are forgotten.
        assert_eq!(
            store
                .get(selected.selection_id.as_str(), PUBLISHER)
                .await
                .expect("reads"),
            None
        );
    }

    #[tokio::test]
    async fn a_restored_selection_of_a_changed_or_foreign_file_is_refused() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let store = store(temp.path()).await;
        let selected = {
            let first = service_with(&temp.path().join("first"), Some(Arc::clone(&store)));
            inspected(&first, source.clone()).await
        };
        let second = service_with(&temp.path().join("second"), Some(Arc::clone(&store)));

        // Another account can't load it.
        let foreign = second
            .inspect(
                InspectArchiveRequest {
                    expected_publisher_npub: "npub-someone-else".into(),
                    ..inspect_request(selected.selection_id.clone())
                },
                "npub-someone-else",
                account("npub-someone-else"),
            )
            .await;
        assert_eq!(foreign, Err(unknown(selected.selection_id.clone())));

        // The owner can't either once the file was rebuilt, and the stale
        // selection is dropped.
        std::fs::write(&source, b"a rebuilt game archive").expect("rebuild");
        let changed = second
            .inspect(
                inspect_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await;
        assert!(matches!(
            changed,
            Err(ArchiveSelectionError::Mutation { .. })
        ));
        assert_eq!(
            store
                .get(selected.selection_id.as_str(), PUBLISHER)
                .await
                .expect("reads"),
            None
        );
    }

    #[tokio::test]
    async fn discarding_a_stored_selection_forgets_it_without_reloading() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let store = store(temp.path()).await;
        let selected = {
            let first = service_with(&temp.path().join("first"), Some(Arc::clone(&store)));
            inspected(&first, source).await
        };
        let second = service_with(&temp.path().join("second"), Some(Arc::clone(&store)));

        let discarded = second
            .discard(
                DiscardArchiveSelectionRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                },
                PUBLISHER,
            )
            .await;

        assert!(discarded.is_ok());
        assert_eq!(
            store
                .get(selected.selection_id.as_str(), PUBLISHER)
                .await
                .expect("reads"),
            None
        );
        let after = second
            .inspect(
                inspect_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await;
        assert_eq!(
            after,
            Err(ArchiveSelectionError::Handle {
                selection_id: selected.selection_id,
                failure: ArchiveHandleFailure::Discarded,
            })
        );
    }

    #[tokio::test]
    async fn an_idle_stored_selection_keeps_its_pick_and_drops_its_copy() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let store = store(temp.path()).await;
        let service = service_with(&temp.path().join("svc"), Some(store));
        let selected = inspected(&service, source).await;
        prepared(&service, &selected.selection_id).await;
        let path = staged_path(&service, &selected.selection_id).await;
        service
            .registry
            .lock()
            .expect("registry")
            .selections
            .get_mut(selected.selection_id.as_str())
            .expect("entry")
            .last_access = Instant::now() - SELECTION_TTL;

        service.prune_expired().await;

        assert!(!path.exists());
        let digest = service
            .hash(
                hash_request(selected.selection_id),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await;
        assert!(digest.is_ok(), "{digest:?}");
    }

    #[tokio::test]
    async fn a3_5_2_account_binding_guessed_handles_and_tombstones_are_distinct() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let source = write_zip(temp.path(), "account.zip", &[("game.exe", b"x")]);
        let service = service(temp.path());
        let selected = inspected(&service, source).await;
        let guessed = ArchiveSelectionId::parse(&Uuid::new_v4().to_string()).expect("id");

        // Act
        let inspect_error = service
            .inspect(
                inspect_request(selected.selection_id.clone()),
                "other",
                account(PUBLISHER),
            )
            .await
            .expect_err("account mismatch");
        let hash_error = service
            .hash(
                hash_request(selected.selection_id.clone()),
                "other",
                account(PUBLISHER),
            )
            .await
            .expect_err("account mismatch");
        let query_error = service
            .query_files(
                QueryArchiveFilesRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                    search: ArchiveSearch::parse("").expect("search"),
                    page: ArchivePageRequest::default(),
                },
                "other",
            )
            .await
            .expect_err("account mismatch");
        let directory_error = service
            .query_working_directories(
                QueryArchiveWorkingDirectoriesRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                    search: ArchiveSearch::parse("").expect("search"),
                    page: ArchivePageRequest::default(),
                },
                "other",
            )
            .await
            .expect_err("account mismatch");
        let candidate_error = service
            .query_candidates(
                QueryArchiveCandidatesRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                    search: ArchiveSearch::parse("").expect("search"),
                    platform: PlatformTarget {
                        os: "linux".into(),
                        arch: "x86_64".into(),
                    },
                    page: ArchivePageRequest::default(),
                },
                "other",
            )
            .await
            .expect_err("account mismatch");
        let hazard_error = service
            .query_hazards(
                QueryArchiveHazardsRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                    category: ArchiveHazardCategory::Symlink,
                    page: ArchivePageRequest::default(),
                },
                "other",
            )
            .await
            .expect_err("account mismatch");
        let warning_error = service
            .query_warnings(
                QueryArchiveWarningsRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                    category: ArchiveWarningCategory::ExtensionMismatch,
                    page: ArchivePageRequest::default(),
                },
                "other",
            )
            .await
            .expect_err("account mismatch");
        let discard_error = service
            .discard(
                DiscardArchiveSelectionRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                },
                "other",
            )
            .await
            .expect_err("account mismatch");
        let cross_account_live = service
            .hash(
                HashSelectedArchiveRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: "other".into(),
                },
                "other",
                account("other"),
            )
            .await
            .expect_err("cross-account live handle is opaque");
        let guessed_error = service
            .hash(hash_request(guessed.clone()), PUBLISHER, account(PUBLISHER))
            .await
            .expect_err("unknown handle");
        service
            .discard(
                DiscardArchiveSelectionRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                },
                PUBLISHER,
            )
            .await
            .expect("discard");
        let cross_account_discarded = service
            .hash(
                HashSelectedArchiveRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: "other".into(),
                },
                "other",
                account("other"),
            )
            .await
            .expect_err("cross-account discarded handle remains opaque");
        let discarded = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("discarded");
        {
            let mut registry = service.registry.lock().expect("registry");
            tombstone(
                &mut registry,
                guessed.as_str().to_owned(),
                PUBLISHER.to_owned(),
                TombstoneState::Expired,
            );
        }
        let expired = service
            .hash(hash_request(guessed.clone()), PUBLISHER, account(PUBLISHER))
            .await
            .expect_err("expired");

        // Assert
        for error in [
            inspect_error,
            hash_error,
            query_error,
            directory_error,
            candidate_error,
            hazard_error,
            warning_error,
            discard_error,
        ] {
            assert_eq!(error, account_mismatch());
        }
        assert_eq!(cross_account_live, unknown(selected.selection_id.clone()));
        assert_eq!(
            cross_account_discarded,
            unknown(selected.selection_id.clone())
        );
        assert_eq!(guessed_error, unknown(guessed.clone()));
        assert!(matches!(
            discarded,
            ArchiveSelectionError::Handle {
                failure: ArchiveHandleFailure::Discarded,
                ..
            }
        ));
        assert!(matches!(expired, ArchiveSelectionError::Expired { .. }));
    }

    #[tokio::test]
    async fn a3_5_2_tombstones_preserve_state_beyond_legacy_churn_without_cross_account_leaks() {
        let temp = TempDir::new().expect("temp dir");
        let service = service(temp.path());
        let expired_id = ArchiveSelectionId::parse(&Uuid::new_v4().to_string()).expect("id");
        let discarded_id = ArchiveSelectionId::parse(&Uuid::new_v4().to_string()).expect("id");
        {
            let mut registry = service.registry.lock().expect("registry");
            tombstone(
                &mut registry,
                expired_id.as_str().to_owned(),
                PUBLISHER.to_owned(),
                TombstoneState::Expired,
            );
            tombstone(
                &mut registry,
                discarded_id.as_str().to_owned(),
                PUBLISHER.to_owned(),
                TombstoneState::Discarded,
            );
            for _ in 0..64 {
                tombstone(
                    &mut registry,
                    Uuid::new_v4().to_string(),
                    PUBLISHER.to_owned(),
                    TombstoneState::Discarded,
                );
            }
        }

        let expired = service
            .hash(
                hash_request(expired_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("earliest expired state retained");
        let discarded = service
            .hash(
                hash_request(discarded_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("earliest discarded state retained");
        let cross_account = service
            .hash(
                HashSelectedArchiveRequest {
                    request_id: request_id(),
                    selection_id: expired_id.clone(),
                    expected_publisher_npub: "other".into(),
                },
                "other",
                account("other"),
            )
            .await
            .expect_err("cross-account tombstone is opaque");

        assert!(matches!(expired, ArchiveSelectionError::Expired { .. }));
        assert!(matches!(
            discarded,
            ArchiveSelectionError::Handle {
                failure: ArchiveHandleFailure::Discarded,
                ..
            }
        ));
        assert_eq!(cross_account, unknown(expired_id));
    }

    #[tokio::test]
    async fn a3_5_2_hash_and_lease_reject_staged_mutation() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "mutation.zip");
        let service = service(temp.path());
        let selected = inspected(&service, source).await;
        let digest = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("hash")
            .sha256;
        let path = staged_path(&service, &selected.selection_id).await;
        std::fs::write(path, b"mutated staged bytes").expect("mutate staged file");

        // Act
        let hash_error = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("hash mutation");
        let lease_error = service
            .publication_lease(
                &BuildSelectionRef {
                    selection_id: selected.selection_id,
                    sha256: digest,
                },
                PUBLISHER,
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("lease mutation");

        // Assert
        assert!(matches!(
            hash_error,
            ArchiveSelectionError::DigestMismatch { .. }
        ));
        // The lease only compares metadata; a rewrite changes it.
        assert!(matches!(
            lease_error,
            ArchiveSelectionError::Mutation { .. }
        ));
    }

    #[tokio::test]
    async fn a_rewrite_that_keeps_size_and_time_is_caught_by_the_signing_hash() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let service = service(temp.path());
        let selected = inspected(&service, source).await;
        let digest = prepared(&service, &selected.selection_id).await;
        let path = staged_path(&service, &selected.selection_id).await;
        let lease = service
            .publication_lease(
                &BuildSelectionRef {
                    selection_id: selected.selection_id.clone(),
                    sha256: digest,
                },
                PUBLISHER,
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("lease");
        assert!(lease.verify_unchanged().await.is_ok());

        // Same length, same inode, modification time put back.
        let modified = std::fs::metadata(&path)
            .expect("metadata")
            .modified()
            .expect("mtime");
        let mut bytes = std::fs::read(&path).expect("read copy");
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        {
            let mut file = OpenOptions::new().write(true).open(&path).expect("open");
            file.write_all(&bytes).expect("rewrite");
            file.set_modified(modified).expect("restore mtime");
        }

        assert!(
            lease.verify_unchanged().await.is_ok(),
            "metadata alone can't see it"
        );
        assert!(matches!(
            lease.verify_digest().await,
            Err(ArchiveSelectionError::DigestMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn a_deleted_staged_copy_is_noticed_without_reading_it() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "game.zip");
        let service = service(temp.path());
        let selected = inspected(&service, source).await;
        let digest = prepared(&service, &selected.selection_id).await;
        let lease = service
            .publication_lease(
                &BuildSelectionRef {
                    selection_id: selected.selection_id.clone(),
                    sha256: digest,
                },
                PUBLISHER,
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("lease");
        std::fs::remove_file(staged_path(&service, &selected.selection_id).await)
            .expect("delete copy");

        assert_eq!(
            lease.verify_unchanged().await,
            Err(ArchiveSelectionError::Handle {
                selection_id: selected.selection_id,
                failure: ArchiveHandleFailure::MissingStaging,
            })
        );
    }

    #[tokio::test]
    async fn a3_5_2_cached_inspect_restated_source_reports_mutation() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "source-mutation.zip");
        let service = service(temp.path());
        let selected = inspected(&service, source.clone()).await;
        std::fs::write(source, b"changed source bytes").expect("mutate source");

        // Act
        let error = service
            .inspect(
                inspect_request(selected.selection_id),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("cached source mutation");

        // Assert
        assert!(matches!(
            error,
            ArchiveSelectionError::Mutation {
                failure: ArchiveMutationFailure::SizeChanged { .. }
            }
        ));
    }

    #[tokio::test]
    async fn a3_5_2_account_change_after_work_does_not_commit_and_clears_progress() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let source = write_zip(temp.path(), "changed.zip", &[("game.exe", b"x")]);
        let service = service(temp.path());
        let selected = service
            .select_source(source, PUBLISHER, account(PUBLISHER))
            .await
            .expect("stage");
        let calls = Arc::new(AtomicUsize::new(0));
        let check: AccountCheck = Arc::new({
            let calls = Arc::clone(&calls);
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok("other".to_owned()) })
            }
        });

        // Act
        let inspect_error = service
            .inspect(
                inspect_request(selected.selection_id.clone()),
                PUBLISHER,
                check,
            )
            .await
            .expect_err("changed account");
        let (after_inspect, ready_after_failed_inspect) = {
            let registry = service.registry.lock().expect("registry");
            let entry = &registry.selections[selected.selection_id.as_str()];
            (entry.in_progress, entry.ready.is_some())
        };
        service
            .inspect(
                inspect_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("inspect with the original account");
        let hash_error = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account("other"),
            )
            .await
            .expect_err("changed account");
        let registry = service.registry.lock().expect("registry");
        let entry = &registry.selections[selected.selection_id.as_str()];

        // Assert
        assert_eq!(inspect_error, account_mismatch());
        assert_eq!(hash_error, account_mismatch());
        assert!(!after_inspect);
        assert!(!ready_after_failed_inspect);
        assert!(!entry.in_progress);
        assert!(entry.staged.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let staged_files = std::fs::read_dir(service.staging_dir.as_path())
            .expect("staging dir")
            .filter_map(Result::ok)
            .filter(|item| item.file_name().to_str().is_some_and(owned_name))
            .count();
        assert_eq!(staged_files, 0, "an uncommitted copy is deleted");
    }

    #[tokio::test]
    async fn a3_5_2_capacity_counts_uninspected_selections() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let service = service(temp.path());

        // Act
        for index in 0..MAX_LIVE_SELECTIONS {
            let source = write_zip(temp.path(), &format!("{index}.zip"), &[("game", b"x")]);
            service
                .select_source(source, PUBLISHER, account(PUBLISHER))
                .await
                .expect("first four fit");
        }
        let fifth = write_zip(temp.path(), "fifth.zip", &[("game", b"x")]);
        let error = service
            .select_source(fifth, PUBLISHER, account(PUBLISHER))
            .await
            .expect_err("fifth rejected");

        // Assert
        assert!(matches!(
            error,
            ArchiveSelectionError::Registry {
                failure: ArchiveRegistryFailure::CapacityExceeded
            }
        ));
        assert_eq!(
            service.registry.lock().expect("registry").selections.len(),
            MAX_LIVE_SELECTIONS
        );
    }

    #[tokio::test]
    async fn a3_5_2_publication_leases_block_discard_survive_prune_drop_and_finish() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "lease.zip");
        let service = service(temp.path());
        let selected = inspected(&service, source).await;
        let digest = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("hash")
            .sha256;
        let reference = BuildSelectionRef {
            selection_id: selected.selection_id.clone(),
            sha256: digest.clone(),
        };
        let path = staged_path(&service, &selected.selection_id).await;
        let lease = service
            .publication_lease(&reference, PUBLISHER, PUBLISHER, account(PUBLISHER))
            .await
            .expect("lease");
        let forged = PublicationLease {
            file_size: 0,
            service: service.clone(),
            id: selected.selection_id.clone(),
            token: Uuid::new_v4(),
            digest: digest.clone(),
            released: true,
        };
        assert!(service.private_lease_file(&forged).is_err());
        let concurrent = service
            .publication_lease(&reference, PUBLISHER, PUBLISHER, account(PUBLISHER))
            .await
            .expect_err("publication lease is exclusive");
        let inspect_busy = service
            .inspect(
                inspect_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("inspect cannot race publication");
        let hash_busy = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("hash cannot race publication");
        assert!(matches!(concurrent, ArchiveSelectionError::Busy { .. }));
        assert!(matches!(inspect_busy, ArchiveSelectionError::Busy { .. }));
        assert!(matches!(hash_busy, ArchiveSelectionError::Busy { .. }));
        service
            .registry
            .lock()
            .expect("registry")
            .selections
            .get_mut(selected.selection_id.as_str())
            .expect("selection")
            .last_access = Instant::now() - SELECTION_TTL;

        // Act
        let busy = service
            .discard(
                DiscardArchiveSelectionRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                },
                PUBLISHER,
            )
            .await
            .expect_err("leased selection is busy");
        service.prune_expired().await;
        let retained = service
            .registry
            .lock()
            .expect("registry")
            .selections
            .contains_key(selected.selection_id.as_str());
        drop(lease);
        let discarded = service
            .discard(
                DiscardArchiveSelectionRequest {
                    request_id: request_id(),
                    selection_id: selected.selection_id.clone(),
                    expected_publisher_npub: PUBLISHER.into(),
                },
                PUBLISHER,
            )
            .await
            .expect("drop releases lease");

        // Assert
        assert!(matches!(busy, ArchiveSelectionError::Busy { .. }));
        assert!(retained);
        assert!(discarded.discarded);
        assert!(!path.exists());

        // Arrange a second selection for explicit finish and negative lease checks.
        let source = write_zip(temp.path(), "finish.zip", &[("game.exe", b"y")]);
        let selected = inspected(&service, source).await;
        let digest = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("hash")
            .sha256;
        let wrong =
            Sha256Digest::parse("0000000000000000000000000000000000000000000000000000000000000000")
                .expect("digest");

        // Act
        let mismatch = service
            .publication_lease(
                &BuildSelectionRef {
                    selection_id: selected.selection_id.clone(),
                    sha256: wrong,
                },
                PUBLISHER,
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("digest mismatch");
        let account_error = service
            .publication_lease(
                &BuildSelectionRef {
                    selection_id: selected.selection_id.clone(),
                    sha256: digest.clone(),
                },
                PUBLISHER,
                "other",
                account("other"),
            )
            .await
            .expect_err("account mismatch");
        let path = staged_path(&service, &selected.selection_id).await;
        let lease = service
            .publication_lease(
                &BuildSelectionRef {
                    selection_id: selected.selection_id,
                    sha256: digest,
                },
                PUBLISHER,
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("lease");
        lease.finish().await;

        // Assert
        assert!(matches!(
            mismatch,
            ArchiveSelectionError::DigestMismatch { .. }
        ));
        assert_eq!(account_error, account_mismatch());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a3_5_2_cancelled_publication_acquisition_releases_exact_token() {
        let temp = TempDir::new().expect("temp dir");
        let source = write_minimal_valid_archive(temp.path(), "cancelled-lease.zip");
        let service = service(temp.path());
        let selected = inspected(&service, source).await;
        let digest = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("hash")
            .sha256;
        let reference = BuildSelectionRef {
            selection_id: selected.selection_id.clone(),
            sha256: digest,
        };
        let pending_check: AccountCheck = Arc::new(|| Box::pin(std::future::pending()));
        let task_service = service.clone();
        let task = tokio::spawn(async move {
            task_service
                .publication_lease(&reference, PUBLISHER, PUBLISHER, pending_check)
                .await
        });

        for _ in 0..100 {
            let reserved = service
                .registry
                .lock()
                .expect("registry")
                .selections
                .get(selected.selection_id.as_str())
                .is_some_and(|entry| entry.publication_token.is_some());
            if reserved {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            service.registry.lock().expect("registry").selections[selected.selection_id.as_str()]
                .publication_token
                .is_some(),
            "acquisition reserved a token"
        );
        task.abort();
        let _ = task.await;

        let entry_token = service.registry.lock().expect("registry").selections
            [selected.selection_id.as_str()]
        .publication_token;
        assert!(entry_token.is_none());
    }

    #[tokio::test]
    async fn a3_5_2_publication_lease_rejects_blocking_hazards_before_leasing() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let source = write_zip(temp.path(), "hazard.zip", &[("../escape", b"x")]);
        let service = service(temp.path());
        let selected = inspected(&service, source).await;
        let hash_error = service
            .hash(
                hash_request(selected.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("a hazardous archive is never staged");
        assert!(matches!(
            hash_error,
            ArchiveSelectionError::BlockingHazards { .. }
        ));

        // Act
        let error = service
            .publication_lease(
                &BuildSelectionRef {
                    selection_id: selected.selection_id.clone(),
                    sha256: Sha256Digest::parse(&"ab".repeat(32)).expect("digest"),
                },
                PUBLISHER,
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("hazards take precedence over staged mutation");
        let publication_token = service.registry.lock().expect("registry").selections
            [selected.selection_id.as_str()]
        .publication_token;

        // Assert
        assert!(matches!(
            error,
            ArchiveSelectionError::BlockingHazards { .. }
        ));
        assert!(publication_token.is_none());
    }

    #[tokio::test]
    async fn publication_rejects_an_idle_expired_selection_before_and_after_cleanup() {
        let temp = TempDir::new().expect("temp dir");
        let service = service(temp.path());
        let selected = service
            .select_source(
                write_zip(temp.path(), "idle.zip", &[("game", b"x")]),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("stage selection");
        let id = selected.selection_id;
        service
            .inspect(inspect_request(id.clone()), PUBLISHER, account(PUBLISHER))
            .await
            .expect("inspect selection");
        let hash = service
            .hash(hash_request(id.clone()), PUBLISHER, account(PUBLISHER))
            .await
            .expect("hash selection");
        let reference = BuildSelectionRef {
            selection_id: id.clone(),
            sha256: hash.sha256,
        };
        let path = staged_path(&service, &id).await;
        let moved_path = path.with_extension("moved");
        std::fs::rename(&path, &moved_path).expect("simulate missing staging");
        assert_eq!(
            service
                .publication_lease(&reference, PUBLISHER, PUBLISHER, account(PUBLISHER))
                .await
                .expect_err("an open descriptor must not hide missing staging"),
            ArchiveSelectionError::Handle {
                selection_id: id.clone(),
                failure: ArchiveHandleFailure::MissingStaging,
            },
        );
        std::fs::rename(&moved_path, &path).expect("restore fixture staging");
        let at_deadline = Instant::now() - SELECTION_TTL;
        service
            .registry
            .lock()
            .expect("registry")
            .selections
            .get_mut(id.as_str())
            .expect("selection")
            .last_access = at_deadline;
        for staged in [true, false] {
            assert_eq!(path.exists(), staged);
            let error = service
                .publication_lease(&reference, PUBLISHER, PUBLISHER, account(PUBLISHER))
                .await
                .expect_err("expired selection cannot authorize publication");
            assert_eq!(
                error,
                ArchiveSelectionError::Expired {
                    selection_id: id.clone()
                }
            );
            if staged {
                {
                    let registry = service.registry.lock().expect("registry");
                    let selection = registry
                        .selections
                        .get(id.as_str())
                        .expect("not pruned yet");
                    assert_eq!(
                        selection.last_access, at_deadline,
                        "rejection must not renew expiry"
                    );
                    assert!(selection.publication_token.is_none());
                }
                service.prune_expired().await;
            }
        }
    }

    #[tokio::test]
    async fn a3_5_2_janitor_helper_expires_only_idle_unleased_selection() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let service = service(temp.path());
        let old = service
            .select_source(
                write_zip(temp.path(), "old.zip", &[("game", b"x")]),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("stage old");
        let fresh = service
            .select_source(
                write_zip(temp.path(), "fresh.zip", &[("game", b"y")]),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("stage fresh");
        for id in [&old.selection_id, &fresh.selection_id] {
            service
                .inspect(inspect_request(id.clone()), PUBLISHER, account(PUBLISHER))
                .await
                .expect("inspect");
        }
        prepared(&service, &old.selection_id).await;
        let old_path = staged_path(&service, &old.selection_id).await;
        service
            .registry
            .lock()
            .expect("registry")
            .selections
            .get_mut(old.selection_id.as_str())
            .expect("old")
            .last_access = Instant::now() - SELECTION_TTL;

        // Act
        service.prune_expired().await;
        let expired = service
            .hash(
                hash_request(old.selection_id.clone()),
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect_err("expired tombstone");
        let registry = service.registry.lock().expect("registry");

        // Assert
        assert!(!old_path.exists());
        assert!(matches!(expired, ArchiveSelectionError::Expired { .. }));
        assert!(registry
            .selections
            .contains_key(fresh.selection_id.as_str()));
    }

    #[test]
    fn a3_5_2_paging_search_platform_directories_and_empty_candidates_are_exact() {
        // Arrange
        let files = vec![
            SelectableArchiveFile {
                path: RelativePath::parse("z/Game.EXE").expect("path"),
                declared_size: 1,
            },
            SelectableArchiveFile {
                path: RelativePath::parse("A/tool.bin").expect("path"),
                declared_size: 2,
            },
        ];
        let page = ArchivePageRequest::new(0, 1).expect("page");
        let inspection = ArchiveInspection {
            index: ArchiveIndex {
                format: PackageFormat::Zip,
                entries: vec![ArchiveEntry {
                    raw_path: "bin/tools/game".into(),
                    kind: EntryKind::File,
                    declared_size: 1,
                    unix_mode: None,
                }],
            },
            hazards: ArchiveHazards::default(),
            warnings: ArchiveWarnings::default(),
        };

        // Act
        let base_first = page_filter(&files, "", page, |v| v.path.as_str()).expect("base page");
        let reset = page_filter(
            &files,
            "",
            ArchivePageRequest::new(0, 2).expect("page"),
            |v| v.path.as_str(),
        )
        .expect("reset");
        let searched = page_filter(&files, "GAME.exe", ArchivePageRequest::default(), |v| {
            v.path.as_str()
        })
        .expect("search");
        let dirs = inspection.index.working_directories();
        let empty: ArchivePage<ArchiveCandidate> =
            page_all(&[], ArchivePageRequest::default()).expect("empty page");
        let noncanonical = canonical_platform(&PlatformTarget {
            os: "Linux".into(),
            arch: "x86_64".into(),
        })
        .expect_err("noncanonical");
        let unknown = canonical_platform(&PlatformTarget {
            os: "plan9".into(),
            arch: "x86_64".into(),
        })
        .expect_err("unknown");

        // Assert
        assert_eq!(base_first.items[0].path.as_str(), "z/Game.EXE");
        assert_eq!(reset.items, files);
        assert_eq!(searched.items.len(), 1);
        assert_eq!(dirs, vec![".", "bin", "bin/tools"]);
        assert!(empty.items.is_empty());
        assert!(matches!(
            noncanonical,
            ArchiveSelectionError::InvalidPlatform {
                failure: ArchivePlatformFailure::NonCanonical { .. },
                ..
            }
        ));
        assert!(
            matches!(unknown, ArchiveSelectionError::InvalidPlatform { failure: ArchivePlatformFailure::UnsupportedOs { ref os }, .. } if os == "plan9")
        );
        let invalid = serde_json::from_value::<ArchivePageRequest>(
            serde_json::json!({"offset": 0, "limit": 201}),
        )
        .expect("wire limit deserializes");
        assert!(matches!(
            page_all::<ArchiveCandidate>(&[], invalid),
            Err(ArchiveSelectionError::Pagination {
                failure: ArchivePaginationFailure::LimitExceeded {
                    requested: 201,
                    maximum: ARCHIVE_PAGE_SIZE_MAX,
                }
            })
        ));
        assert!(ArchivePageRequest::new(0, 201).is_err());
    }

    #[tokio::test]
    async fn a3_5_2_invalid_wire_pages_precede_all_query_context_checks() {
        let temp = TempDir::new().expect("temp dir");
        let service = service(temp.path());
        let selection_id = ArchiveSelectionId::parse(&Uuid::new_v4().to_string()).expect("id");
        let page = serde_json::from_value::<ArchivePageRequest>(
            serde_json::json!({"offset": 0, "limit": 0}),
        )
        .expect("wire zero deserializes");
        let search = ArchiveSearch::parse("").expect("search");

        let errors = vec![
            service
                .query_files(
                    QueryArchiveFilesRequest {
                        request_id: request_id(),
                        selection_id: selection_id.clone(),
                        expected_publisher_npub: PUBLISHER.into(),
                        search: search.clone(),
                        page,
                    },
                    "other",
                )
                .await
                .expect_err("files pagination"),
            service
                .query_working_directories(
                    QueryArchiveWorkingDirectoriesRequest {
                        request_id: request_id(),
                        selection_id: selection_id.clone(),
                        expected_publisher_npub: PUBLISHER.into(),
                        search: search.clone(),
                        page,
                    },
                    "other",
                )
                .await
                .expect_err("directories pagination"),
            service
                .query_candidates(
                    QueryArchiveCandidatesRequest {
                        request_id: request_id(),
                        selection_id: selection_id.clone(),
                        expected_publisher_npub: PUBLISHER.into(),
                        search,
                        platform: PlatformTarget {
                            os: "invalid".into(),
                            arch: "invalid".into(),
                        },
                        page,
                    },
                    "other",
                )
                .await
                .expect_err("candidates pagination"),
            service
                .query_hazards(
                    QueryArchiveHazardsRequest {
                        request_id: request_id(),
                        selection_id: selection_id.clone(),
                        expected_publisher_npub: PUBLISHER.into(),
                        category: ArchiveHazardCategory::Symlink,
                        page,
                    },
                    "other",
                )
                .await
                .expect_err("hazards pagination"),
            service
                .query_warnings(
                    QueryArchiveWarningsRequest {
                        request_id: request_id(),
                        selection_id: selection_id.clone(),
                        expected_publisher_npub: PUBLISHER.into(),
                        category: ArchiveWarningCategory::ExtensionMismatch,
                        page,
                    },
                    "other",
                )
                .await
                .expect_err("warnings pagination"),
        ];

        for error in errors {
            assert_eq!(
                error,
                ArchiveSelectionError::Pagination {
                    failure: ArchivePaginationFailure::ZeroLimit,
                }
            );
        }

        let excessive = serde_json::from_value::<ArchivePageRequest>(
            serde_json::json!({"offset": 0, "limit": 201}),
        )
        .expect("wire excessive limit deserializes");
        let error = service
            .query_files(
                QueryArchiveFilesRequest {
                    request_id: request_id(),
                    selection_id,
                    expected_publisher_npub: PUBLISHER.into(),
                    search: ArchiveSearch::parse("").expect("search"),
                    page: excessive,
                },
                "other",
            )
            .await
            .expect_err("excessive pagination precedes account and handle checks");
        assert_eq!(
            error,
            ArchiveSelectionError::Pagination {
                failure: ArchivePaginationFailure::LimitExceeded {
                    requested: 201,
                    maximum: ARCHIVE_PAGE_SIZE_MAX,
                },
            }
        );
    }

    #[tokio::test]
    async fn a3_5_2_detected_format_is_authoritative_and_responses_are_path_safe() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let source = write_zip(temp.path(), "actually-gzip.tgz", &[("bin/game", b"x")]);
        let native = temp.path().to_string_lossy().into_owned();
        let service = service(temp.path());

        // Act
        let selected = service
            .select_source(source, PUBLISHER, account(PUBLISHER))
            .await
            .expect("stage");
        let response = service
            .inspect(
                InspectArchiveRequest {
                    expected_format: Some(PackageFormat::TarGz),
                    ..inspect_request(selected.selection_id)
                },
                PUBLISHER,
                account(PUBLISHER),
            )
            .await
            .expect("content detection wins");
        let json = serde_json::to_string(&response).expect("serialize response");

        // Assert
        assert_eq!(response.summary.detected_format, PackageFormat::Zip);
        assert_eq!(
            response.summary.extension_format,
            Some(PackageFormat::TarGz)
        );
        assert!(response.summary.extension_mismatch_warning.is_some());
        assert!(!json.contains(&native));
        assert!(!json.contains("arcadestr-archive-v1-"));
    }

    #[test]
    fn a3_5_2_orphan_sweep_skips_active_sessions_and_reclaims_stale_owned_files() {
        let temp = TempDir::new().expect("temp dir");
        let (active_dir, active_lock) = initialize_session(temp.path()).expect("active session");
        let active_owned =
            active_dir.join(format!("{STAGED_PREFIX}{}{STAGED_SUFFIX}", Uuid::new_v4()));
        std::fs::write(&active_owned, b"active").expect("active fixture");

        let stale_dir = temp
            .path()
            .join(format!("{SESSION_PREFIX}{}", Uuid::new_v4()));
        std::fs::create_dir(&stale_dir).expect("stale session");
        let stale_lock = stale_dir.join(SESSION_LOCK_NAME);
        std::fs::write(&stale_lock, b"").expect("stale lock");
        let stale_owned =
            stale_dir.join(format!("{STAGED_PREFIX}{}{STAGED_SUFFIX}", Uuid::new_v4()));
        let malformed = stale_dir.join("keep.stage");
        std::fs::write(&stale_owned, b"stale").expect("stale fixture");
        std::fs::write(&malformed, b"keep").expect("malformed fixture");
        #[cfg(unix)]
        let symlink = {
            let path = stale_dir.join(format!("{STAGED_PREFIX}{}{STAGED_SUFFIX}", Uuid::new_v4()));
            std::os::unix::fs::symlink(&malformed, &path).expect("symlink fixture");
            path
        };
        let old_root_owned = temp
            .path()
            .join(format!("{STAGED_PREFIX}{}{STAGED_SUFFIX}", Uuid::new_v4()));
        let malformed_dir = temp.path().join("session-v2-not-a-uuid");
        let root_file = temp.path().join("keep.stage");
        std::fs::write(&old_root_owned, b"old").expect("old fixture");
        std::fs::write(&root_file, b"keep").expect("root malformed fixture");
        std::fs::create_dir(&malformed_dir).expect("malformed directory");

        sweep_orphans(temp.path()).expect("sweep");

        assert!(active_owned.exists());
        assert!(!stale_owned.exists());
        assert!(malformed.exists());
        assert!(!old_root_owned.exists());
        assert!(root_file.exists());
        assert!(malformed_dir.exists());
        #[cfg(unix)]
        assert!(symlink.symlink_metadata().is_ok());
        drop(active_lock);
    }

    #[test]
    fn a3_5_2_enospc_mapping_is_exact_and_other_io_is_generic() {
        // Arrange
        let temp = TempDir::new().expect("temp dir");
        let size = 17;

        // Act
        let full = copy_error(std::io::Error::from_raw_os_error(28), size, temp.path());
        let other = copy_error(std::io::Error::from_raw_os_error(5), size, temp.path());

        // Assert
        assert!(
            matches!(full, ArchiveSelectionError::InsufficientStorage { required, .. } if required == size + STORAGE_MARGIN)
        );
        assert_eq!(other, storage(ArchiveStorageOperation::CopySource));
    }
}
