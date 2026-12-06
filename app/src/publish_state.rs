//! Pure publisher state and transitions for the typed ADP publishing flow.
//!
//! This module deliberately has no Leptos, rendering, transport, or clock
//! dependencies.  The UI owns scheduling and feeds correlated responses into
//! these transitions.

use arcadestr_core::adp_publish_contract::{
    AdpLaunchTierIntent, AdpPublishValidationViolation, ArgumentRejection, ArtifactBuildSource,
    AuthoritativeAdpEditMetadata, AuthoritativeAdpEditMetadataPresent, AuthoritativeAdpEditTag,
    AuthoritativeArtifactRejection, AuthoritativeProfileRejection, DisplayNameRejection,
    ListingArtifactIntent, ProfileIdRejection, PublishAdpListingError,
    PublishAdpListingRequestExtension, PublisherLaunchDefault, PublisherLaunchProfile,
};
use arcadestr_core::archive_inspection_contract::{
    ArchiveAccountFailure, ArchiveCandidate, ArchiveFileSelection, ArchiveHandleFailure,
    ArchiveHazardDetail, ArchivePage, ArchiveRequestId, ArchiveSelectionError, ArchiveSelectionId,
    ArchiveSelectionSummary, ArchiveWarningDetail, BuildSelectionRef, SelectableArchiveFile,
    SelectableWorkingDirectory,
};
use arcadestr_core::distribution::{
    parse_platform_tag, ArtifactId, LaunchProfile, LaunchType, PackageFormat, PlatformTarget,
    ProfileId, RelativePath, Sha256Digest, WorkingDir,
};

use crate::tauri_bridge::{PublishAdpListingRequest, PublishAdpListingResult};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchiveOperationIdentity {
    pub request_id: ArchiveRequestId,
    pub owner_npub: String,
    pub operation_generation: u64,
    pub selection_generation: u64,
    pub selection_id: Option<ArchiveSelectionId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Transition<T> {
    Applied(T),
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchiveSelectionState {
    pub owner_npub: String,
    pub selection: Option<ArchiveFileSelection>,
    pub summary: Option<ArchiveSelectionSummary>,
    pub selected_build: Option<BuildSelectionRef>,
    pub error: Option<ArchiveSelectionError>,
    pub queries: ArchiveQueryState,
    pub busy: bool,
    operation_generation: u64,
    selection_generation: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ArchiveQueryState {
    pub files: Option<ArchivePage<SelectableArchiveFile>>,
    pub working_directories: Option<ArchivePage<SelectableWorkingDirectory>>,
    pub candidates: Option<ArchivePage<ArchiveCandidate>>,
    pub hazards: Option<ArchivePage<ArchiveHazardDetail>>,
    pub warnings: Option<ArchivePage<ArchiveWarningDetail>>,
    pub candidate_platform: Option<PlatformTarget>,
    pub loading: bool,
    pub error: Option<ArchiveSelectionError>,
    pub generation: u64,
}

impl ArchiveQueryState {
    fn invalidate(&mut self) {
        self.files = None;
        self.working_directories = None;
        self.candidates = None;
        self.hazards = None;
        self.warnings = None;
        self.candidate_platform = None;
        self.loading = false;
        self.error = None;
        self.generation = self.generation.wrapping_add(1);
    }

    fn invalidate_candidates(&mut self) {
        self.candidates = None;
        self.candidate_platform = None;
        self.loading = false;
        self.error = None;
        self.generation = self.generation.wrapping_add(1);
    }
}

impl ArchiveSelectionState {
    pub(crate) fn new(owner_npub: String) -> Self {
        Self {
            owner_npub,
            selection: None,
            summary: None,
            selected_build: None,
            error: None,
            queries: ArchiveQueryState::default(),
            busy: false,
            operation_generation: 0,
            selection_generation: 0,
        }
    }

    pub(crate) fn begin_picker(
        &mut self,
        request_id: ArchiveRequestId,
    ) -> ArchiveOperationIdentity {
        self.begin_operation(request_id, None)
    }

    pub(crate) fn begin_selection_operation(
        &mut self,
        request_id: ArchiveRequestId,
    ) -> Option<ArchiveOperationIdentity> {
        let selection_id = self.selection.as_ref()?.selection_id.clone();
        Some(self.begin_operation(request_id, Some(selection_id)))
    }

    fn begin_operation(
        &mut self,
        request_id: ArchiveRequestId,
        selection_id: Option<ArchiveSelectionId>,
    ) -> ArchiveOperationIdentity {
        self.operation_generation = self.operation_generation.wrapping_add(1);
        self.busy = true;
        self.error = None;
        ArchiveOperationIdentity {
            request_id,
            owner_npub: self.owner_npub.clone(),
            operation_generation: self.operation_generation,
            selection_generation: self.selection_generation,
            selection_id,
        }
    }

    fn accepts(&self, operation: &ArchiveOperationIdentity) -> bool {
        operation.owner_npub == self.owner_npub
            && operation.operation_generation == self.operation_generation
            && operation.selection_generation == self.selection_generation
            && operation.selection_id.as_ref().is_none_or(|operation_id| {
                self.selection
                    .as_ref()
                    .is_some_and(|selection| &selection.selection_id == operation_id)
            })
    }

    /// Applies picker completion. `Ok(None)` is cancellation. Both cancellation
    /// and picker failure leave the prior selection untouched. A successful
    /// replacement returns the old selection so its opaque handle can be
    /// discarded by the caller.
    pub(crate) fn apply_picker(
        &mut self,
        operation: &ArchiveOperationIdentity,
        response: Result<Option<ArchiveFileSelection>, ArchiveSelectionError>,
    ) -> Transition<Option<ArchiveFileSelection>> {
        if !self.accepts(operation) {
            return Transition::Stale;
        }
        self.busy = false;
        match response {
            Ok(None) => Transition::Applied(None),
            Err(error) => {
                self.apply_operation_error(error);
                Transition::Applied(None)
            }
            Ok(Some(selection)) => {
                let replacement = self.selection.replace(selection);
                self.summary = None;
                self.selected_build = None;
                self.error = None;
                self.queries.invalidate();
                self.selection_generation = self.selection_generation.wrapping_add(1);
                Transition::Applied(replacement)
            }
        }
    }

    pub(crate) fn apply_summary(
        &mut self,
        operation: &ArchiveOperationIdentity,
        response: Result<ArchiveSelectionSummary, ArchiveSelectionError>,
    ) -> Transition<()> {
        if !self.accepts(operation) {
            return Transition::Stale;
        }
        if response.as_ref().is_ok_and(|summary| {
            Some(&summary.selection.selection_id) != operation.selection_id.as_ref()
        }) {
            return Transition::Stale;
        }
        self.busy = false;
        match response {
            Ok(summary) => {
                self.summary = Some(summary);
                self.error = None;
            }
            Err(error) => self.apply_operation_error(error),
        }
        Transition::Applied(())
    }

    pub(crate) fn apply_hash(
        &mut self,
        operation: &ArchiveOperationIdentity,
        response: Result<BuildSelectionRef, ArchiveSelectionError>,
    ) -> Transition<()> {
        if !self.accepts(operation) {
            return Transition::Stale;
        }
        if response
            .as_ref()
            .is_ok_and(|build| Some(&build.selection_id) != operation.selection_id.as_ref())
        {
            return Transition::Stale;
        }
        self.busy = false;
        match response {
            Ok(build) => {
                self.selected_build = Some(build);
                self.error = None;
            }
            Err(error) => self.apply_operation_error(error),
        }
        Transition::Applied(())
    }

    pub(crate) fn invalidate_account(
        &mut self,
        next_owner_npub: String,
        failure: ArchiveAccountFailure,
    ) -> Option<ArchiveFileSelection> {
        self.owner_npub = next_owner_npub;
        self.busy = false;
        let selection = self.selection.take();
        self.summary = None;
        self.queries.invalidate();
        self.selected_build = None;
        self.error = Some(ArchiveSelectionError::Account { failure });
        self.operation_generation = self.operation_generation.wrapping_add(1);
        self.selection_generation = self.selection_generation.wrapping_add(1);
        selection
    }

    fn apply_operation_error(&mut self, error: ArchiveSelectionError) {
        if archive_error_is_terminal(&error) {
            self.selected_build = None;
            self.selection_generation = self.selection_generation.wrapping_add(1);
        }
        self.error = Some(error);
    }

    /// The selected file was inspected and can be published. Its hash comes
    /// later: publishing stages and hashes it first.
    pub(crate) fn file_ready(&self) -> bool {
        self.summary
            .as_ref()
            .filter(|summary| !summary.blocking_hazards)
            .zip(self.selection.as_ref())
            .is_some_and(|(summary, selection)| {
                summary.selection.selection_id == selection.selection_id
            })
    }

    /// A file that is ready but not yet staged and hashed for publishing.
    pub(crate) fn needs_preparing(&self) -> bool {
        self.file_ready() && !self.build_ready()
    }

    /// Restores a selection kept with a saved draft. It must be inspected
    /// again, which also checks the file is still the one that was picked.
    pub(crate) fn restore_selection(&mut self, selection: ArchiveFileSelection) {
        self.selection = Some(selection);
        self.summary = None;
        self.selected_build = None;
        self.error = None;
        self.queries.invalidate();
        self.selection_generation = self.selection_generation.wrapping_add(1);
    }

    /// The file is ready and staged with its hash, so it can be published.
    ///
    /// `expires_at_unix` is intentionally not consulted here. It is display
    /// data and a scheduling hint; only an authoritative backend response may
    /// change selection lifecycle state.
    pub(crate) fn build_ready(&self) -> bool {
        self.summary
            .as_ref()
            .filter(|summary| !summary.blocking_hazards)
            .zip(self.selected_build.as_ref())
            .is_some_and(|(summary, build)| {
                summary.selection.selection_id == build.selection_id
                    && self
                        .selection
                        .as_ref()
                        .is_some_and(|selection| selection.selection_id == build.selection_id)
            })
    }

    pub(crate) fn consume_success(&mut self) -> Option<ArchiveFileSelection> {
        let selection = self.selection.take();
        self.summary = None;
        self.queries.invalidate();
        self.selected_build = None;
        self.error = None;
        self.busy = false;
        self.operation_generation = self.operation_generation.wrapping_add(1);
        self.selection_generation = self.selection_generation.wrapping_add(1);
        selection
    }
}

pub(crate) fn archive_error_is_terminal(error: &ArchiveSelectionError) -> bool {
    matches!(
        error,
        ArchiveSelectionError::Account { .. }
            | ArchiveSelectionError::Handle {
                failure: ArchiveHandleFailure::Unknown
                    | ArchiveHandleFailure::Discarded
                    | ArchiveHandleFailure::MissingStaging
                    | ArchiveHandleFailure::SourceMissing,
                ..
            }
            | ArchiveSelectionError::Expired { .. }
            | ArchiveSelectionError::Mutation { .. }
            | ArchiveSelectionError::DigestMismatch { .. }
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct DraftRowId(u64);

impl DraftRowId {
    #[cfg(test)]
    pub(crate) fn from_raw(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ArchiveBoundChoice<T> {
    pub selection_id: ArchiveSelectionId,
    pub value: T,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(bound(
    serialize = "T: serde::Serialize",
    deserialize = "T: serde::Deserialize<'de>"
))]
pub(crate) struct ArchivePathDraft<T> {
    pub text: String,
    /// Selections are kept with the draft, so a confirmed path is too. It
    /// only applies while its selection is the build's selection.
    #[serde(default)]
    pub confirmed: Option<ArchiveBoundChoice<T>>,
    #[serde(skip)]
    pub authoritative_value: Option<T>,
    pub stale: bool,
}

impl<T: Clone> ArchivePathDraft<T> {
    pub(crate) fn confirm(
        &mut self,
        selection_id: ArchiveSelectionId,
        value: T,
        canonical_text: String,
    ) {
        self.text = canonical_text;
        self.confirmed = Some(ArchiveBoundChoice {
            selection_id,
            value,
        });
        self.authoritative_value = None;
        self.stale = false;
    }

    fn current_value(&self, selection_id: Option<&ArchiveSelectionId>) -> Option<T> {
        if self.stale {
            return None;
        }
        match selection_id {
            Some(selection_id) => self
                .confirmed
                .as_ref()
                .filter(|confirmed| &confirmed.selection_id == selection_id)
                .map(|confirmed| confirmed.value.clone()),
            None => self.authoritative_value.clone(),
        }
    }

    fn mark_stale(&mut self) {
        if self.confirmed.is_some() || self.authoritative_value.is_some() {
            self.stale = true;
        }
    }
}

// ---------------------------------------------------------------------------
// Builds (ADP artifacts)
// ---------------------------------------------------------------------------

/// An artifact the authoritative listing already signed for this build slot.
/// It is republished unchanged unless the publisher selects a replacement.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ExistingArtifactDraft {
    pub digest: String,
    pub format: PackageFormat,
}

/// Persistable part of one build slot: its artifact ID and targets.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BuildDraft {
    pub row_id: DraftRowId,
    /// Stable artifact ID. Empty means "derive from the first target".
    pub artifact_id: String,
    /// Canonical `<os>-<arch>` targets this archive runs on.
    pub targets: Vec<String>,
    #[serde(default)]
    pub existing: Option<ExistingArtifactDraft>,
}

impl BuildDraft {
    pub(crate) fn empty(row_id: DraftRowId) -> Self {
        Self {
            row_id,
            artifact_id: String::new(),
            targets: Vec::new(),
            existing: None,
        }
    }

    /// The artifact ID that will be published: the explicit one, otherwise the
    /// first target's operating system, otherwise a row-derived fallback.
    pub(crate) fn effective_artifact_id(&self) -> String {
        let explicit = self.artifact_id.trim();
        if !explicit.is_empty() {
            return explicit.to_string();
        }
        self.targets
            .first()
            .and_then(|target| parse_platform_tag(target))
            .map(|target| target.os)
            .unwrap_or_else(|| format!("build-{}", self.row_id.0))
    }
}

/// One build slot: its draft plus the archive selected for it in this session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BuildState {
    pub draft: BuildDraft,
    pub archive: ArchiveSelectionState,
}

impl BuildState {
    /// The selection a fresh build is bound to, if its archive is ready.
    pub(crate) fn ready_selection_id(&self) -> Option<&ArchiveSelectionId> {
        self.archive
            .file_ready()
            .then_some(self.archive.selection.as_ref())
            .flatten()
            .map(|selection| &selection.selection_id)
    }

    /// Detected format of the selected archive, else the signed format.
    pub(crate) fn package_format(&self) -> Option<PackageFormat> {
        self.archive
            .summary
            .as_ref()
            .filter(|_| self.archive.selection.is_some())
            .map(|summary| summary.detected_format.clone())
            .or_else(|| {
                self.draft
                    .existing
                    .as_ref()
                    .map(|existing| existing.format.clone())
            })
    }
}

/// Whether a build has a file to publish: a ready new archive, else the
/// signed one when no replacement is pending.
fn build_has_file(build: &BuildState) -> bool {
    if build.archive.selection.is_some() {
        return build.archive.file_ready();
    }
    build.draft.existing.is_some()
}

/// The digest a build will publish, once known. A new archive has one only
/// after publishing staged it.
fn build_digest(build: &BuildState) -> Option<String> {
    if build.archive.selection.is_some() {
        return build
            .archive
            .build_ready()
            .then_some(build.archive.selected_build.as_ref())
            .flatten()
            .map(|selected| selected.sha256.as_str().to_string());
    }
    build
        .draft
        .existing
        .as_ref()
        .map(|existing| existing.digest.clone())
}

/// Why the build list cannot yet be turned into publication artifacts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ArtifactDraftError {
    Violation(AdpPublishValidationViolation),
    Archive(ArchiveSelectionError),
}

/// Converts build slots into the artifacts a publication declares.
pub(crate) fn artifacts_result(
    builds: &[BuildState],
) -> Result<Vec<ListingArtifactIntent>, ArtifactDraftError> {
    use AdpPublishValidationViolation as V;
    if builds.is_empty() {
        return Err(ArtifactDraftError::Violation(V::MissingArtifact));
    }
    let mut artifacts = Vec::<ListingArtifactIntent>::with_capacity(builds.len());
    let mut covered = Vec::<PlatformTarget>::new();
    for build in builds {
        let raw_id = build.draft.effective_artifact_id();
        let id = ArtifactId::parse(&raw_id).map_err(|_| {
            ArtifactDraftError::Violation(V::MalformedArtifact {
                artifact_id: raw_id.clone(),
                rejection: AuthoritativeArtifactRejection::ArtifactId(
                    ProfileIdRejection::InvalidGrammar,
                ),
            })
        })?;
        if artifacts.iter().any(|existing| existing.id == id) {
            return Err(ArtifactDraftError::Violation(V::DuplicateArtifactId {
                artifact_id: id,
            }));
        }
        if build.draft.targets.is_empty() {
            return Err(ArtifactDraftError::Violation(V::EmptyArtifactTargets {
                artifact_id: id,
            }));
        }
        let mut targets = Vec::with_capacity(build.draft.targets.len());
        for raw in &build.draft.targets {
            let target = parse_platform_tag(raw).ok_or_else(|| {
                ArtifactDraftError::Violation(V::InvalidArtifactTarget {
                    artifact_id: raw_id.clone(),
                    target: raw.clone(),
                })
            })?;
            if covered.contains(&target) {
                return Err(ArtifactDraftError::Violation(
                    V::OverlappingArtifactTarget { target },
                ));
            }
            covered.push(target.clone());
            targets.push(target);
        }
        let (source, format) = match (
            build
                .archive
                .selected_build
                .as_ref()
                .filter(|_| build.archive.build_ready()),
            build.draft.existing.as_ref(),
        ) {
            (Some(selected), _) => (
                ArtifactBuildSource::Selected {
                    build: selected.clone(),
                },
                build.package_format(),
            ),
            (None, Some(existing)) if build.archive.selection.is_none() => (
                ArtifactBuildSource::Existing {
                    digest: existing.digest.clone(),
                },
                Some(existing.format.clone()),
            ),
            _ => {
                return Err(ArtifactDraftError::Archive(
                    ArchiveSelectionError::SelectedBuildRequired,
                ))
            }
        };
        let format = format.ok_or(ArtifactDraftError::Archive(
            ArchiveSelectionError::SelectedBuildRequired,
        ))?;
        artifacts.push(ListingArtifactIntent {
            id,
            format,
            targets,
            source,
        });
    }
    Ok(artifacts)
}

// ---------------------------------------------------------------------------
// Launch profiles
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LaunchProfileDraft {
    /// Stable UI identity: live edits to `profile_id` must never change which
    /// row is reordered or removed.
    pub row_id: DraftRowId,
    /// The build slot whose archive contains this profile's executable.
    pub build_row: DraftRowId,
    pub profile_id: String,
    pub display_name: String,
    pub executable: ArchivePathDraft<RelativePath>,
    pub working_dir: ArchivePathDraft<WorkingDir>,
    pub arguments: Vec<String>,
    pub launch_type: LaunchType,
    /// Loaded from the signed listing. Installed copies remember a published
    /// profile ID, so it is never regenerated; new profiles get theirs from
    /// [`PublishState::assign_automatic_ids`].
    #[serde(default)]
    pub published: bool,
}

/// Lowercase slug of a display name: "Play (Vulkan)" -> "play-vulkan".
/// Always matches the shared ID grammar when non-empty.
pub(crate) fn slug_id(text: &str) -> String {
    let mut slug = String::new();
    for character in text.chars() {
        let lower = character.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.chars()
        .take(ID_BASE_MAX)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string()
}

/// Leaves room for a "-NN" suffix inside the 64-character ID limit.
const ID_BASE_MAX: usize = 60;

/// First candidate nobody uses, else the first one with "-2", "-3", ...
fn unique_id(candidates: &[String], taken: &[String]) -> String {
    if let Some(free) = candidates
        .iter()
        .find(|candidate| !candidate.is_empty() && !taken.contains(candidate))
    {
        return free.clone();
    }
    let base = candidates
        .iter()
        .find(|candidate| !candidate.is_empty())
        .cloned()
        .unwrap_or_else(|| "build".to_string());
    (2..)
        .map(|index| format!("{base}-{index}"))
        .find(|candidate| !taken.contains(candidate))
        .unwrap_or(base)
}

/// "linux" when every target shares an OS, then "linux-x86_64" if that's taken.
fn automatic_build_id_candidates(build: &BuildDraft) -> Vec<String> {
    let targets = build
        .targets
        .iter()
        .filter_map(|target| parse_platform_tag(target))
        .collect::<Vec<_>>();
    let Some(first) = targets.first() else {
        return vec!["build".to_string()];
    };
    if targets.iter().all(|target| target.os == first.os) {
        vec![
            slug_id(&first.os),
            slug_id(&format!("{}-{}", first.os, first.arch)),
        ]
    } else {
        vec!["build".to_string()]
    }
}

fn automatic_profile_id(profile: &LaunchProfileDraft) -> String {
    let from_name = slug_id(&profile.display_name);
    if !from_name.is_empty() {
        return from_name;
    }
    match profile.launch_type {
        LaunchType::Game => "play".to_string(),
        LaunchType::Config => "settings".to_string(),
        LaunchType::Server => "server".to_string(),
        LaunchType::Editor => "editor".to_string(),
        LaunchType::Tool => "tool".to_string(),
    }
}

impl LaunchProfileDraft {
    /// Published profiles keep their signed ID; see [`Self::published`].
    /// Drafts saved before the flag existed still carry signed paths.
    pub(crate) fn id_is_fixed(&self) -> bool {
        self.published || self.executable.authoritative_value.is_some()
    }

    pub(crate) fn empty(row_id: DraftRowId, build_row: DraftRowId) -> Self {
        Self {
            row_id,
            build_row,
            profile_id: String::new(),
            display_name: String::new(),
            executable: ArchivePathDraft {
                text: String::new(),
                confirmed: None,
                authoritative_value: None,
                stale: false,
            },
            working_dir: ArchivePathDraft {
                text: ".".to_string(),
                confirmed: None,
                authoritative_value: None,
                stale: false,
            },
            arguments: Vec::new(),
            launch_type: LaunchType::Game,
            published: false,
        }
    }

    fn to_profile_result(
        &self,
        selection_id: Option<&ArchiveSelectionId>,
    ) -> Result<LaunchProfile, AdpPublishValidationViolation> {
        let id = ProfileId::parse(&self.profile_id).map_err(|_| {
            AdpPublishValidationViolation::MalformedLaunchProfile {
                profile_id: self.profile_id.clone(),
                rejection: AuthoritativeProfileRejection::ProfileId(
                    ProfileIdRejection::InvalidGrammar,
                ),
            }
        })?;
        arcadestr_core::distribution::validation::validate_display_name(&self.display_name)
            .map_err(
                |error| AdpPublishValidationViolation::InvalidLaunchDisplayName {
                    profile_id: self.profile_id.clone(),
                    reason: match error {
                        arcadestr_core::distribution::DisplayNameError::InvalidLength => {
                            DisplayNameRejection::InvalidLength
                        }
                        arcadestr_core::distribution::DisplayNameError::ControlCharacter => {
                            DisplayNameRejection::ControlCharacter
                        }
                    },
                },
            )?;
        arcadestr_core::distribution::validation::validate_arguments(&self.arguments).map_err(
            |error| AdpPublishValidationViolation::InvalidLaunchArguments {
                profile_id: self.profile_id.clone(),
                reason: match error {
                    arcadestr_core::distribution::ArgumentError::InvalidJsonShape => {
                        ArgumentRejection::InvalidJsonShape
                    }
                    arcadestr_core::distribution::ArgumentError::TooMany => {
                        ArgumentRejection::TooMany
                    }
                    arcadestr_core::distribution::ArgumentError::ElementTooLong => {
                        ArgumentRejection::ElementTooLong
                    }
                    arcadestr_core::distribution::ArgumentError::ContainsNul => {
                        ArgumentRejection::ContainsNul
                    }
                },
            },
        )?;
        Ok(LaunchProfile {
            id,
            display_name: self.display_name.clone(),
            executable: self.executable.current_value(selection_id).ok_or_else(|| {
                AdpPublishValidationViolation::MalformedLaunchProfile {
                    profile_id: self.profile_id.clone(),
                    rejection: AuthoritativeProfileRejection::MissingRequiredElement,
                }
            })?,
            working_dir: self
                .working_dir
                .current_value(selection_id)
                .ok_or_else(|| AdpPublishValidationViolation::MalformedLaunchProfile {
                    profile_id: self.profile_id.clone(),
                    rejection: AuthoritativeProfileRejection::MissingRequiredElement,
                })?,
            arguments: self.arguments.clone(),
            launch_type: self.launch_type.clone(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProfileDraftError {
    InvalidId,
    DuplicateId,
    InvalidDisplayName,
    InvalidArguments,
    ExecutableNotConfirmed,
    WorkingDirectoryNotConfirmed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProfileValidation {
    pub row_id: DraftRowId,
    pub errors: Vec<ProfileDraftError>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LaunchTierDraft {
    /// Union of every build's targets, in build order. Derived from the builds
    /// by [`PublishState::sync_launch_targets`]; never edited directly.
    pub platforms: Vec<String>,
    /// Targets of each build slot. Derived like `platforms`.
    #[serde(default)]
    pub build_targets: Vec<(DraftRowId, Vec<String>)>,
    pub profiles: Vec<LaunchProfileDraft>,
    /// Canonical listing target to stable profile-row assignments. Profile IDs
    /// remain editable, so they cannot safely identify assignments in-form.
    pub publisher_default_assignments: Vec<PublisherDefaultAssignmentDraft>,
    /// Rows whose target controls are open. This permits an explicit multi-target
    /// choice without inventing an assignment before the publisher chooses.
    pub automatic_profile_rows: Vec<DraftRowId>,
    next_row_id: u64,
    candidate_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PublisherDefaultAssignmentDraft {
    pub target: String,
    pub row_id: DraftRowId,
}

impl Default for LaunchTierDraft {
    fn default() -> Self {
        Self {
            platforms: Vec::new(),
            build_targets: Vec::new(),
            profiles: Vec::new(),
            publisher_default_assignments: Vec::new(),
            automatic_profile_rows: Vec::new(),
            next_row_id: 1,
            candidate_generation: 0,
        }
    }
}

impl LaunchTierDraft {
    pub(crate) fn add_profile(&mut self, build_row: DraftRowId) -> DraftRowId {
        let id = DraftRowId(self.next_row_id);
        self.next_row_id = self.next_row_id.wrapping_add(1);
        self.profiles.push(LaunchProfileDraft::empty(id, build_row));
        id
    }

    pub(crate) fn remove_profile(&mut self, row_id: DraftRowId) -> Option<LaunchProfileDraft> {
        let index = self.profiles.iter().position(|row| row.row_id == row_id)?;
        let removed = self.profiles.remove(index);
        // Do not silently move signed Play actions to another game.
        self.publisher_default_assignments
            .retain(|assignment| assignment.row_id != row_id);
        self.automatic_profile_rows
            .retain(|selected| *selected != row_id);
        Some(removed)
    }

    /// Profiles belonging to one build slot, in their signed order.
    pub(crate) fn profiles_for_build(
        &self,
        build_row: DraftRowId,
    ) -> impl Iterator<Item = &LaunchProfileDraft> {
        self.profiles
            .iter()
            .filter(move |profile| profile.build_row == build_row)
    }

    /// Targets a profile can be the automatic Play action for: its build's.
    pub(crate) fn profile_targets(&self, row_id: DraftRowId) -> Vec<String> {
        let Some(profile) = self
            .profiles
            .iter()
            .find(|profile| profile.row_id == row_id)
        else {
            return Vec::new();
        };
        self.build_targets
            .iter()
            .find(|(build_row, _)| *build_row == profile.build_row)
            .map(|(_, targets)| targets.clone())
            .unwrap_or_default()
    }

    pub(crate) fn profile_has_publisher_defaults(&self, row_id: DraftRowId) -> bool {
        self.automatic_profile_rows.contains(&row_id)
    }

    /// Enables or disables a profile's automatic Play mapping. A build with a
    /// single target is unambiguous and is assigned immediately; multi-target
    /// builds wait for an explicit target choice from the publisher.
    pub(crate) fn set_publisher_default_profile(
        &mut self,
        row_id: DraftRowId,
        enabled: bool,
    ) -> bool {
        let selectable = self
            .profiles
            .iter()
            .any(|profile| profile.row_id == row_id && profile.launch_type == LaunchType::Game);
        if !selectable {
            return false;
        }
        let targets = self.profile_targets(row_id);
        if !enabled {
            self.publisher_default_assignments
                .retain(|assignment| assignment.row_id != row_id);
            self.automatic_profile_rows
                .retain(|selected| *selected != row_id);
        } else if targets.len() == 1 {
            if !self.automatic_profile_rows.contains(&row_id) {
                self.automatic_profile_rows.push(row_id);
            }
            return self.assign_publisher_default(row_id, &targets[0], true);
        } else if !self.automatic_profile_rows.contains(&row_id) {
            self.automatic_profile_rows.push(row_id);
        }
        true
    }

    /// Assigns one target of the profile's build. Occupied targets move
    /// atomically from their previous profile; no replacement is selected on removal.
    pub(crate) fn assign_publisher_default(
        &mut self,
        row_id: DraftRowId,
        target: &str,
        assigned: bool,
    ) -> bool {
        let selectable = self
            .profiles
            .iter()
            .any(|profile| profile.row_id == row_id && profile.launch_type == LaunchType::Game);
        if !selectable
            || !self
                .profile_targets(row_id)
                .iter()
                .any(|value| value == target)
        {
            return false;
        }
        let displaced_rows = self
            .publisher_default_assignments
            .iter()
            .filter(|assignment| assignment.target == target && assignment.row_id != row_id)
            .map(|assignment| assignment.row_id)
            .collect::<Vec<_>>();
        self.publisher_default_assignments.retain(|assignment| {
            if assigned {
                assignment.target != target
            } else {
                assignment.target != target || assignment.row_id != row_id
            }
        });
        if assigned {
            if !self.automatic_profile_rows.contains(&row_id) {
                self.automatic_profile_rows.push(row_id);
            }
            self.publisher_default_assignments
                .push(PublisherDefaultAssignmentDraft {
                    target: target.to_string(),
                    row_id,
                });
        } else if !self
            .publisher_default_assignments
            .iter()
            .any(|assignment| assignment.row_id == row_id)
        {
            self.automatic_profile_rows
                .retain(|selected| *selected != row_id);
        }
        for displaced in displaced_rows {
            if !self
                .publisher_default_assignments
                .iter()
                .any(|assignment| assignment.row_id == displaced)
            {
                self.automatic_profile_rows
                    .retain(|selected| *selected != displaced);
            }
        }
        true
    }

    pub(crate) fn set_profile_launch_type(
        &mut self,
        row_id: DraftRowId,
        launch_type: LaunchType,
    ) -> bool {
        let Some(profile) = self
            .profiles
            .iter_mut()
            .find(|profile| profile.row_id == row_id)
        else {
            return false;
        };
        profile.launch_type = launch_type;
        if profile.launch_type != LaunchType::Game {
            self.publisher_default_assignments
                .retain(|assignment| assignment.row_id != row_id);
            self.automatic_profile_rows
                .retain(|selected| *selected != row_id);
        }
        true
    }

    pub(crate) fn reorder_profile(&mut self, row_id: DraftRowId, target: usize) -> bool {
        let Some(source) = self.profiles.iter().position(|row| row.row_id == row_id) else {
            return false;
        };
        if target >= self.profiles.len() {
            return false;
        }
        let row = self.profiles.remove(source);
        self.profiles.insert(target, row);
        true
    }

    /// Applies the builds' targets. Assignments to targets that left a
    /// profile's build are dropped rather than silently moved.
    pub(crate) fn replace_build_targets(&mut self, build_targets: Vec<(DraftRowId, Vec<String>)>) {
        if self.build_targets == build_targets {
            return;
        }
        let mut platforms = Vec::<String>::new();
        for target in build_targets.iter().flat_map(|(_, targets)| targets) {
            if !platforms.contains(target) {
                platforms.push(target.clone());
            }
        }
        self.platforms = platforms;
        self.build_targets = build_targets;
        let assignments = std::mem::take(&mut self.publisher_default_assignments);
        self.publisher_default_assignments = assignments
            .into_iter()
            .filter(|assignment| {
                self.profile_targets(assignment.row_id)
                    .contains(&assignment.target)
            })
            .collect();
        let retained = self
            .automatic_profile_rows
            .iter()
            .copied()
            .filter(|row_id| {
                self.publisher_default_assignments
                    .iter()
                    .any(|assignment| assignment.row_id == *row_id)
                    || self.profile_targets(*row_id).len() > 1
            })
            .collect();
        self.automatic_profile_rows = retained;
        self.candidate_generation = self.candidate_generation.wrapping_add(1);
    }

    /// Drops profiles of a removed build together with their assignments.
    fn remove_build(&mut self, build_row: DraftRowId) {
        let removed = self
            .profiles
            .iter()
            .filter(|profile| profile.build_row == build_row)
            .map(|profile| profile.row_id)
            .collect::<Vec<_>>();
        for row_id in removed {
            self.remove_profile(row_id);
        }
    }

    pub(crate) fn candidate_generation(&self) -> u64 {
        self.candidate_generation
    }

    /// Marks bindings stale for every profile of one build after its archive changed.
    pub(crate) fn mark_build_bindings_stale(&mut self, build_row: DraftRowId) {
        for profile in self
            .profiles
            .iter_mut()
            .filter(|profile| profile.build_row == build_row)
        {
            profile.executable.mark_stale();
            profile.working_dir.mark_stale();
        }
    }

    pub(crate) fn live_profile_validation(&self) -> Vec<ProfileValidation> {
        self.profiles
            .iter()
            .map(|profile| {
                let mut errors = Vec::new();
                let parsed_id = ProfileId::parse(&profile.profile_id);
                if parsed_id.is_err() {
                    errors.push(ProfileDraftError::InvalidId);
                } else if self
                    .profiles
                    .iter()
                    .filter(|other| other.profile_id == profile.profile_id)
                    .count()
                    > 1
                {
                    errors.push(ProfileDraftError::DuplicateId);
                }
                if arcadestr_core::distribution::validation::validate_display_name(
                    &profile.display_name,
                )
                .is_err()
                {
                    errors.push(ProfileDraftError::InvalidDisplayName);
                }
                if arcadestr_core::distribution::validation::validate_arguments(&profile.arguments)
                    .is_err()
                {
                    errors.push(ProfileDraftError::InvalidArguments);
                }
                if (profile.executable.confirmed.is_none()
                    && profile.executable.authoritative_value.is_none())
                    || profile.executable.stale
                {
                    errors.push(ProfileDraftError::ExecutableNotConfirmed);
                }
                if (profile.working_dir.confirmed.is_none()
                    && profile.working_dir.authoritative_value.is_none())
                    || profile.working_dir.stale
                {
                    errors.push(ProfileDraftError::WorkingDirectoryNotConfirmed);
                }
                ProfileValidation {
                    row_id: profile.row_id,
                    errors,
                }
            })
            .collect()
    }

    /// The sole wire conversion. It returns either a complete validated tier
    /// or an error; an incomplete/partially valid tier has no representation.
    pub(crate) fn to_intent_result(
        &self,
        builds: &[BuildState],
    ) -> Result<AdpLaunchTierIntent, AdpPublishValidationViolation> {
        use AdpPublishValidationViolation as V;
        if builds.is_empty() {
            return Err(V::MissingArtifact);
        }
        let mut launch_profiles = Vec::<PublisherLaunchProfile>::with_capacity(self.profiles.len());
        for draft in &self.profiles {
            let build = builds
                .iter()
                .find(|build| build.draft.row_id == draft.build_row);
            let profile =
                draft.to_profile_result(build.and_then(BuildState::ready_selection_id))?;
            let Some(build) = build else {
                return Err(V::UnknownLaunchArtifact {
                    profile_id: profile.id,
                    artifact_id: String::new(),
                });
            };
            let raw_artifact_id = build.draft.effective_artifact_id();
            let artifact_id =
                ArtifactId::parse(&raw_artifact_id).map_err(|_| V::UnknownLaunchArtifact {
                    profile_id: profile.id.clone(),
                    artifact_id: raw_artifact_id.clone(),
                })?;
            if launch_profiles
                .iter()
                .any(|existing| existing.profile.id == profile.id)
            {
                return Err(V::DuplicateLaunchProfileId {
                    profile_id: profile.id,
                });
            }
            launch_profiles.push(PublisherLaunchProfile {
                artifact_id,
                profile,
            });
        }
        for build in builds {
            if !self.profiles.iter().any(|profile| {
                profile.build_row == build.draft.row_id && profile.launch_type == LaunchType::Game
            }) {
                let raw = build.draft.effective_artifact_id();
                return Err(match ArtifactId::parse(&raw) {
                    Ok(artifact_id) => V::ArtifactWithoutGameProfile { artifact_id },
                    Err(_) => V::MissingGameLaunchProfile,
                });
            }
        }
        if self.publisher_default_assignments.is_empty() {
            return Err(V::MissingLaunchDefault);
        }
        let mut platforms = Vec::<PlatformTarget>::new();
        for raw in &self.platforms {
            let target = parse_platform_tag(raw).ok_or_else(|| V::InvalidLaunchPlatform {
                platform: raw.clone(),
            })?;
            if !platforms.contains(&target) {
                platforms.push(target);
            }
        }
        let mut assignments = Vec::<(usize, PlatformTarget)>::new();
        for assignment in &self.publisher_default_assignments {
            let Some(profile_index) = self
                .profiles
                .iter()
                .position(|profile| profile.row_id == assignment.row_id)
            else {
                return Err(V::MissingLaunchDefault);
            };
            let profile = &launch_profiles[profile_index].profile;
            if profile.launch_type != LaunchType::Game {
                return Err(V::NonGameLaunchDefault {
                    profile_id: profile.id.clone(),
                });
            }
            let target = parse_platform_tag(&assignment.target).ok_or_else(|| {
                V::InvalidLaunchDefaultTarget {
                    target: assignment.target.clone(),
                }
            })?;
            if !platforms.contains(&target) {
                return Err(V::UndeclaredLaunchDefaultTarget { target });
            }
            if !self
                .profile_targets(assignment.row_id)
                .contains(&assignment.target)
            {
                return Err(V::LaunchDefaultOutsideArtifact {
                    profile_id: profile.id.clone(),
                    target,
                });
            }
            if assignments.iter().any(|(_, existing)| existing == &target) {
                return Err(V::OverlappingLaunchDefaultTarget { target });
            }
            assignments.push((profile_index, target));
        }
        for target in &platforms {
            if !assignments.iter().any(|(_, assigned)| assigned == target) {
                return Err(V::UncoveredLaunchDefaultTarget {
                    target: target.clone(),
                });
            }
        }
        let publisher_defaults = launch_profiles
            .iter()
            .enumerate()
            .filter_map(|(profile_index, entry)| {
                let targets = platforms
                    .iter()
                    .filter(|target| {
                        assignments.iter().any(|(assigned_index, assigned_target)| {
                            *assigned_index == profile_index && assigned_target == *target
                        })
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                (!targets.is_empty()).then(|| PublisherLaunchDefault {
                    profile_id: entry.profile.id.clone(),
                    targets,
                })
            })
            .collect();
        Ok(AdpLaunchTierIntent {
            launch_profiles,
            publisher_defaults,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum LaunchMode {
    DownloadOnly,
    Launchable(LaunchTierDraft),
}

impl LaunchMode {
    pub(crate) fn to_wire_result(
        &self,
        builds: &[BuildState],
    ) -> Result<Option<AdpLaunchTierIntent>, AdpPublishValidationViolation> {
        match self {
            Self::DownloadOnly => Ok(None),
            Self::Launchable(draft) => draft.to_intent_result(builds).map(Some),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InvalidAuthority {
    MissingEventId,
    /// The original typed boundary failure is retained for diagnostics and
    /// retry policy rather than flattened into display text.
    Failure(PublishAdpListingError),
}

/// Seven required semantic authority outcomes plus a typed invalid-authority
/// state for signed-event failures outside the artifact and launch tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AuthoritativeEditState {
    Loading,
    RelayError(PublishAdpListingError),
    NotFound(PublishAdpListingError),
    Absent,
    PresentValid(AuthoritativeAdpEditMetadataPresent),
    PresentDefective(AuthoritativeAdpEditMetadataPresent),
    Stale(PublishAdpListingError),
    InvalidAuthority(InvalidAuthority),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AuthorityRequestIdentity {
    pub owner_npub: String,
    pub generation: u64,
    pub expected_event_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AuthoritativeEditModel {
    pub owner_npub: String,
    pub state: AuthoritativeEditState,
    pub draft: LaunchMode,
    /// Build slots projected from the signed artifacts.
    pub builds: Vec<BuildDraft>,
    generation: u64,
    next_row_id: u64,
}

impl AuthoritativeEditModel {
    pub(crate) fn new(owner_npub: String, draft: LaunchMode) -> Self {
        Self {
            owner_npub,
            state: AuthoritativeEditState::Loading,
            draft,
            builds: Vec::new(),
            generation: 0,
            next_row_id: 1,
        }
    }

    pub(crate) fn begin_load(
        &mut self,
        expected_event_id: Option<String>,
    ) -> Option<AuthorityRequestIdentity> {
        let Some(expected_event_id) = expected_event_id.filter(|id| !id.is_empty()) else {
            self.state = AuthoritativeEditState::InvalidAuthority(InvalidAuthority::MissingEventId);
            return None;
        };
        self.generation = self.generation.wrapping_add(1);
        self.state = AuthoritativeEditState::Loading;
        Some(AuthorityRequestIdentity {
            owner_npub: self.owner_npub.clone(),
            generation: self.generation,
            expected_event_id,
        })
    }

    pub(crate) fn apply_response(
        &mut self,
        request: &AuthorityRequestIdentity,
        response: Result<AuthoritativeAdpEditMetadata, PublishAdpListingError>,
    ) -> Transition<()> {
        if request.owner_npub != self.owner_npub || request.generation != self.generation {
            return Transition::Stale;
        }

        match response {
            Ok(AuthoritativeAdpEditMetadata::Absent) => {
                self.state = AuthoritativeEditState::Absent;
                self.draft = LaunchMode::DownloadOnly;
                self.builds = Vec::new();
            }
            Ok(AuthoritativeAdpEditMetadata::Present(metadata)) => {
                let (builds, draft) = project_authoritative_draft(&metadata, &mut self.next_row_id);
                self.builds = builds;
                self.draft = draft;
                self.state = if metadata.defects.is_empty() {
                    AuthoritativeEditState::PresentValid(metadata)
                } else {
                    AuthoritativeEditState::PresentDefective(metadata)
                };
            }
            Err(error) => self.state = authority_error_state(error),
        }
        Transition::Applied(())
    }
}

fn authority_error_state(error: PublishAdpListingError) -> AuthoritativeEditState {
    match error {
        error @ (PublishAdpListingError::AuthoritativeRelayRefetchFailure { .. }
        | PublishAdpListingError::Relay { .. }
        | PublishAdpListingError::Transport { .. }) => AuthoritativeEditState::RelayError(error),
        error @ PublishAdpListingError::AuthoritativeListingNotFound { .. } => {
            AuthoritativeEditState::NotFound(error)
        }
        error @ PublishAdpListingError::StaleExpectedEventId { .. } => {
            AuthoritativeEditState::Stale(error)
        }
        other => invalid_authority(InvalidAuthority::Failure(other)),
    }
}

fn invalid_authority(failure: InvalidAuthority) -> AuthoritativeEditState {
    AuthoritativeEditState::InvalidAuthority(failure)
}

/// Projects signed artifacts into build slots and signed launch metadata into
/// a launch draft bound to those slots. Build row IDs and profile row IDs come
/// from one counter so they never collide.
fn project_authoritative_draft(
    metadata: &AuthoritativeAdpEditMetadataPresent,
    next_row_id: &mut u64,
) -> (Vec<BuildDraft>, LaunchMode) {
    let mut next = || {
        let row = DraftRowId(*next_row_id);
        *next_row_id = next_row_id.wrapping_add(1);
        row
    };
    let mut artifact_tags = metadata
        .tags
        .iter()
        .filter_map(|tag| match tag {
            AuthoritativeAdpEditTag::Artifact {
                event_tag_index,
                artifact: Some(artifact),
                ..
            } => Some((*event_tag_index, artifact)),
            _ => None,
        })
        .collect::<Vec<_>>();
    artifact_tags.sort_by_key(|(index, _)| *index);
    let mut builds = Vec::<BuildDraft>::new();
    for (_, artifact) in artifact_tags {
        if builds
            .iter()
            .any(|build| build.artifact_id == artifact.id.as_str())
        {
            continue;
        }
        builds.push(BuildDraft {
            row_id: next(),
            artifact_id: artifact.id.as_str().to_string(),
            targets: artifact.targets.iter().map(platform_text).collect(),
            existing: artifact.format.clone().map(|format| ExistingArtifactDraft {
                digest: artifact.digest.clone(),
                format,
            }),
        });
    }

    let mut profiles: Vec<_> = metadata
        .tags
        .iter()
        .filter_map(|tag| match tag {
            AuthoritativeAdpEditTag::Launch {
                event_tag_index,
                profile: Some(profile),
                valid_artifact_id: Some(artifact_id),
                ..
            } => Some((*event_tag_index, profile, artifact_id)),
            _ => None,
        })
        .collect();
    profiles.sort_by_key(|(index, _, _)| *index);
    if profiles.is_empty() {
        return (builds, LaunchMode::DownloadOnly);
    }
    let profiles: Vec<_> = profiles
        .into_iter()
        .filter_map(|(_, profile, artifact_id)| {
            let build_row = builds
                .iter()
                .find(|build| build.artifact_id == artifact_id.as_str())?
                .row_id;
            Some(LaunchProfileDraft {
                row_id: next(),
                build_row,
                profile_id: profile.id.as_str().to_string(),
                display_name: profile.display_name.clone(),
                executable: ArchivePathDraft {
                    text: profile.executable.as_str().to_string(),
                    confirmed: None,
                    authoritative_value: Some(profile.executable.clone()),
                    stale: false,
                },
                working_dir: ArchivePathDraft {
                    text: profile.working_dir.as_str().to_string(),
                    confirmed: None,
                    authoritative_value: Some(profile.working_dir.clone()),
                    stale: false,
                },
                arguments: profile.arguments.clone(),
                launch_type: profile.launch_type.clone(),
                published: true,
            })
        })
        .collect();

    let overlapping_targets = metadata
        .defects
        .iter()
        .filter_map(|defect| match defect {
            arcadestr_core::adp_publish_contract::AuthoritativeAdpEditDefect::OverlappingLaunchDefaultTarget {
                target,
                ..
            } => Some(platform_text(target)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let publisher_default_assignments = metadata
        .publisher_defaults
        .iter()
        .filter_map(|default| {
            profiles
                .iter()
                .find(|profile| profile.profile_id == default.profile_id.as_str())
                .map(|profile| (profile.row_id, &default.targets))
        })
        .flat_map(|(row_id, targets)| {
            let overlapping_targets = overlapping_targets.clone();
            targets.iter().filter_map(move |target| {
                let target = platform_text(target);
                (!overlapping_targets.contains(&target))
                    .then_some(PublisherDefaultAssignmentDraft { target, row_id })
            })
        })
        .collect::<Vec<_>>();
    let automatic_profile_rows =
        publisher_default_assignments
            .iter()
            .fold(Vec::new(), |mut rows, assignment| {
                if !rows.contains(&assignment.row_id) {
                    rows.push(assignment.row_id);
                }
                rows
            });

    let mut tier = LaunchTierDraft {
        platforms: Vec::new(),
        build_targets: Vec::new(),
        profiles,
        publisher_default_assignments,
        automatic_profile_rows,
        next_row_id: *next_row_id,
        candidate_generation: 0,
    };
    // Assignments survive only where they fall inside the profile's build.
    tier.replace_build_targets(
        builds
            .iter()
            .map(|build| (build.row_id, build.targets.clone()))
            .collect(),
    );
    (builds, LaunchMode::Launchable(tier))
}

fn platform_text(platform: &PlatformTarget) -> String {
    format!("{}-{}", platform.os, platform.arch)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedPublish {
    pub request: PublishAdpListingRequest,
    pub extension: PublishAdpListingRequestExtension,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PublishAttempt {
    pub prepared: Option<PreparedPublish>,
    pub error: Option<PublishAdpListingError>,
    pub result: Option<PublishAdpListingResult>,
    pub partial_successful_servers: Vec<String>,
    pub in_flight: bool,
}

impl PublishAttempt {
    pub(crate) fn start(&mut self, prepared: PreparedPublish) {
        self.prepared = Some(prepared);
        self.error = None;
        self.result = None;
        self.partial_successful_servers.clear();
        self.in_flight = true;
    }

    pub(crate) fn succeed(&mut self, result: PublishAdpListingResult) {
        self.result = Some(result);
        self.error = None;
        self.partial_successful_servers.clear();
        self.in_flight = false;
    }

    pub(crate) fn fail(&mut self, error: PublishAdpListingError) {
        self.partial_successful_servers = partial_successful_servers(&error);
        self.error = Some(error);
        self.result = None;
        self.in_flight = false;
        // `prepared` intentionally survives so retry submits the exact draft,
        // selection, extension, and removal acknowledgement state.
    }
}

fn partial_successful_servers(error: &PublishAdpListingError) -> Vec<String> {
    match error {
        PublishAdpListingError::PartialPublication {
            successful_servers, ..
        } => successful_servers.clone(),
        _ => Vec::new(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PublishIdentityOverlay {
    pub existing_event_id: Option<String>,
    pub d_tag: Option<String>,
    pub pending_d_tag: Option<String>,
}

/// Applies retry identity without reconstructing the prepared payload. In
/// particular, the selected builds and `extension` are left byte-for-byte equal.
pub(crate) fn overlay_publish_identity(
    prepared: &PreparedPublish,
    overlay: PublishIdentityOverlay,
) -> PreparedPublish {
    let mut updated = prepared.clone();
    updated.request.existing_event_id = overlay.existing_event_id;
    updated.request.existing_d_tag = overlay.d_tag;
    updated.request.pending_d_tag = overlay.pending_d_tag;
    updated
}

pub(crate) fn partial_retry_payload(
    attempt: &PublishAttempt,
    current: PreparedPublish,
    overlay: PublishIdentityOverlay,
) -> PreparedPublish {
    attempt
        .prepared
        .as_ref()
        .filter(|_| {
            matches!(
                attempt.error,
                Some(PublishAdpListingError::PartialPublication { .. })
            )
        })
        .map(|previous| overlay_publish_identity(previous, overlay))
        .filter(|previous| previous == &current)
        .unwrap_or(current)
}

/// Final gate before submission. A launch tier or fulfillment needs at least
/// one build, and the legacy path transport is never sent.
pub(crate) fn prepare_publish(
    mut request: PublishAdpListingRequest,
    extension: PublishAdpListingRequestExtension,
    artifact_required: bool,
) -> Result<PreparedPublish, ArchiveSelectionError> {
    if !artifact_required {
        if extension.launch_tier.is_some() {
            return Err(ArchiveSelectionError::SelectedBuildRequired);
        }
        request.artifacts.clear();
    } else if request.artifacts.is_empty() {
        return Err(ArchiveSelectionError::SelectedBuildRequired);
    }
    request.file_path = None;
    Ok(PreparedPublish { request, extension })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArchiveDirtyIdentity {
    pub build_row: DraftRowId,
    pub selection_id: ArchiveSelectionId,
    pub sha256: Option<Sha256Digest>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoundPathSnapshot {
    pub text: String,
    pub confirmed_selection_id: Option<ArchiveSelectionId>,
    pub authoritative: bool,
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProfileDirtySnapshot {
    pub row_id: DraftRowId,
    pub build_row: DraftRowId,
    pub profile_id: String,
    pub display_name: String,
    pub executable: BoundPathSnapshot,
    pub working_dir: BoundPathSnapshot,
    pub arguments: Vec<String>,
    pub launch_type: LaunchType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LaunchDirtySnapshot {
    DownloadOnly,
    Launchable {
        profiles: Vec<ProfileDirtySnapshot>,
        publisher_default_assignments: Vec<PublisherDefaultAssignmentDraft>,
        automatic_profile_rows: Vec<DraftRowId>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProviderBuildFields {
    pub fulfillment_mode: String,
    pub operator_url: Option<String>,
    pub servers: Vec<String>,
    pub existing_fulfillment_pubkey: Option<String>,
    pub version: Option<String>,
    pub nip94_event_id: Option<String>,
    pub platforms: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DefectReviewState {
    pub reviewed: bool,
    pub accepted_defect_indices: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PublishDirtySnapshot {
    pub builds: Vec<BuildDraft>,
    pub archives: Vec<ArchiveDirtyIdentity>,
    pub launch: LaunchDirtySnapshot,
    pub provider_build: ProviderBuildFields,
    pub acknowledged_removed_profile_ids: Vec<ProfileId>,
    pub defect_review: DefectReviewState,
}

impl PublishDirtySnapshot {
    pub(crate) fn capture(
        state: &PublishState,
        provider_build: ProviderBuildFields,
        acknowledged_removed_profile_ids: Vec<ProfileId>,
        defect_review: DefectReviewState,
    ) -> Self {
        let archives = state
            .builds
            .iter()
            .filter_map(|build| {
                let selection = build.archive.selection.as_ref()?;
                Some(ArchiveDirtyIdentity {
                    build_row: build.draft.row_id,
                    selection_id: selection.selection_id.clone(),
                    sha256: build
                        .archive
                        .selected_build
                        .as_ref()
                        .filter(|selected| selected.selection_id == selection.selection_id)
                        .map(|selected| selected.sha256.clone()),
                })
            })
            .collect();
        let launch = match &state.launch {
            LaunchMode::DownloadOnly => LaunchDirtySnapshot::DownloadOnly,
            LaunchMode::Launchable(tier) => LaunchDirtySnapshot::Launchable {
                publisher_default_assignments: tier.publisher_default_assignments.clone(),
                automatic_profile_rows: tier.automatic_profile_rows.clone(),
                profiles: tier
                    .profiles
                    .iter()
                    .map(|profile| ProfileDirtySnapshot {
                        row_id: profile.row_id,
                        build_row: profile.build_row,
                        profile_id: profile.profile_id.clone(),
                        display_name: profile.display_name.clone(),
                        executable: bound_path_snapshot(&profile.executable),
                        working_dir: bound_path_snapshot(&profile.working_dir),
                        arguments: profile.arguments.clone(),
                        launch_type: profile.launch_type.clone(),
                    })
                    .collect(),
            },
        };
        Self {
            builds: state
                .builds
                .iter()
                .map(|build| build.draft.clone())
                .collect(),
            archives,
            launch,
            provider_build,
            acknowledged_removed_profile_ids,
            defect_review,
        }
    }
}

fn bound_path_snapshot<T>(path: &ArchivePathDraft<T>) -> BoundPathSnapshot {
    BoundPathSnapshot {
        text: path.text.clone(),
        confirmed_selection_id: path
            .confirmed
            .as_ref()
            .map(|confirmed| confirmed.selection_id.clone()),
        authoritative: path.authoritative_value.is_some(),
        stale: path.stale,
    }
}

/// The most build slots one publication can carry: each fresh build holds one
/// live archive selection, and the backend keeps at most four alive.
pub(crate) const MAX_BUILDS: usize = 4;

/// What one build still needs, most fundamental first, for the build list.
/// A summary only: publish validation stays the authority on readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuildStatus {
    /// A file is being picked, inspected or hashed.
    Checking,
    /// The selected file can't be published as it is.
    FileProblems,
    NeedsFile,
    NeedsPlatform,
    /// Launchable games: some platform of this build has no Play action.
    NeedsPlay,
    Ready,
}

impl BuildStatus {
    pub(crate) fn needs_attention(self) -> bool {
        !matches!(self, Self::Ready | Self::Checking)
    }
}

/// Coordinates build slots, their archives, and launch bindings while keeping
/// every pure submodel independently testable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PublishState {
    pub builds: Vec<BuildState>,
    /// The build whose archive the picker and inspection UI act on.
    pub active_build: DraftRowId,
    pub launch: LaunchMode,
    next_build_row: u64,
}

impl PublishState {
    /// A fresh publication with one empty build slot.
    pub(crate) fn new(owner_npub: String, launch: LaunchMode) -> Self {
        let first = BuildState {
            draft: BuildDraft::empty(DraftRowId(1)),
            archive: ArchiveSelectionState::new(owner_npub),
        };
        let mut state = Self {
            active_build: first.draft.row_id,
            builds: vec![first],
            launch,
            next_build_row: 2,
        };
        state.sync_launch_targets();
        state
    }

    fn active_index(&self) -> usize {
        self.builds
            .iter()
            .position(|build| build.draft.row_id == self.active_build)
            .unwrap_or(0)
    }

    pub(crate) fn active(&self) -> &BuildState {
        &self.builds[self.active_index()]
    }

    pub(crate) fn active_mut(&mut self) -> &mut BuildState {
        let index = self.active_index();
        &mut self.builds[index]
    }

    /// The active build's archive state.
    pub(crate) fn archive(&self) -> &ArchiveSelectionState {
        &self.active().archive
    }

    pub(crate) fn archive_mut(&mut self) -> &mut ArchiveSelectionState {
        &mut self.active_mut().archive
    }

    pub(crate) fn build(&self, row: DraftRowId) -> Option<&BuildState> {
        self.builds.iter().find(|build| build.draft.row_id == row)
    }

    /// The archive of one specific build. Asynchronous archive operations
    /// capture the row when they start, so switching tabs mid-operation can
    /// never apply a result to another build.
    pub(crate) fn archive_of_mut(&mut self, row: DraftRowId) -> Option<&mut ArchiveSelectionState> {
        self.builds
            .iter_mut()
            .find(|build| build.draft.row_id == row)
            .map(|build| &mut build.archive)
    }

    /// Digest the active build will publish: a checked new archive, else the
    /// signed one when no replacement is pending.
    pub(crate) fn active_build_digest(&self) -> Option<String> {
        build_digest(self.active())
    }

    /// Whether every build has a file ready to publish.
    pub(crate) fn all_builds_ready(&self) -> bool {
        !self.builds.is_empty() && self.builds.iter().all(build_has_file)
    }

    /// The picked files to keep with a saved draft, by build slot.
    pub(crate) fn durable_selections(&self) -> Vec<(DraftRowId, ArchiveFileSelection)> {
        self.builds
            .iter()
            .filter_map(|build| {
                build
                    .archive
                    .selection
                    .clone()
                    .map(|selection| (build.draft.row_id, selection))
            })
            .collect()
    }

    /// Puts a saved draft's picked files back on their build slots. Launch
    /// bindings stay: they were confirmed against these same selections.
    /// Returns the restored slots, which must be inspected again.
    pub(crate) fn restore_selections(
        &mut self,
        selections: Vec<(DraftRowId, ArchiveFileSelection)>,
    ) -> Vec<(DraftRowId, ArchiveSelectionId)> {
        let mut restored = Vec::new();
        for (row, selection) in selections {
            let Some(archive) = self.archive_of_mut(row) else {
                continue;
            };
            if archive.selection.is_some() {
                continue;
            }
            let id = selection.selection_id.clone();
            archive.restore_selection(selection);
            restored.push((row, id));
        }
        restored
    }

    /// Builds whose picked file still has to be staged and hashed before
    /// the publication can be sent.
    pub(crate) fn builds_to_prepare(&self) -> Vec<(DraftRowId, ArchiveSelectionId)> {
        self.builds
            .iter()
            .filter(|build| build.archive.needs_preparing())
            .filter_map(|build| {
                build
                    .archive
                    .selection
                    .as_ref()
                    .map(|selection| (build.draft.row_id, selection.selection_id.clone()))
            })
            .collect()
    }

    /// Applies signed digests to builds the publisher already edited, by
    /// artifact ID, without replacing their targets or launch bindings.
    pub(crate) fn merge_existing_artifacts(&mut self, signed: &[BuildDraft]) {
        for build in &mut self.builds {
            let id = build.draft.effective_artifact_id();
            if let Some(existing) = signed
                .iter()
                .find(|candidate| candidate.artifact_id == id)
                .and_then(|candidate| candidate.existing.clone())
            {
                build.draft.existing = Some(existing);
            }
        }
    }

    /// Status of one build for the build list, or `None` for an unknown row.
    pub(crate) fn build_status(&self, row: DraftRowId) -> Option<BuildStatus> {
        let build = self.build(row)?;
        let archive = &build.archive;
        let has_selection = archive.selection.is_some();
        let status = if archive.busy {
            BuildStatus::Checking
        } else if has_selection
            && (archive.error.is_some()
                || archive
                    .summary
                    .as_ref()
                    .is_some_and(|summary| summary.blocking_hazards))
        {
            BuildStatus::FileProblems
        } else if !build_has_file(build) {
            if has_selection {
                BuildStatus::Checking
            } else {
                BuildStatus::NeedsFile
            }
        } else if build.draft.targets.is_empty() {
            BuildStatus::NeedsPlatform
        } else if let LaunchMode::Launchable(tier) = &self.launch {
            let own_profile = |profile_row: DraftRowId| {
                tier.profiles_for_build(row)
                    .any(|profile| profile.row_id == profile_row)
            };
            let covered = build.draft.targets.iter().all(|target| {
                tier.publisher_default_assignments.iter().any(|assignment| {
                    &assignment.target == target && own_profile(assignment.row_id)
                })
            });
            if covered {
                BuildStatus::Ready
            } else {
                BuildStatus::NeedsPlay
            }
        } else {
            BuildStatus::Ready
        };
        Some(status)
    }

    pub(crate) fn select_build(&mut self, row: DraftRowId) -> bool {
        if self.build(row).is_none() {
            return false;
        }
        self.active_build = row;
        true
    }

    /// Adds an empty build slot and makes it active.
    pub(crate) fn add_build(&mut self) -> Option<DraftRowId> {
        if self.builds.len() >= MAX_BUILDS {
            return None;
        }
        let row = DraftRowId(self.next_build_row);
        self.next_build_row = self.next_build_row.wrapping_add(1);
        let owner = self.archive().owner_npub.clone();
        self.builds.push(BuildState {
            draft: BuildDraft::empty(row),
            archive: ArchiveSelectionState::new(owner),
        });
        self.active_build = row;
        self.sync_launch_targets();
        Some(row)
    }

    /// Removes a build slot with its launch profiles. The last slot is never
    /// removed. Returns the removed slot's selection so its handle can be discarded.
    pub(crate) fn remove_build(&mut self, row: DraftRowId) -> Option<Option<ArchiveFileSelection>> {
        if self.builds.len() <= 1 {
            return None;
        }
        let index = self
            .builds
            .iter()
            .position(|build| build.draft.row_id == row)?;
        let mut removed = self.builds.remove(index);
        if let LaunchMode::Launchable(tier) = &mut self.launch {
            tier.remove_build(row);
        }
        if self.active_build == row {
            self.active_build = self.builds[index.min(self.builds.len() - 1)].draft.row_id;
        }
        self.sync_launch_targets();
        Some(removed.archive.selection.take())
    }

    /// Sets a build's targets. A target moves out of any other build that held
    /// it, so artifacts never overlap.
    pub(crate) fn set_build_targets(&mut self, row: DraftRowId, targets: Vec<String>) -> bool {
        if self.build(row).is_none() {
            return false;
        }
        let mut canonical = Vec::<String>::new();
        for raw in targets {
            let Some(target) = parse_platform_tag(&raw) else {
                continue;
            };
            let value = platform_text(&target);
            if !canonical.contains(&value) {
                canonical.push(value);
            }
        }
        for build in &mut self.builds {
            if build.draft.row_id == row {
                build.draft.targets = canonical.clone();
            } else {
                build
                    .draft
                    .targets
                    .retain(|target| !canonical.contains(target));
            }
        }
        self.sync_launch_targets();
        true
    }

    /// Tests pin explicit IDs; the app assigns them with [`Self::assign_automatic_ids`].
    #[cfg(test)]
    pub(crate) fn set_build_artifact_id(&mut self, row: DraftRowId, artifact_id: String) -> bool {
        let Some(build) = self
            .builds
            .iter_mut()
            .find(|build| build.draft.row_id == row)
        else {
            return false;
        };
        build.draft.artifact_id = artifact_id;
        true
    }

    /// IDs are never typed by the publisher. A new build is named after its
    /// platforms ("linux", "linux-aarch64") and a new launch option after its
    /// name ("play", "dedicated-server"); anything already published keeps
    /// its signed ID because installed copies remember it. Returns whether an
    /// ID changed, so callers only write when needed.
    pub(crate) fn assign_automatic_ids(&mut self) -> bool {
        let mut changed = false;

        let mut taken = self
            .builds
            .iter()
            .filter(|build| build.draft.existing.is_some())
            .map(|build| build.draft.artifact_id.clone())
            .collect::<Vec<_>>();
        for build in &mut self.builds {
            if build.draft.existing.is_some() {
                continue;
            }
            let next = unique_id(&automatic_build_id_candidates(&build.draft), &taken);
            taken.push(next.clone());
            if build.draft.artifact_id != next {
                build.draft.artifact_id = next;
                changed = true;
            }
        }

        if let LaunchMode::Launchable(tier) = &mut self.launch {
            let mut taken = tier
                .profiles
                .iter()
                .filter(|profile| profile.id_is_fixed())
                .map(|profile| profile.profile_id.clone())
                .collect::<Vec<_>>();
            for profile in &mut tier.profiles {
                if profile.id_is_fixed() {
                    continue;
                }
                let next = unique_id(&[automatic_profile_id(profile)], &taken);
                taken.push(next.clone());
                if profile.profile_id != next {
                    profile.profile_id = next;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Every build's targets, in build order.
    pub(crate) fn declared_targets(&self) -> Vec<String> {
        let mut targets = Vec::<String>::new();
        for target in self.builds.iter().flat_map(|build| &build.draft.targets) {
            if !targets.contains(target) {
                targets.push(target.clone());
            }
        }
        targets
    }

    /// Pushes build targets into the launch draft; launch never owns targets.
    pub(crate) fn sync_launch_targets(&mut self) {
        let build_targets = self
            .builds
            .iter()
            .map(|build| (build.draft.row_id, build.draft.targets.clone()))
            .collect::<Vec<_>>();
        if let LaunchMode::Launchable(tier) = &mut self.launch {
            let generation = tier.candidate_generation();
            tier.replace_build_targets(build_targets);
            if tier.candidate_generation() != generation {
                for build in &mut self.builds {
                    build.archive.queries.invalidate_candidates();
                }
            }
        }
    }

    /// Replaces the build slots and launch draft with an authoritative projection.
    /// Archive selections of replaced slots are returned for discarding.
    pub(crate) fn apply_authoritative(
        &mut self,
        builds: Vec<BuildDraft>,
        launch: LaunchMode,
    ) -> Vec<ArchiveFileSelection> {
        let owner = self.archive().owner_npub.clone();
        let discarded = self
            .builds
            .iter_mut()
            .filter_map(|build| build.archive.selection.take())
            .collect();
        let builds = if builds.is_empty() {
            vec![BuildDraft::empty(DraftRowId(self.next_build_row))]
        } else {
            builds
        };
        self.next_build_row = builds
            .iter()
            .map(|build| build.row_id.0)
            .max()
            .unwrap_or(0)
            .max(self.next_build_row)
            .wrapping_add(1);
        self.builds = builds
            .into_iter()
            .map(|draft| BuildState {
                draft,
                archive: ArchiveSelectionState::new(owner.clone()),
            })
            .collect();
        self.active_build = self.builds[0].draft.row_id;
        self.launch = launch;
        self.sync_launch_targets();
        discarded
    }

    /// Switches between download-only and launchable, keeping the builds.
    pub(crate) fn set_launchable(&mut self, launchable: bool) -> bool {
        let changed = match (&self.launch, launchable) {
            (LaunchMode::DownloadOnly, true) => {
                self.launch = LaunchMode::Launchable(LaunchTierDraft::default());
                true
            }
            (LaunchMode::Launchable(_), false) => {
                self.launch = LaunchMode::DownloadOnly;
                true
            }
            _ => false,
        };
        if changed {
            self.sync_launch_targets();
        }
        changed
    }

    /// Adds a launch profile to the active build.
    pub(crate) fn add_profile(&mut self) -> Option<DraftRowId> {
        let build_row = self.active_build;
        match &mut self.launch {
            LaunchMode::Launchable(tier) => Some(tier.add_profile(build_row)),
            LaunchMode::DownloadOnly => None,
        }
    }

    pub(crate) fn artifacts(&self) -> Result<Vec<ListingArtifactIntent>, ArtifactDraftError> {
        artifacts_result(&self.builds)
    }

    pub(crate) fn launch_intent(
        &self,
    ) -> Result<Option<AdpLaunchTierIntent>, AdpPublishValidationViolation> {
        self.launch.to_wire_result(&self.builds)
    }

    pub(crate) fn apply_picker(
        &mut self,
        operation: &ArchiveOperationIdentity,
        response: Result<Option<ArchiveFileSelection>, ArchiveSelectionError>,
    ) -> Transition<Option<ArchiveFileSelection>> {
        let selected = response.as_ref().is_ok_and(Option::is_some);
        let row = self.active_build;
        let transition = self.archive_mut().apply_picker(operation, response);
        if selected && matches!(transition, Transition::Applied(_)) {
            self.mark_build_bindings_stale(row);
        }
        transition
    }

    fn mark_build_bindings_stale(&mut self, row: DraftRowId) {
        if let LaunchMode::Launchable(tier) = &mut self.launch {
            tier.mark_build_bindings_stale(row);
        }
    }

    pub(crate) fn invalidate_account(
        &mut self,
        next_owner_npub: String,
        failure: ArchiveAccountFailure,
    ) -> Vec<ArchiveFileSelection> {
        let mut selections = Vec::new();
        let rows = self
            .builds
            .iter()
            .map(|build| build.draft.row_id)
            .collect::<Vec<_>>();
        for build in &mut self.builds {
            if let Some(selection) = build
                .archive
                .invalidate_account(next_owner_npub.clone(), failure.clone())
            {
                selections.push(selection);
            }
        }
        for row in rows {
            self.mark_build_bindings_stale(row);
        }
        selections
    }

    /// After a successful publication every leased archive was consumed.
    pub(crate) fn consume_selected_archive(&mut self) {
        let rows = self
            .builds
            .iter()
            .map(|build| build.draft.row_id)
            .collect::<Vec<_>>();
        for build in &mut self.builds {
            build.archive.consume_success();
        }
        for row in rows {
            self.mark_build_bindings_stale(row);
        }
    }

    pub(crate) fn apply_archive_error(&mut self, error: ArchiveSelectionError) {
        let row = self.active_build;
        if archive_error_is_terminal(&error) {
            self.archive_mut().apply_operation_error(error);
            self.mark_build_bindings_stale(row);
        } else {
            let archive = self.archive_mut();
            archive.error = Some(error);
            archive.busy = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arcadestr_core::archive_inspection_contract::{
        ArchiveHazardCounts, ArchiveInspectionCounts, ArchiveWarningCounts, SafeArchiveFilename,
    };

    const SELECTION_A: &str = "2f9a1c34-5b6d-4e7f-8a9b-0c1d2e3f4a5b";
    const SELECTION_B: &str = "6d4b5a21-812e-49bc-a753-779d6f8cfed0";
    const REQUEST_A: &str = "9b8c7d61-2345-4abc-8def-1234567890ab";
    const REQUEST_B: &str = "7a6b5c41-1234-4def-9abc-0123456789ab";
    const DIGEST_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn selection_id(value: &str) -> ArchiveSelectionId {
        ArchiveSelectionId::parse(value).expect("valid selection fixture")
    }

    fn request_id(value: &str) -> ArchiveRequestId {
        ArchiveRequestId::parse(value).expect("valid request fixture")
    }

    fn digest() -> Sha256Digest {
        Sha256Digest::parse(DIGEST_A).expect("valid digest fixture")
    }

    fn selection(value: &str, expires_at_unix: u64) -> ArchiveFileSelection {
        ArchiveFileSelection {
            selection_id: selection_id(value),
            safe_filename: SafeArchiveFilename::parse("game.zip").expect("safe filename"),
            file_size: 42,
            expires_at_unix,
        }
    }

    fn build(value: &str) -> BuildSelectionRef {
        BuildSelectionRef {
            selection_id: selection_id(value),
            sha256: digest(),
        }
    }

    fn summary(value: &str) -> ArchiveSelectionSummary {
        ArchiveSelectionSummary {
            selection: selection(value, 1),
            detected_format: PackageFormat::Zip,
            extension_format: Some(PackageFormat::Zip),
            extension_mismatch_warning: None,
            counts: ArchiveInspectionCounts {
                logical_entries: 1,
                indexed_entries: 1,
                undecodable_entries: 0,
                files: 1,
                directory_entries: 0,
                symlinks: 0,
                hardlinks: 0,
                other_entry_kinds: 0,
                working_directories: 1,
                hazards: ArchiveHazardCounts {
                    path_rule: 0,
                    symlink: 0,
                    hardlink: 0,
                    collision: 0,
                    other: 0,
                    undecodable: 0,
                    type_conflict: 0,
                    zip_count_mismatch: 0,
                },
                warnings: ArchiveWarningCounts {
                    efs_divergence: 0,
                    extension_mismatch: 0,
                },
            },
            blocking_hazards: false,
        }
    }

    const DIGEST_B: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn build_b(value: &str) -> BuildSelectionRef {
        BuildSelectionRef {
            selection_id: selection_id(value),
            sha256: Sha256Digest::parse(DIGEST_B).expect("valid digest fixture"),
        }
    }

    /// Makes a build's archive ready with a selected, inspected, hashed file.
    fn ready(
        state: &mut PublishState,
        row: DraftRowId,
        selection_value: &str,
        selected: BuildSelectionRef,
    ) {
        let archive = state.archive_of_mut(row).expect("build exists");
        archive.selection = Some(selection(selection_value, 10));
        archive.summary = Some(summary(selection_value));
        archive.selected_build = Some(selected);
    }

    /// Adds one confirmed game profile to `build_row` and makes it Play there.
    fn add_game(
        state: &mut PublishState,
        build_row: DraftRowId,
        profile_id: &str,
        selection_value: &str,
    ) -> DraftRowId {
        let LaunchMode::Launchable(tier) = &mut state.launch else {
            panic!("launchable");
        };
        let row_id = tier.add_profile(build_row);
        let profile = tier
            .profiles
            .iter_mut()
            .find(|profile| profile.row_id == row_id)
            .expect("new row exists");
        profile.profile_id = profile_id.to_string();
        profile.display_name = "Play".to_string();
        profile.executable.confirm(
            selection_id(selection_value),
            RelativePath::parse("bin/game").expect("valid path"),
            "bin/game".to_string(),
        );
        profile.working_dir.confirm(
            selection_id(selection_value),
            WorkingDir::parse("bin").expect("valid working directory"),
            "bin".to_string(),
        );
        assert!(tier.set_publisher_default_profile(row_id, true));
        row_id
    }

    /// One Linux build with a selected archive and a confirmed game profile.
    fn single_build_state() -> PublishState {
        let mut state = PublishState::new(
            "owner".to_string(),
            LaunchMode::Launchable(LaunchTierDraft::default()),
        );
        let row = state.active_build;
        assert!(state.set_build_targets(row, vec!["linux-x86_64".to_string()]));
        ready(&mut state, row, SELECTION_A, build(SELECTION_A));
        add_game(&mut state, row, "game", SELECTION_A);
        state
    }

    /// A Windows build and a Linux build, each with its own archive and game.
    fn two_build_state() -> (PublishState, DraftRowId, DraftRowId) {
        let mut state = PublishState::new(
            "owner".to_string(),
            LaunchMode::Launchable(LaunchTierDraft::default()),
        );
        let windows = state.active_build;
        state.set_build_targets(windows, vec!["windows-x86_64".to_string()]);
        state.set_build_artifact_id(windows, "win".to_string());
        ready(&mut state, windows, SELECTION_A, build(SELECTION_A));
        add_game(&mut state, windows, "play-win", SELECTION_A);
        let linux = state.add_build().expect("second build");
        state.set_build_targets(linux, vec!["linux-x86_64".to_string()]);
        ready(&mut state, linux, SELECTION_B, build_b(SELECTION_B));
        add_game(&mut state, linux, "play-linux", SELECTION_B);
        (state, windows, linux)
    }

    fn profile_ids(state: &PublishState) -> Vec<String> {
        match &state.launch {
            LaunchMode::Launchable(tier) => tier
                .profiles
                .iter()
                .map(|profile| profile.profile_id.clone())
                .collect(),
            LaunchMode::DownloadOnly => Vec::new(),
        }
    }

    #[test]
    fn build_status_reports_the_most_fundamental_missing_piece() {
        let mut state = PublishState::new(
            "owner".to_string(),
            LaunchMode::Launchable(LaunchTierDraft::default()),
        );
        let row = state.active_build;
        assert_eq!(state.build_status(row), Some(BuildStatus::NeedsFile));
        assert_eq!(state.build_status(DraftRowId(99)), None);

        // Picking or checking a file wins over everything else.
        state.archive_of_mut(row).expect("build").busy = true;
        assert_eq!(state.build_status(row), Some(BuildStatus::Checking));
        state.archive_of_mut(row).expect("build").busy = false;

        // Selected but not hashed yet is still being checked, not missing.
        state.archive_of_mut(row).expect("build").selection = Some(selection(SELECTION_A, 10));
        assert_eq!(state.build_status(row), Some(BuildStatus::Checking));

        ready(&mut state, row, SELECTION_A, build(SELECTION_A));
        assert_eq!(state.build_status(row), Some(BuildStatus::NeedsPlatform));

        state.set_build_targets(row, vec!["linux-x86_64".to_string()]);
        assert_eq!(state.build_status(row), Some(BuildStatus::NeedsPlay));

        add_game(&mut state, row, "game", SELECTION_A);
        assert_eq!(state.build_status(row), Some(BuildStatus::Ready));
        assert!(!BuildStatus::Ready.needs_attention());
    }

    #[test]
    fn build_status_flags_blocking_files_and_ignores_play_for_download_only() {
        let mut state = PublishState::new("owner".to_string(), LaunchMode::DownloadOnly);
        let row = state.active_build;
        state.set_build_targets(row, vec!["windows-x86_64".to_string()]);
        ready(&mut state, row, SELECTION_A, build(SELECTION_A));
        assert_eq!(state.build_status(row), Some(BuildStatus::Ready));

        if let Some(summary) = state
            .archive_of_mut(row)
            .and_then(|archive| archive.summary.as_mut())
        {
            summary.blocking_hazards = true;
        }
        assert_eq!(state.build_status(row), Some(BuildStatus::FileProblems));
        assert!(BuildStatus::FileProblems.needs_attention());
    }

    #[test]
    fn build_status_needs_play_when_only_another_build_covers_it() {
        let (mut state, windows, linux) = two_build_state();
        assert_eq!(state.build_status(windows), Some(BuildStatus::Ready));
        assert_eq!(state.build_status(linux), Some(BuildStatus::Ready));
        // A platform moved into the Linux build has no Play action there yet.
        state.set_build_targets(
            linux,
            vec!["linux-x86_64".to_string(), "linux-aarch64".to_string()],
        );
        assert_eq!(state.build_status(linux), Some(BuildStatus::NeedsPlay));
        assert_eq!(state.build_status(windows), Some(BuildStatus::Ready));
    }

    #[test]
    fn automatic_ids_replace_typed_ones_and_make_the_tier_publishable() {
        // Regression: a typed "Linux" build ID and a profile ID of "1" used
        // to block publishing with a misleading launch-settings message.
        let mut state = single_build_state();
        let row = state.active_build;
        state.set_build_artifact_id(row, "Linux".to_string());
        assert!(state.launch_intent().is_err());

        assert!(state.assign_automatic_ids());
        assert_eq!(state.active().draft.artifact_id, "linux");
        assert_eq!(profile_ids(&state), vec!["play".to_string()]);
        assert!(state.launch_intent().is_ok());
        // Idempotent: a second pass changes nothing, so the UI effect settles.
        assert!(!state.assign_automatic_ids());
    }

    #[test]
    fn automatic_ids_are_unique_and_follow_platforms_and_names() {
        let (mut state, windows, linux) = two_build_state();
        let arm = state.add_build().expect("third build");
        state.set_build_targets(arm, vec!["linux-aarch64".to_string()]);
        let mixed = state.add_build().expect("fourth build");
        state.set_build_targets(
            mixed,
            vec!["windows-aarch64".to_string(), "macos-aarch64".to_string()],
        );
        if let LaunchMode::Launchable(tier) = &mut state.launch {
            let server = tier.add_profile(linux);
            let profile = tier
                .profiles
                .iter_mut()
                .find(|profile| profile.row_id == server)
                .expect("row");
            profile.display_name = "Play".to_string();
            let unnamed = tier.add_profile(linux);
            tier.set_profile_launch_type(unnamed, LaunchType::Server);
        }
        state.assign_automatic_ids();

        let id = |row| state.build(row).expect("build").draft.artifact_id.clone();
        assert_eq!(id(windows), "windows");
        assert_eq!(id(linux), "linux");
        assert_eq!(id(arm), "linux-aarch64");
        assert_eq!(id(mixed), "build");
        assert_eq!(
            profile_ids(&state),
            vec!["play", "play-2", "play-3", "server"]
        );
        for value in profile_ids(&state) {
            assert!(ProfileId::parse(&value).is_ok(), "{value}");
        }
    }

    #[test]
    fn published_ids_are_never_regenerated() {
        let mut state = single_build_state();
        let row = state.active_build;
        state.set_build_artifact_id(row, "main-build".to_string());
        state.builds[0].draft.existing = Some(ExistingArtifactDraft {
            digest: "0".repeat(64),
            format: PackageFormat::TarGz,
        });
        if let LaunchMode::Launchable(tier) = &mut state.launch {
            tier.profiles[0].profile_id = "legacy-id".to_string();
            tier.profiles[0].display_name = "Renamed".to_string();
            tier.profiles[0].published = true;
            // A new option named like the published one gets its own ID.
            let fresh = tier.add_profile(row);
            let profile = tier
                .profiles
                .iter_mut()
                .find(|profile| profile.row_id == fresh)
                .expect("row");
            profile.display_name = "Legacy ID".to_string();
        }
        let linux_arm = state.add_build().expect("second build");
        state.set_build_targets(linux_arm, vec!["linux-x86_64".to_string()]);
        state.set_build_artifact_id(linux_arm, "main-build".to_string());

        state.assign_automatic_ids();
        assert_eq!(state.builds[0].draft.artifact_id, "main-build");
        assert_eq!(
            state.build(linux_arm).expect("build").draft.artifact_id,
            "linux"
        );
        assert_eq!(profile_ids(&state), vec!["legacy-id", "legacy-id-2"]);
    }

    #[test]
    fn slugs_always_match_the_id_grammar() {
        assert_eq!(slug_id("Play (Vulkan)"), "play-vulkan");
        assert_eq!(slug_id("  Dedicated   Server  "), "dedicated-server");
        assert_eq!(slug_id("!!!"), "");
        for name in [
            "Ünïcode Game",
            "3D mode",
            &"x y ".repeat(40),
            &"a".repeat(80),
        ] {
            let slug = slug_id(name);
            assert!(ProfileId::parse(&slug).is_ok(), "{name:?} -> {slug:?}");
            assert!(ProfileId::parse(&format!("{slug}-99")).is_ok(), "{slug}");
        }
    }

    fn request() -> PublishAdpListingRequest {
        PublishAdpListingRequest {
            expected_publisher_npub: "npub-owner".to_string(),
            existing_event_id: None,
            existing_d_tag: None,
            pending_d_tag: None,
            title: "Game".to_string(),
            description: "Description".to_string(),
            price_sats: 0,
            lud16: None,
            tags: Vec::new(),
            images: Vec::new(),
            fulfillment_mode: crate::tauri_bridge::FulfillmentMode::None,
            operator_url: None,
            servers: Vec::new(),
            accepted_terms: Vec::new(),
            file_path: Some("must-not-cross-boundary".to_string()),
            artifacts: Vec::new(),
            existing_fulfillment_pubkey: None,
            version: None,
            acquisition: crate::models::AcquisitionPolicy::Gated,
            platforms: Vec::new(),
            campaigns: Vec::new(),
            nip94_event_id: None,
        }
    }

    #[test]
    fn picker_cancellation_and_failure_preserve_prior_selection() {
        let mut state = ArchiveSelectionState::new("owner".to_string());
        state.selection = Some(selection(SELECTION_A, 10));
        let operation = state.begin_picker(request_id(REQUEST_A));
        assert_eq!(
            state.apply_picker(&operation, Ok(None)),
            Transition::Applied(None)
        );
        let operation = state.begin_picker(request_id(REQUEST_B));
        assert_eq!(
            state.apply_picker(&operation, Err(ArchiveSelectionError::PickerFailed)),
            Transition::Applied(None)
        );
        assert_eq!(
            state
                .selection
                .as_ref()
                .map(|item| item.selection_id.as_str()),
            Some(SELECTION_A)
        );
    }

    #[test]
    fn picker_replacement_stales_only_the_active_builds_bindings() {
        let (mut state, windows, linux) = two_build_state();
        state.select_build(windows);
        let operation = state.archive_mut().begin_picker(request_id(REQUEST_A));
        let replaced = state.apply_picker(&operation, Ok(Some(selection(SELECTION_B, 20))));
        assert!(matches!(replaced, Transition::Applied(Some(_))));
        let LaunchMode::Launchable(tier) = &state.launch else {
            panic!("launch tier retained");
        };
        let windows_profile = tier
            .profiles_for_build(windows)
            .next()
            .expect("windows profile");
        let linux_profile = tier
            .profiles_for_build(linux)
            .next()
            .expect("linux profile");
        assert!(windows_profile.executable.stale);
        assert_eq!(windows_profile.executable.text, "bin/game");
        assert!(!linux_profile.executable.stale);
    }

    #[test]
    fn stale_archive_response_is_rejected_by_generation_and_owner() {
        let mut state = ArchiveSelectionState::new("owner".to_string());
        state.selection = Some(selection(SELECTION_A, 10));
        let old = state
            .begin_selection_operation(request_id(REQUEST_A))
            .expect("selection operation");
        let _new = state
            .begin_selection_operation(request_id(REQUEST_B))
            .expect("selection operation");
        assert_eq!(
            state.apply_summary(&old, Ok(summary(SELECTION_A))),
            Transition::Stale
        );
        let mut wrong_owner = old;
        wrong_owner.operation_generation = state.operation_generation;
        wrong_owner.owner_npub = "other".to_string();
        assert_eq!(
            state.apply_summary(&wrong_owner, Ok(summary(SELECTION_A))),
            Transition::Stale
        );
    }

    #[test]
    fn account_change_invalidates_every_build_but_transport_retries() {
        let (mut state, windows, linux) = two_build_state();
        state.apply_archive_error(ArchiveSelectionError::Transport);
        assert!(state.archive().selected_build.is_some());
        let selections = state.invalidate_account(
            "other-owner".to_string(),
            ArchiveAccountFailure::AccountMismatch,
        );
        assert_eq!(selections.len(), 2);
        for row in [windows, linux] {
            assert!(state.build(row).expect("build").archive.selection.is_none());
        }
        let LaunchMode::Launchable(tier) = &state.launch else {
            panic!("launch tier retained");
        };
        assert!(tier
            .profiles
            .iter()
            .all(|profile| profile.working_dir.stale));
    }

    #[test]
    fn a_target_belongs_to_one_build_and_drives_launch_targets() {
        let (mut state, windows, linux) = two_build_state();
        assert_eq!(
            state.declared_targets(),
            vec!["windows-x86_64".to_string(), "linux-x86_64".to_string()]
        );
        // Moving linux into the Windows build removes it from the Linux build.
        state.set_build_targets(
            windows,
            vec!["windows-x86_64".to_string(), "LINUX-amd64".to_string()],
        );
        assert_eq!(
            state.build(windows).expect("windows").draft.targets,
            vec!["windows-x86_64", "linux-x86_64"]
        );
        assert!(state.build(linux).expect("linux").draft.targets.is_empty());
        let LaunchMode::Launchable(tier) = &state.launch else {
            panic!("launchable");
        };
        assert_eq!(tier.platforms, vec!["windows-x86_64", "linux-x86_64"]);
        // The Linux game's Play assignment left with the target.
        assert!(!tier
            .publisher_default_assignments
            .iter()
            .any(|assignment| assignment.target == "linux-x86_64"));
    }

    #[test]
    fn two_builds_produce_two_artifacts_and_build_scoped_launch_metadata() {
        let (state, _, _) = two_build_state();
        let artifacts = state.artifacts().expect("artifacts");
        assert_eq!(
            artifacts
                .iter()
                .map(|artifact| (artifact.id.as_str().to_string(), artifact.targets.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "win".to_string(),
                    vec![parse_platform_tag("windows-x86_64").expect("target")]
                ),
                (
                    "linux".to_string(),
                    vec![parse_platform_tag("linux-x86_64").expect("target")]
                ),
            ]
        );
        assert!(artifacts
            .iter()
            .all(|artifact| matches!(artifact.source, ArtifactBuildSource::Selected { .. })));

        let intent = state
            .launch_intent()
            .expect("valid tier")
            .expect("launchable");
        assert_eq!(
            intent
                .launch_profiles
                .iter()
                .map(|entry| (entry.profile.id.as_str(), entry.artifact_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("play-win", "win"), ("play-linux", "linux")]
        );
        assert_eq!(
            intent
                .publisher_defaults
                .iter()
                .map(|default| (default.profile_id.as_str(), default.targets.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "play-win",
                    vec![parse_platform_tag("windows-x86_64").expect("target")]
                ),
                (
                    "play-linux",
                    vec![parse_platform_tag("linux-x86_64").expect("target")]
                ),
            ]
        );
    }

    #[test]
    fn every_build_needs_a_file_targets_and_a_unique_id() {
        let (mut state, windows, linux) = two_build_state();
        // An inspected file not yet staged and hashed counts as the build's
        // file, but can't be sent until publishing prepares it.
        state.archive_of_mut(linux).expect("linux").selected_build = None;
        assert_eq!(
            state.artifacts(),
            Err(ArtifactDraftError::Archive(
                ArchiveSelectionError::SelectedBuildRequired
            ))
        );
        assert!(state.all_builds_ready());
        assert_eq!(
            state
                .builds_to_prepare()
                .into_iter()
                .map(|(row, _)| row)
                .collect::<Vec<_>>(),
            vec![linux]
        );
        // Without an inspected file, the build has no file at all.
        state.archive_of_mut(linux).expect("linux").summary = None;
        assert!(!state.all_builds_ready());
        assert!(state.builds_to_prepare().is_empty());

        let (mut state, windows_row, _) = two_build_state();
        state.set_build_artifact_id(windows_row, "linux".to_string());
        assert!(matches!(
            state.artifacts(),
            Err(ArtifactDraftError::Violation(
                AdpPublishValidationViolation::DuplicateArtifactId { .. }
            ))
        ));

        let (mut state, _, linux_row) = two_build_state();
        state.set_build_targets(linux_row, Vec::new());
        assert!(matches!(
            state.artifacts(),
            Err(ArtifactDraftError::Violation(
                AdpPublishValidationViolation::EmptyArtifactTargets { .. }
            ))
        ));
        let _ = windows;
    }

    #[test]
    fn unchanged_signed_builds_are_reused_only_without_a_pending_replacement() {
        let mut state = PublishState::new("owner".to_string(), LaunchMode::DownloadOnly);
        state.apply_authoritative(
            vec![BuildDraft {
                row_id: DraftRowId(7),
                artifact_id: "linux".to_string(),
                targets: vec!["linux-x86_64".to_string()],
                existing: Some(ExistingArtifactDraft {
                    digest: DIGEST_A.to_string(),
                    format: PackageFormat::TarZstd,
                }),
            }],
            LaunchMode::DownloadOnly,
        );
        let artifacts = state.artifacts().expect("reuse");
        assert_eq!(
            artifacts[0].source,
            ArtifactBuildSource::Existing {
                digest: DIGEST_A.to_string()
            }
        );
        assert_eq!(artifacts[0].format, PackageFormat::TarZstd);
        assert_eq!(state.active_build_digest().as_deref(), Some(DIGEST_A));

        // Selecting a replacement file stops reuse until it is checked.
        state.archive_mut().selection = Some(selection(SELECTION_A, 10));
        assert_eq!(
            state.artifacts(),
            Err(ArtifactDraftError::Archive(
                ArchiveSelectionError::SelectedBuildRequired
            ))
        );
        assert_eq!(state.active_build_digest(), None);
    }

    #[test]
    fn partial_launch_tier_can_never_cross_wire_boundary() {
        let mut state = single_build_state();
        let LaunchMode::Launchable(tier) = &mut state.launch else {
            panic!("launchable");
        };
        tier.profiles[0].profile_id = "Invalid ID".to_string();
        assert!(state.launch_intent().is_err());

        let mut state = single_build_state();
        let row = state.add_build().expect("second build");
        state.set_build_targets(row, vec!["windows-x86_64".to_string()]);
        assert!(matches!(
            state.launch_intent(),
            Err(AdpPublishValidationViolation::ArtifactWithoutGameProfile { .. })
        ));
    }

    #[test]
    fn play_targets_are_limited_to_the_profiles_build() {
        let (mut state, windows, linux) = two_build_state();
        let LaunchMode::Launchable(tier) = &mut state.launch else {
            panic!("launchable");
        };
        let windows_game = tier
            .profiles_for_build(windows)
            .next()
            .expect("profile")
            .row_id;
        assert_eq!(tier.profile_targets(windows_game), vec!["windows-x86_64"]);
        assert!(!tier.assign_publisher_default(windows_game, "linux-x86_64", true));
        let _ = linux;
    }

    #[test]
    fn removing_a_build_drops_its_profiles_and_assignments() {
        let (mut state, windows, linux) = two_build_state();
        let removed = state.remove_build(linux).expect("removed");
        assert!(
            removed.is_some(),
            "the removed build's selection is returned"
        );
        assert_eq!(state.builds.len(), 1);
        let LaunchMode::Launchable(tier) = &state.launch else {
            panic!("launchable");
        };
        assert!(tier
            .profiles
            .iter()
            .all(|profile| profile.build_row == windows));
        assert_eq!(tier.platforms, vec!["windows-x86_64"]);
        assert!(
            state.remove_build(windows).is_none(),
            "the last build stays"
        );
        assert!(state.launch_intent().expect("valid").is_some());
    }

    #[test]
    fn build_count_is_capped_by_live_archive_selections() {
        let mut state = PublishState::new("owner".to_string(), LaunchMode::DownloadOnly);
        for _ in 1..MAX_BUILDS {
            assert!(state.add_build().is_some());
        }
        assert!(state.add_build().is_none());
    }

    fn two_artifact_metadata() -> AuthoritativeAdpEditMetadataPresent {
        use arcadestr_core::adp_publish_contract::AuthoritativeArtifact;
        let target = |raw: &str| parse_platform_tag(raw).expect("target");
        let artifact = |index,
                        id: &str,
                        digest: &str,
                        format: PackageFormat,
                        raw_format: &str,
                        raw_target: &str| {
            AuthoritativeAdpEditTag::Artifact {
                event_tag_index: index,
                raw: vec![
                    "artifact".into(),
                    id.into(),
                    digest.into(),
                    raw_format.into(),
                    raw_target.into(),
                ],
                raw_artifact_id: Some(id.into()),
                valid_artifact_id: Some(ArtifactId::parse(id).expect("id")),
                artifact: Some(AuthoritativeArtifact {
                    id: ArtifactId::parse(id).expect("id"),
                    digest: digest.into(),
                    raw_format: raw_format.into(),
                    format: Some(format),
                    raw_targets: vec![raw_target.into()],
                    targets: vec![target(raw_target)],
                }),
                rejection: None,
            }
        };
        let launch = |index, id: &str, executable: &str, artifact_id: &str| {
            AuthoritativeAdpEditTag::Launch {
                event_tag_index: index,
                raw: Vec::new(),
                raw_profile_id: Some(id.into()),
                valid_profile_id: Some(ProfileId::parse(id).expect("id")),
                raw_artifact_id: Some(artifact_id.into()),
                valid_artifact_id: Some(ArtifactId::parse(artifact_id).expect("artifact id")),
                profile: Some(LaunchProfile {
                    id: ProfileId::parse(id).expect("id"),
                    display_name: "Play".into(),
                    executable: RelativePath::parse(executable).expect("path"),
                    working_dir: WorkingDir::parse(".").expect("dir"),
                    arguments: Vec::new(),
                    launch_type: LaunchType::Game,
                }),
                rejection: None,
            }
        };
        AuthoritativeAdpEditMetadataPresent {
            tags: vec![
                artifact(
                    3,
                    "win",
                    DIGEST_A,
                    PackageFormat::Zip,
                    "zip",
                    "windows-x86_64",
                ),
                artifact(
                    4,
                    "linux",
                    DIGEST_B,
                    PackageFormat::TarZstd,
                    "tar.zst",
                    "linux-x86_64",
                ),
                launch(5, "play-win", "Game.exe", "win"),
                launch(6, "play-linux", "Game", "linux"),
            ],
            defects: Vec::new(),
            publisher_defaults: vec![
                PublisherLaunchDefault {
                    profile_id: ProfileId::parse("play-win").expect("id"),
                    targets: vec![target("windows-x86_64")],
                },
                PublisherLaunchDefault {
                    profile_id: ProfileId::parse("play-linux").expect("id"),
                    targets: vec![target("linux-x86_64")],
                },
            ],
        }
    }

    #[test]
    fn authority_outcomes_and_two_artifact_projection() {
        let mut model = AuthoritativeEditModel::new("owner".to_string(), LaunchMode::DownloadOnly);
        assert!(matches!(model.state, AuthoritativeEditState::Loading));
        let request = model
            .begin_load(Some("event".to_string()))
            .expect("request");
        model.apply_response(
            &request,
            Err(PublishAdpListingError::AuthoritativeRelayRefetchFailure {
                message: "offline".to_string(),
            }),
        );
        assert!(matches!(model.state, AuthoritativeEditState::RelayError(_)));
        let request = model
            .begin_load(Some("event".to_string()))
            .expect("request");
        model.apply_response(&request, Ok(AuthoritativeAdpEditMetadata::Absent));
        assert!(matches!(model.state, AuthoritativeEditState::Absent));
        assert!(model.builds.is_empty());

        let request = model
            .begin_load(Some("event".to_string()))
            .expect("request");
        model.apply_response(
            &request,
            Ok(AuthoritativeAdpEditMetadata::Present(
                two_artifact_metadata(),
            )),
        );
        assert!(matches!(
            model.state,
            AuthoritativeEditState::PresentValid(_)
        ));
        assert_eq!(
            model
                .builds
                .iter()
                .map(|build| (
                    build.artifact_id.as_str(),
                    build.targets.clone(),
                    build.existing.clone()
                ))
                .collect::<Vec<_>>(),
            vec![
                (
                    "win",
                    vec!["windows-x86_64".to_string()],
                    Some(ExistingArtifactDraft {
                        digest: DIGEST_A.to_string(),
                        format: PackageFormat::Zip
                    })
                ),
                (
                    "linux",
                    vec!["linux-x86_64".to_string()],
                    Some(ExistingArtifactDraft {
                        digest: DIGEST_B.to_string(),
                        format: PackageFormat::TarZstd
                    })
                ),
            ]
        );

        // Applied to the form, the signed metadata republishes unchanged.
        let mut state = PublishState::new("owner".to_string(), LaunchMode::DownloadOnly);
        state.apply_authoritative(model.builds.clone(), model.draft.clone());
        let intent = state.launch_intent().expect("valid").expect("launchable");
        assert_eq!(
            intent
                .launch_profiles
                .iter()
                .map(|entry| (entry.profile.id.as_str(), entry.artifact_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("play-win", "win"), ("play-linux", "linux")]
        );
        assert!(state
            .artifacts()
            .expect("artifacts")
            .iter()
            .all(|artifact| matches!(artifact.source, ArtifactBuildSource::Existing { .. })));

        let request = model
            .begin_load(Some("event".to_string()))
            .expect("request");
        model.apply_response(
            &request,
            Err(PublishAdpListingError::StaleExpectedEventId {
                expected_event_id: "old".to_string(),
                actual_event_id: "new".to_string(),
            }),
        );
        assert!(matches!(model.state, AuthoritativeEditState::Stale(_)));
        assert!(model.begin_load(None).is_none());
    }

    #[test]
    fn edited_builds_keep_their_targets_and_learn_signed_digests() {
        let (mut state, _, _) = two_build_state();
        let mut model = AuthoritativeEditModel::new("owner".to_string(), LaunchMode::DownloadOnly);
        let request = model
            .begin_load(Some("event".to_string()))
            .expect("request");
        model.apply_response(
            &request,
            Ok(AuthoritativeAdpEditMetadata::Present(
                two_artifact_metadata(),
            )),
        );
        state.merge_existing_artifacts(&model.builds);
        assert_eq!(
            state
                .builds
                .iter()
                .map(|build| build
                    .draft
                    .existing
                    .as_ref()
                    .map(|existing| existing.digest.clone()))
                .collect::<Vec<_>>(),
            vec![Some(DIGEST_A.to_string()), Some(DIGEST_B.to_string())]
        );
        assert_eq!(state.builds[0].draft.targets, vec!["windows-x86_64"]);
    }

    #[test]
    fn prepare_publish_requires_builds_for_fulfillment_or_launch() {
        let state = single_build_state();
        let extension = PublishAdpListingRequestExtension {
            launch_tier: state.launch_intent().expect("valid"),
            ..Default::default()
        };
        assert_eq!(
            prepare_publish(request(), extension.clone(), false),
            Err(ArchiveSelectionError::SelectedBuildRequired)
        );
        assert_eq!(
            prepare_publish(request(), extension.clone(), true),
            Err(ArchiveSelectionError::SelectedBuildRequired)
        );
        let mut with_builds = request();
        with_builds.artifacts = state.artifacts().expect("artifacts");
        let prepared = prepare_publish(with_builds, extension, true).expect("prepared");
        assert!(prepared.request.file_path.is_none());
        assert_eq!(prepared.request.artifacts.len(), 1);

        let mut no_fulfillment = request();
        no_fulfillment.artifacts = state.artifacts().expect("artifacts");
        let prepared = prepare_publish(
            no_fulfillment,
            PublishAdpListingRequestExtension::default(),
            false,
        )
        .expect("buy-only");
        assert!(prepared.request.artifacts.is_empty());
    }

    #[test]
    fn retry_preserves_prepared_payload_including_partial_publication() {
        let (state, _, _) = two_build_state();
        let mut with_builds = request();
        with_builds.artifacts = state.artifacts().expect("artifacts");
        let prepared = prepare_publish(
            with_builds,
            PublishAdpListingRequestExtension {
                launch_tier: state.launch_intent().expect("valid"),
                acknowledged_removed_profile_ids: vec![ProfileId::parse("removed").expect("id")],
                ..Default::default()
            },
            true,
        )
        .expect("prepared");
        let mut attempt = PublishAttempt::default();
        attempt.start(prepared.clone());
        attempt.fail(PublishAdpListingError::PartialPublication {
            cause: Box::new(PublishAdpListingError::Upload {
                message: "second server failed".to_string(),
            }),
            successful_servers: vec!["https://one.example".to_string()],
        });
        assert_eq!(attempt.prepared, Some(prepared));
        assert_eq!(
            attempt.partial_successful_servers,
            vec!["https://one.example"]
        );
        let overlay = PublishIdentityOverlay {
            existing_event_id: Some("published-event".to_string()),
            d_tag: Some("published-id".to_string()),
            pending_d_tag: None,
        };
        let current = overlay_publish_identity(
            attempt.prepared.as_ref().expect("prepared attempt"),
            overlay.clone(),
        );
        let retry = partial_retry_payload(&attempt, current.clone(), overlay);
        assert_eq!(retry, current);
        assert_eq!(
            retry.request.artifacts,
            attempt
                .prepared
                .as_ref()
                .expect("prepared")
                .request
                .artifacts
        );
    }

    #[test]
    fn durable_drafts_keep_bindings_but_never_restore_staged_builds() {
        let (state, _, _) = two_build_state();
        let LaunchMode::Launchable(original) = state.launch.clone() else {
            panic!("launchable");
        };
        let encoded = serde_json::to_value(&original).expect("draft JSON");
        arcadestr_core::publisher_recovery::validate_draft_payload(&encoded)
            .expect("no native handles");
        let restored: LaunchTierDraft = serde_json::from_value(encoded).expect("restore draft");
        assert_eq!(
            restored.publisher_default_assignments,
            original.publisher_default_assignments
        );
        // A confirmed executable stays bound to the selection it was picked
        // from, which comes back with the draft.
        assert_eq!(
            restored.profiles[0].executable.confirmed,
            original.profiles[0].executable.confirmed
        );
        let builds = state
            .builds
            .iter()
            .map(|build| build.draft.clone())
            .collect::<Vec<_>>();
        let encoded = serde_json::to_value(&builds).expect("builds JSON");
        arcadestr_core::publisher_recovery::validate_durable_payload(&encoded)
            .expect("no native handles");
        let mut restored_state = PublishState::new("owner".to_string(), LaunchMode::DownloadOnly);
        restored_state.apply_authoritative(
            serde_json::from_value(encoded).expect("restore builds"),
            LaunchMode::Launchable(restored),
        );
        assert!(
            restored_state.artifacts().is_err(),
            "files must be selected again"
        );
        assert!(restored_state.launch_intent().is_err());
    }

    #[test]
    fn identity_overlay_changes_only_identity() {
        let prepared = PreparedPublish {
            request: request(),
            extension: PublishAdpListingRequestExtension::default(),
        };
        let updated = overlay_publish_identity(
            &prepared,
            PublishIdentityOverlay {
                existing_event_id: Some("event".to_string()),
                d_tag: Some("id".to_string()),
                pending_d_tag: Some("pending".to_string()),
            },
        );
        assert_eq!(updated.request.artifacts, prepared.request.artifacts);
        assert_eq!(updated.extension, prepared.extension);
        assert_eq!(updated.request.existing_event_id.as_deref(), Some("event"));
        assert_eq!(updated.request.existing_d_tag.as_deref(), Some("id"));
    }

    fn dirty_snapshot(state: &PublishState) -> PublishDirtySnapshot {
        PublishDirtySnapshot::capture(
            state,
            ProviderBuildFields::default(),
            Vec::new(),
            DefectReviewState::default(),
        )
    }

    #[test]
    fn dirty_snapshot_tracks_builds_but_excludes_transient_archive_state() {
        let (mut state, windows, _) = two_build_state();
        let before = dirty_snapshot(&state);
        {
            let archive = state.archive_mut();
            archive.busy = true;
            archive.error = Some(ArchiveSelectionError::Transport);
            archive.operation_generation = 99;
        }
        assert_eq!(before, dirty_snapshot(&state));
        state.set_build_artifact_id(windows, "windows".to_string());
        assert_ne!(before, dirty_snapshot(&state));
        let (mut state, _, linux) = two_build_state();
        let before = dirty_snapshot(&state);
        state.set_build_targets(linux, vec!["linux-aarch64".to_string()]);
        assert_ne!(before, dirty_snapshot(&state));
    }

    #[test]
    fn local_expiry_hint_never_drives_a_transition() {
        let mut archive = ArchiveSelectionState::new("owner".to_string());
        archive.selection = Some(selection(SELECTION_A, 0));
        archive.summary = Some(summary(SELECTION_A));
        archive.selected_build = Some(build(SELECTION_A));
        assert!(archive.build_ready());
        assert!(archive.error.is_none());
    }
}
