//! Feature-scoped A3.5 launch-tier editor.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use arcadestr_core::adp_publish_contract::{
    AdpLaunchTierIntent, AdpPublishValidationViolation, AuthoritativeAdpEditDefect,
    AuthoritativeProfileRejection,
};
use arcadestr_core::archive_inspection_contract::{
    ArchiveCandidate, ArchiveCandidateConfidence, ArchiveCandidateReason, ArchiveEntryKind,
    ArchiveFileSelection, ArchiveHazardCategory, ArchiveHazardDetail, ArchivePage,
    ArchivePageRequest, ArchivePathRuleCode, ArchiveSearch, ArchiveSelectionId,
    ArchiveWarningCategory, ArchiveWarningDetail, QueryArchiveCandidatesRequest,
    QueryArchiveFilesRequest, QueryArchiveHazardsRequest, QueryArchiveWarningsRequest,
    QueryArchiveWorkingDirectoriesRequest, SelectableArchiveFile, SelectableWorkingDirectory,
};
use arcadestr_core::distribution::{
    parse_platform_tag, LaunchType, NoLaunchTierReason, PackageFormat, WorkingDir,
};

use crate::publish_state::{
    AuthoritativeEditModel, AuthoritativeEditState, BuildState, BuildStatus, DefectReviewState,
    DraftRowId, LaunchMode, LaunchProfileDraft, ProfileDraftError, PublishState, MAX_BUILDS,
};
use crate::tauri_bridge::{
    invoke_query_archive_candidates, invoke_query_archive_files, invoke_query_archive_hazards,
    invoke_query_archive_warnings, invoke_query_archive_working_directories,
};
use crate::ui_v2::components::{
    Dialog, DialogClosePolicy, DialogCloseRequest, DialogDismissal, DialogWidth,
};

use super::publish::{archive_error_message, archive_request_id};

const PAGE_SIZE: u16 = 100;
const DETAIL_PAGE_SIZE: u16 = 200;
const ARGUMENT_MAX: usize = 32;
const LARGE_BROWSE_TOTAL: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerKind {
    Executable,
    WorkingDirectory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OpenPicker {
    row_id: DraftRowId,
    kind: PickerKind,
    browse_all: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HazardPage {
    label: &'static str,
    page: ArchivePage<ArchiveHazardDetail>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WarningPage {
    label: &'static str,
    page: ArchivePage<ArchiveWarningDetail>,
}

fn package_format_label(format: &PackageFormat) -> &'static str {
    match format {
        PackageFormat::Zip => "ZIP",
        PackageFormat::TarZstd => "tar + Zstandard",
        PackageFormat::TarGz => "tar + gzip",
    }
}

fn candidate_confidence(value: ArchiveCandidateConfidence) -> &'static str {
    match value {
        ArchiveCandidateConfidence::High => "High confidence",
        ArchiveCandidateConfidence::Medium => "Medium confidence",
        ArchiveCandidateConfidence::Low => "Low confidence",
    }
}

fn candidate_reason(value: ArchiveCandidateReason) -> &'static str {
    match value {
        ArchiveCandidateReason::GodotPackageBesideBinary => "Godot package is beside this binary",
        ArchiveCandidateReason::UnityDataDirectoryBesideBinary => {
            "Unity data directory is beside this binary"
        }
        ArchiveCandidateReason::UnrealWin64Layout => "Matches an Unreal Win64 build layout",
        ArchiveCandidateReason::WindowsExecutableExtension { archive_root: true } => {
            "Windows executable at archive root"
        }
        ArchiveCandidateReason::WindowsExecutableExtension {
            archive_root: false,
        } => "Windows .exe file",
        ArchiveCandidateReason::UnixExecutableMode { archive_root: true } => {
            "Executable Unix file at archive root"
        }
        ArchiveCandidateReason::UnixExecutableMode {
            archive_root: false,
        } => "Archive marks this Unix file executable",
    }
}

fn launch_type_value(value: &LaunchType) -> &'static str {
    match value {
        LaunchType::Game => "game",
        LaunchType::Config => "config",
        LaunchType::Server => "server",
        LaunchType::Editor => "editor",
        LaunchType::Tool => "tool",
    }
}

fn parse_launch_type(value: &str) -> LaunchType {
    match value {
        "config" => LaunchType::Config,
        "server" => LaunchType::Server,
        "editor" => LaunchType::Editor,
        "tool" => LaunchType::Tool,
        _ => LaunchType::Game,
    }
}

fn source_property(kind: PickerKind) -> &'static str {
    match kind {
        PickerKind::Executable => {
            "Files inside the build you chose. Suggestions come first; use Browse all files to see everything."
        }
        PickerKind::WorkingDirectory => {
            "Folders inside the build you chose. \".\" is the folder the game is installed in."
        }
    }
}

fn format_indices(indices: &[usize]) -> String {
    match indices {
        [] => "listing-level (no individual tag)".to_string(),
        [index] => format!("tag index {index}"),
        _ => format!(
            "tag indices {}",
            indices
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn defect_copy(defect: &AuthoritativeAdpEditDefect) -> (String, &'static str) {
    match defect {
        AuthoritativeAdpEditDefect::MissingArtifact => (
            "No valid build is declared; listing-level defect".to_string(),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::MalformedArtifact {
            event_tag_index,
            rejection,
        } => (
            format!(
                "Malformed build ({rejection:?}) at {}",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::UnsupportedArtifactFormat {
            event_tag_index,
            raw_format,
        } => (
            format!(
                "Unsupported package format {raw_format:?} at {}",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::InvalidArtifactTarget {
            event_tag_index,
            raw_target,
        } => (
            format!(
                "Invalid build target {raw_target:?} at {}",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::NonCanonicalArtifactTarget {
            event_tag_index,
            raw_target,
            canonical,
        } => (
            format!(
                "Noncanonical build target {raw_target:?}; use {canonical:?} ({})",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::DuplicateArtifactId {
            artifact_id,
            event_tag_indices,
        } => (
            format!(
                "Build ID {:?} is declared more than once at {}",
                artifact_id.as_str(),
                format_indices(event_tag_indices)
            ),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::DuplicateArtifactDigest {
            digest,
            event_tag_indices,
        } => (
            format!(
                "Two builds declare the same file {digest} at {}",
                format_indices(event_tag_indices)
            ),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::OverlappingArtifactTarget {
            target,
            event_tag_indices,
        } => (
            format!(
                "Target {}-{} is claimed by more than one build at {}",
                target.os,
                target.arch,
                format_indices(event_tag_indices)
            ),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::UndeclaredArtifactTarget {
            event_tag_index,
            target,
        } => (
            format!(
                "Build target {}-{} is not a listed platform ({})",
                target.os,
                target.arch,
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::UncoveredPlatformTarget { target } => (
            format!(
                "Platform {}-{} has no build; listing-level defect",
                target.os, target.arch
            ),
            "publish-launch-builds",
        ),
        AuthoritativeAdpEditDefect::MissingPlatform => (
            "No platform tag; listing-level defect".to_string(),
            "publish-launch-platforms",
        ),
        AuthoritativeAdpEditDefect::MalformedPlatform { event_tag_index } => (
            format!(
                "Malformed platform at {}",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-platforms",
        ),
        AuthoritativeAdpEditDefect::InvalidPlatform {
            event_tag_index,
            raw_platform,
        } => (
            format!(
                "Invalid platform {:?} at {}",
                raw_platform,
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-platforms",
        ),
        AuthoritativeAdpEditDefect::NonCanonicalPlatform {
            event_tag_index,
            raw_platform,
            canonical,
        } => (
            format!(
                "Noncanonical platform {raw_platform:?}; use {canonical:?} ({})",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-platforms",
        ),
        AuthoritativeAdpEditDefect::MalformedLaunch {
            event_tag_index,
            rejection,
        } => (
            format!(
                "Malformed launch profile ({}) at {}",
                profile_rejection_copy(rejection),
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::DuplicateProfileId {
            profile_id,
            event_tag_indices,
        } => (
            format!(
                "Duplicate profile ID {:?} at {}",
                profile_id.as_str(),
                format_indices(event_tag_indices)
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::UnknownLaunchType {
            event_tag_index,
            raw_launch_type,
        } => (
            format!(
                "Unknown launch type {raw_launch_type:?} at {}; it was interpreted as tool",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::UnknownLaunchArtifact {
            event_tag_index,
            artifact_id,
        } => (
            format!(
                "Launch profile names unknown build {artifact_id:?} ({})",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::ArtifactWithoutGameProfile { artifact_id } => (
            format!("Build {:?} has no valid game profile", artifact_id.as_str()),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::MalformedLaunchDefault {
            event_tag_index,
            raw_profile_id,
        } => (
            format!(
                "Malformed Automatic Play profile reference {:?} at {}",
                raw_profile_id,
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::DuplicateLaunchDefaultProfile {
            profile_id,
            event_tag_indices,
        } => (
            format!(
                "Automatic Play profile {:?} is declared more than once at {}",
                profile_id.as_str(),
                format_indices(event_tag_indices)
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::InvalidLaunchDefaultTarget {
            event_tag_index,
            raw_target,
        } => (
            format!(
                "Invalid Automatic Play target {raw_target:?} at {}",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::NonCanonicalLaunchDefaultTarget {
            event_tag_index,
            raw_target,
            canonical,
        } => (
            format!(
                "Noncanonical Automatic Play target {raw_target:?}; use {canonical:?} ({})",
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::UndeclaredLaunchDefaultTarget {
            event_tag_index,
            target,
        } => (
            format!(
                "Automatic Play target {}-{} is not declared by the listing ({})",
                target.os,
                target.arch,
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::OverlappingLaunchDefaultTarget {
            target,
            event_tag_indices,
        } => (
            format!(
                "Automatic Play target {}-{} is claimed by multiple profiles at {}",
                target.os,
                target.arch,
                format_indices(event_tag_indices)
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::UncoveredLaunchDefaultTarget { target } => (
            format!(
                "Automatic Play target {}-{} has no profile; listing-level defect",
                target.os, target.arch
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::LaunchDefaultOutsideArtifact {
            event_tag_index,
            profile_id,
            target,
        } => (
            format!(
                "Automatic Play profile {:?} is not part of the {}-{} build ({})",
                profile_id.as_str(),
                target.os,
                target.arch,
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::DanglingLaunchDefault {
            event_tag_index,
            profile_id,
        } => (
            format!(
                "Automatic Play profile {:?} does not exist ({})",
                profile_id.as_str(),
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
        AuthoritativeAdpEditDefect::NonGameLaunchDefault {
            event_tag_index,
            profile_id,
        } => (
            format!(
                "Automatic Play profile {:?} is not a game ({})",
                profile_id.as_str(),
                format_indices(&[*event_tag_index])
            ),
            "publish-launch-profiles",
        ),
    }
}

fn profile_rejection_copy(rejection: &AuthoritativeProfileRejection) -> String {
    match rejection {
        AuthoritativeProfileRejection::MissingRequiredElement => "required element missing".into(),
        AuthoritativeProfileRejection::ProfileId(reason) => format!("profile ID: {reason:?}"),
        AuthoritativeProfileRejection::Executable(reason) => format!("executable: {reason:?}"),
        AuthoritativeProfileRejection::WorkingDir(reason) => format!("working dir: {reason:?}"),
        AuthoritativeProfileRejection::Arguments(reason) => format!("arguments: {reason:?}"),
        AuthoritativeProfileRejection::DisplayName(reason) => format!("display name: {reason:?}"),
        AuthoritativeProfileRejection::ArtifactId(reason) => format!("build ID: {reason:?}"),
        AuthoritativeProfileRejection::UnknownArtifact { artifact_id } => {
            format!("unknown build {artifact_id:?}")
        }
    }
}

/// Launch-path confirmation depends on a current build selection. Without one
/// the archive problem is the actionable cause; do not cascade per-profile
/// binding errors beneath it.
fn visible_profile_errors(
    errors: Vec<ProfileDraftError>,
    archive_ready: bool,
) -> Vec<ProfileDraftError> {
    errors
        .into_iter()
        .filter(|error| {
            archive_ready
                || !matches!(
                    error,
                    ProfileDraftError::ExecutableNotConfirmed
                        | ProfileDraftError::WorkingDirectoryNotConfirmed
                )
        })
        .collect()
}

fn profile_error_copy(error: ProfileDraftError) -> &'static str {
    match error {
        ProfileDraftError::InvalidId => "ID must match [a-z0-9][a-z0-9_-]{0,63}.",
        ProfileDraftError::DuplicateId => "Profile ID must be unique.",
        ProfileDraftError::InvalidDisplayName => "Display name must be 1–64 safe characters.",
        ProfileDraftError::InvalidArguments => {
            "Arguments allow at most 32 rows, 1024 characters each, and no NUL."
        }
        ProfileDraftError::ExecutableNotConfirmed => {
            "Select this executable from the current archive index."
        }
        ProfileDraftError::WorkingDirectoryNotConfirmed => {
            "Select this working directory from the current archive index."
        }
    }
}

/// Plain-language copy for a launch/build violation, plus the DOM id of the
/// control that fixes it. Never hide the specific cause behind a generic
/// "finish the launch settings" message: the publisher can't act on that.
pub(super) fn launch_violation_copy(
    violation: &AdpPublishValidationViolation,
) -> (String, &'static str) {
    use AdpPublishValidationViolation as V;
    const BUILDS: &str = "publish-launch-builds";
    const PLATFORMS: &str = "publish-launch-platforms";
    const PROFILES: &str = "publish-launch-profiles";
    const FILE: &str = "publish-build-file";
    match violation {
        V::MissingArtifact => ("Add a build: choose the file players download.".into(), FILE),
        V::MalformedArtifact { artifact_id, .. } | V::UnsupportedArtifactFormat { artifact_id, .. } => (
            format!("The file of build \"{artifact_id}\" can't be published. Choose a ZIP, tar.gz or tar.zst file."),
            FILE,
        ),
        V::DuplicateArtifactId { artifact_id } => (
            format!("Two builds use the ID \"{}\". Give each build its own ID.", artifact_id.as_str()),
            BUILDS,
        ),
        V::DuplicateArtifactDigest { .. } => (
            "Two builds use the same file. Each build needs its own file.".into(),
            FILE,
        ),
        V::EmptyArtifactTargets { artifact_id } => (
            format!("Build \"{}\" has no platform. Add the platforms it runs on.", artifact_id.as_str()),
            PLATFORMS,
        ),
        V::InvalidArtifactTarget { target, .. }
        | V::NonCanonicalArtifactTarget { target, .. }
        | V::InvalidLaunchPlatform { platform: target }
        | V::NonCanonicalLaunchPlatform { platform: target, .. }
        | V::InvalidPlatform { platform: target } => (
            format!("\"{target}\" isn't a supported platform. Remove it and add it again from the list."),
            PLATFORMS,
        ),
        V::UnsupportedPlatformOs { os } => (format!("The operating system \"{os}\" isn't supported."), PLATFORMS),
        V::UnsupportedPlatformArch { arch } => (format!("The architecture \"{arch}\" isn't supported."), PLATFORMS),
        V::OverlappingArtifactTarget { target } => (
            format!("{}-{} is in more than one build. Each platform belongs to one build.", target.os, target.arch),
            PLATFORMS,
        ),
        V::UndeclaredArtifactTarget { target } | V::UncoveredPlatformTarget { target } => (
            format!("{}-{} has no build. Add it to a build or remove it.", target.os, target.arch),
            PLATFORMS,
        ),
        V::MissingLaunchPlatform => ("Add at least one platform to the build.".into(), PLATFORMS),
        V::UnknownLaunchArtifact { artifact_id, .. } => (
            if artifact_id.is_empty() {
                "A launch option belongs to a build that no longer exists. Remove it and add it again.".into()
            } else {
                format!(
                    "The build ID \"{artifact_id}\" isn't valid. Use lowercase letters, numbers, - and _, starting with a letter or number."
                )
            },
            BUILDS,
        ),
        V::InvalidLaunchDisplayName { profile_id, .. } => (
            format!("Launch option \"{profile_id}\" needs a name of 1–64 characters."),
            PROFILES,
        ),
        V::InvalidLaunchArguments { profile_id, .. } | V::LaunchArgumentsSerialization { profile_id } => (
            format!("The arguments of launch option \"{profile_id}\" aren't valid: at most 32, each up to 1024 characters."),
            PROFILES,
        ),
        V::InvalidLaunchTagLength { profile_id, .. } => (
            format!("Launch option \"{profile_id}\" is too long. Shorten its name, path or arguments."),
            PROFILES,
        ),
        V::MalformedLaunchProfile { profile_id, rejection } => (
            match rejection {
                AuthoritativeProfileRejection::MissingRequiredElement => {
                    if profile_id.trim().is_empty() {
                        "A launch option has no program yet. Choose the file Play starts.".into()
                    } else {
                        format!("Launch option \"{profile_id}\" has no program yet. Choose the file Play starts.")
                    }
                }
                AuthoritativeProfileRejection::ProfileId(_) => {
                    if profile_id.trim().is_empty() {
                        "A launch option needs a name.".into()
                    } else {
                        format!("The launch option ID \"{profile_id}\" isn't valid. Use lowercase letters, numbers, - and _.")
                    }
                }
                other => format!("Launch option \"{profile_id}\" isn't valid ({}).", profile_rejection_copy(other)),
            },
            PROFILES,
        ),
        V::UnsupportedLaunchType { profile_id, launch_type } => (
            format!("Launch option \"{profile_id}\" has an unsupported type \"{launch_type}\"."),
            PROFILES,
        ),
        V::DuplicateLaunchProfileId { profile_id } => (
            format!("Two launch options use the ID \"{}\". Give each one its own ID.", profile_id.as_str()),
            PROFILES,
        ),
        V::ArtifactWithoutGameProfile { artifact_id } => (
            format!("Build \"{}\" needs a launch option for Play. Add one and choose its program.", artifact_id.as_str()),
            PROFILES,
        ),
        V::MissingGameLaunchProfile => ("Add a launch option for Play and choose its program.".into(), PROFILES),
        V::MissingLaunchDefault
        | V::MalformedLaunchDefault
        | V::DanglingLaunchDefault { .. }
        | V::EmptyLaunchDefaultTargets { .. } => (
            "Choose which launch option Play starts.".into(),
            PROFILES,
        ),
        V::DuplicateLaunchDefaultProfile { profile_id } => (
            format!("Launch option \"{}\" is set as Play more than once.", profile_id.as_str()),
            PROFILES,
        ),
        V::NonGameLaunchDefault { profile_id } => (
            format!("Play can only start a launch option of type game; \"{}\" isn't one.", profile_id.as_str()),
            PROFILES,
        ),
        V::InvalidLaunchDefaultTarget { target } | V::NonCanonicalLaunchDefaultTarget { target, .. } => (
            format!("Play is set for \"{target}\", which isn't a supported platform."),
            PROFILES,
        ),
        V::UndeclaredLaunchDefaultTarget { target }
        | V::LaunchDefaultOutsideArtifact { target, .. } => (
            format!("Play is set for {}-{}, but that platform isn't in this launch option's build.", target.os, target.arch),
            PROFILES,
        ),
        V::OverlappingLaunchDefaultTarget { target } => (
            format!("More than one launch option is set as Play on {}-{}. Keep one.", target.os, target.arch),
            PROFILES,
        ),
        V::UncoveredLaunchDefaultTarget { target } => (
            format!("Choose what Play starts on {}-{}.", target.os, target.arch),
            PROFILES,
        ),
        other => (format!("The launch settings aren't valid yet ({other:?})."), PROFILES),
    }
}

fn hazard_copy(detail: &ArchiveHazardDetail) -> String {
    match detail {
        ArchiveHazardDetail::PathRule { display_path, code } => {
            format!("{display_path}: {}", path_rule_copy(*code))
        }
        ArchiveHazardDetail::Symlink { display_path } => {
            format!("{display_path}: symbolic links are forbidden")
        }
        ArchiveHazardDetail::Hardlink { display_path } => {
            format!("{display_path}: hard links are forbidden")
        }
        ArchiveHazardDetail::Collision { display_paths } => format!(
            "Names collide case-insensitively: {}",
            display_paths.join(", ")
        ),
        ArchiveHazardDetail::Other { display_path } => {
            format!("{display_path}: entry is not a regular file or directory")
        }
        ArchiveHazardDetail::Undecodable { lossy, byte_length } => format!(
            "Undecodable entry {lossy:?} ({byte_length} filename bytes); rename it in the build"
        ),
        ArchiveHazardDetail::TypeConflict {
            display_path,
            container_kind,
        } => format!(
            "{display_path}: conflicting archive entry type {}",
            entry_kind_copy(*container_kind)
        ),
        ArchiveHazardDetail::ZipCountMismatch { declared, parsed } => {
            format!("ZIP entry count mismatch: header declares {declared}, parser found {parsed}")
        }
    }
}

fn path_rule_copy(code: ArchivePathRuleCode) -> &'static str {
    match code {
        ArchivePathRuleCode::Rule1Absolute => "rule 1: absolute path",
        ArchivePathRuleCode::Rule2ParentSegment => "rule 2: parent (..) segment",
        ArchivePathRuleCode::Rule3Backslash => "rule 3: backslash",
        ArchivePathRuleCode::Rule4ColonOrPrefix => "rule 4: colon, drive, or device prefix",
        ArchivePathRuleCode::Rule5ControlCharacter => "rule 5: control character",
        ArchivePathRuleCode::Rule6EmptyOrDotSegment => "rule 6: empty or dot segment",
        ArchivePathRuleCode::Rule7TrailingSpaceOrPeriod => "rule 7: trailing space or period",
        ArchivePathRuleCode::Rule8ReservedDeviceName => "rule 8: reserved device name",
        ArchivePathRuleCode::Rule9LengthExceeded => "rule 9: path or segment is too long",
    }
}

fn entry_kind_copy(kind: ArchiveEntryKind) -> &'static str {
    match kind {
        ArchiveEntryKind::File => "file",
        ArchiveEntryKind::Directory => "directory",
        ArchiveEntryKind::Symlink => "symlink",
        ArchiveEntryKind::Hardlink => "hardlink",
        ArchiveEntryKind::Other => "other",
    }
}

fn warning_copy(detail: &ArchiveWarningDetail) -> String {
    match detail {
        ArchiveWarningDetail::EfsDivergence(detail) => format!(
            "Filename encoding differs: UTF-8 {:?}, CP437 {:?} ({} bytes). Re-export with one unambiguous name.",
            detail.utf8, detail.cp437, detail.byte_length
        ),
        ArchiveWarningDetail::ExtensionMismatch(detail) => format!(
            "Filename extension suggests {}, but inspection detected {}. The detected format is authoritative.",
            detail
                .extension_format
                .as_ref()
                .map(package_format_label)
                .unwrap_or("an unknown format"),
            package_format_label(&detail.detected_format)
        ),
    }
}

fn hazard_categories(state: &PublishState) -> Vec<(ArchiveHazardCategory, &'static str, u64)> {
    let Some(summary) = state.archive().summary.as_ref() else {
        return Vec::new();
    };
    let counts = &summary.counts.hazards;
    [
        (
            ArchiveHazardCategory::PathRule,
            "Path-rule violations",
            counts.path_rule,
        ),
        (
            ArchiveHazardCategory::Symlink,
            "Symbolic links",
            counts.symlink,
        ),
        (
            ArchiveHazardCategory::Hardlink,
            "Hard links",
            counts.hardlink,
        ),
        (
            ArchiveHazardCategory::Collision,
            "Colliding names",
            counts.collision,
        ),
        (
            ArchiveHazardCategory::Other,
            "Unsupported entry types",
            counts.other,
        ),
        (
            ArchiveHazardCategory::Undecodable,
            "Undecodable names",
            counts.undecodable,
        ),
        (
            ArchiveHazardCategory::TypeConflict,
            "Type conflicts",
            counts.type_conflict,
        ),
        (
            ArchiveHazardCategory::ZipCountMismatch,
            "ZIP count mismatch",
            counts.zip_count_mismatch,
        ),
    ]
    .into_iter()
    .filter(|(_, _, count)| *count > 0)
    .collect()
}

fn warning_categories(state: &PublishState) -> Vec<(ArchiveWarningCategory, &'static str, u64)> {
    let Some(summary) = state.archive().summary.as_ref() else {
        return Vec::new();
    };
    let counts = &summary.counts.warnings;
    [
        (
            ArchiveWarningCategory::EfsDivergence,
            "Filename encoding divergence",
            counts.efs_divergence,
        ),
        (
            ArchiveWarningCategory::ExtensionMismatch,
            "Extension mismatch",
            counts.extension_mismatch,
        ),
    ]
    .into_iter()
    .filter(|(_, _, count)| *count > 0)
    .collect()
}

/// Targets of the active build: the platform editor edits one build at a time.
fn active_build_targets(state: &PublishState) -> Vec<String> {
    state.active().draft.targets.clone()
}

/// Applies a new target list to the active build and mirrors the listing's
/// declared platforms into the legacy comma-separated field.
fn set_active_build_targets(
    state: RwSignal<PublishState>,
    platforms_input: RwSignal<String>,
    targets: Vec<String>,
) {
    state.update(|state| {
        let row = state.active_build;
        state.set_build_targets(row, targets);
        platforms_input.set(state.declared_targets().join(", "));
    });
}

/// Switch between download-only and launchable, keeping the builds and their
/// targets. Returns whether the mode changed.
pub(super) fn apply_launch_choice(
    state: &mut PublishState,
    launchable: bool,
    _platforms_input: &str,
) -> bool {
    state.set_launchable(launchable)
}

/// Human label of one build slot, e.g. "windows · windows-x86_64".
pub(super) fn build_label(build: &BuildState) -> String {
    let id = build.draft.effective_artifact_id();
    if build.draft.targets.is_empty() {
        format!("{id} · no platform yet")
    } else {
        format!("{id} · {}", build.draft.targets.join(", "))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReviewArtifact {
    /// A newly picked file; its digest exists once publishing has staged it.
    Selected {
        filename: String,
        digest: Option<String>,
    },
    Existing {
        digest: String,
    },
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReviewBuild {
    label: String,
    format: Option<PackageFormat>,
    artifact: ReviewArtifact,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LaunchReviewProjection {
    launch_tier: Option<AdpLaunchTierIntent>,
    builds: Vec<ReviewBuild>,
    warnings: Vec<String>,
}

fn review_artifact(build: &BuildState) -> ReviewArtifact {
    let archive = &build.archive;
    archive
        .selection
        .as_ref()
        .filter(|_| archive.file_ready())
        .map(|selection| ReviewArtifact::Selected {
            filename: selection.safe_filename.as_str().to_string(),
            digest: archive
                .selected_build
                .as_ref()
                .filter(|selected| selected.selection_id == selection.selection_id)
                .map(|selected| selected.sha256.as_str().to_string()),
        })
        .or_else(|| {
            build
                .draft
                .existing
                .as_ref()
                .filter(|_| archive.selection.is_none())
                .map(|existing| ReviewArtifact::Existing {
                    digest: existing.digest.clone(),
                })
        })
        .unwrap_or(ReviewArtifact::None)
}

fn validated_review_projection(
    state: &PublishState,
    artifact_enabled: bool,
    warnings: Vec<String>,
) -> Result<LaunchReviewProjection, String> {
    let launch_tier = state.launch_intent().map_err(|error| {
        format!("Launch review is blocked by invalid launch metadata: {error:?}")
    })?;
    let builds = if artifact_enabled {
        state
            .builds
            .iter()
            .map(|build| ReviewBuild {
                label: build_label(build),
                format: build.package_format(),
                artifact: review_artifact(build),
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(LaunchReviewProjection {
        launch_tier,
        builds,
        warnings,
    })
}

/// Player-facing name of a canonical `<os>-<arch>` target.
pub(super) fn platform_display(target: &str) -> String {
    match target {
        "windows-x86_64" => "Windows x86_64".into(),
        "windows-aarch64" => "Windows ARM64".into(),
        "linux-x86_64" => "Linux x86_64".into(),
        "linux-aarch64" => "Linux ARM64".into(),
        "macos-x86_64" => "macOS Intel".into(),
        "macos-aarch64" => "macOS Apple silicon".into(),
        other => other.to_string(),
    }
}

/// What a build is called in the list and editor: players know builds by
/// platform, and the artifact ID is internal.
pub(super) fn build_title(build: &BuildState) -> String {
    if build.draft.targets.is_empty() {
        "New build".to_string()
    } else {
        build
            .draft
            .targets
            .iter()
            .map(|target| platform_display(target))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The file line of a build row: the new file, the kept signed one, or none.
fn build_file_line(build: &BuildState) -> String {
    let format = build
        .package_format()
        .as_ref()
        .map(package_format_label)
        .unwrap_or("");
    match (&build.archive.selection, &build.draft.existing) {
        (Some(selection), _) if format.is_empty() => selection.safe_filename.as_str().to_string(),
        (Some(selection), _) => format!("{} · {format}", selection.safe_filename.as_str()),
        (None, Some(_)) => format!("Current file kept · {format}"),
        (None, None) => "No file yet".to_string(),
    }
}

fn build_status_copy(status: BuildStatus) -> (&'static str, &'static str, &'static str) {
    match status {
        BuildStatus::Ready => ("✓", "Ready", "v2-hub-build-status-ready"),
        BuildStatus::Checking => ("…", "Checking file", "v2-hub-build-status-busy"),
        BuildStatus::FileProblems => ("!", "File has problems", "v2-hub-build-status-attention"),
        BuildStatus::NeedsFile => ("!", "Needs a file", "v2-hub-build-status-attention"),
        BuildStatus::NeedsPlatform => ("!", "Needs a platform", "v2-hub-build-status-attention"),
        BuildStatus::NeedsPlay => (
            "!",
            "Choose what Play starts",
            "v2-hub-build-status-attention",
        ),
    }
}

#[component]
pub(super) fn BuildStatusBadge(status: BuildStatus) -> impl IntoView {
    let (icon, label, class) = build_status_copy(status);
    view! {
        <span class=format!("v2-hub-build-status {class}")>
            <span aria-hidden="true">{icon}</span>
            {label}
        </span>
    }
}

/// Every build of the release, one row each; a row opens its editor.
#[component]
pub(super) fn BuildList(
    state: RwSignal<PublishState>,
    distribution_revision: RwSignal<u64>,
    on_open: Callback<DraftRowId>,
    disabled: Signal<bool>,
) -> impl IntoView {
    let rows = move || {
        state.with(|state| {
            state
                .builds
                .iter()
                .map(|build| {
                    let row = build.draft.row_id;
                    let status = state.build_status(row).unwrap_or(BuildStatus::NeedsFile);
                    (
                        row,
                        build_title(build),
                        build.draft.targets.clone(),
                        build_file_line(build),
                        status,
                    )
                })
                .collect::<Vec<_>>()
        })
    };
    let coverage = move || {
        let targets = state.with(PublishState::declared_targets);
        if targets.is_empty() {
            "No platforms yet. Open a build to add the systems it runs on.".to_string()
        } else {
            format!(
                "Players on {} can get your game.",
                targets
                    .iter()
                    .map(|target| platform_display(target))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    };
    let count = move || state.with(|state| state.builds.len());
    view! {
        <div id="publish-launch-builds" class="v2-hub-build-list">
            <ul class="v2-hub-build-rows" aria-label="Builds">
                {move || rows().into_iter().map(|(row, title, targets, file_line, status)| {
                    let attention = status.needs_attention();
                    let (_, status_label, _) = build_status_copy(status);
                    view! {
                        <li>
                            <button type="button"
                                class=if attention { "v2-hub-build-row v2-hub-build-row-attention" } else { "v2-hub-build-row" }
                                aria-label=format!("Edit build {title}, {status_label}")
                                disabled=move || disabled.get()
                                on:click=move |_| on_open.run(row)>
                                <span class="v2-hub-build-row-main">
                                    <span class="v2-hub-card-title">{title.clone()}</span>
                                    {(!targets.is_empty()).then(|| view! {
                                        <span class="v2-create-chip-row">
                                            {targets.iter().map(|target| view! { <span class="v2-create-chip">{target.clone()}</span> }).collect_view()}
                                        </span>
                                    })}
                                    <span class="v2-create-help">{file_line}</span>
                                </span>
                                <BuildStatusBadge status=status />
                                <span class="v2-hub-row-action" aria-hidden="true">{if attention { "Fix >" } else { "Edit >" }}</span>
                            </button>
                        </li>
                    }
                }).collect_view()}
            </ul>
            <div class="v2-create-row-between v2-hub-build-list-foot">
                <p class="v2-create-help">{coverage}</p>
                <button type="button" class="v2-btn-secondary v2-hub-add"
                    disabled=move || { disabled.get() || count() >= MAX_BUILDS }
                    on:click=move |_| {
                        let mut added = None;
                        state.update(|state| added = state.add_build());
                        distribution_revision.update(|revision| *revision = revision.wrapping_add(1));
                        if let Some(row) = added {
                            on_open.run(row);
                        }
                    }>
                    {move || format!("+ Add build ({} of {MAX_BUILDS})", count())}
                </button>
            </div>
        </div>
    }
}

/// Top of one build's editor: the way back, its name and status, and removal.
/// Removal asks first because it also drops the build's launch options.
#[component]
pub(super) fn BuildEditorHeader(
    state: RwSignal<PublishState>,
    platforms_input: RwSignal<String>,
    distribution_revision: RwSignal<u64>,
    on_back: Callback<()>,
    on_remove: Callback<Option<ArchiveFileSelection>>,
    disabled: Signal<bool>,
) -> impl IntoView {
    let confirming = RwSignal::new(false);
    let title = move || state.with(|state| build_title(state.active()));
    let status = move || {
        state.with(|state| {
            state
                .build_status(state.active_build)
                .unwrap_or(BuildStatus::NeedsFile)
        })
    };
    let remove = move |_| {
        let mut removed = None;
        state.update(|state| {
            let row = state.active_build;
            removed = state.remove_build(row);
            platforms_input.set(state.declared_targets().join(", "));
        });
        confirming.set(false);
        distribution_revision.update(|revision| *revision = revision.wrapping_add(1));
        if let Some(selection) = removed {
            on_remove.run(selection);
        }
        on_back.run(());
    };
    view! {
        <div class="v2-hub-build-editor-head">
            <nav aria-label="Breadcrumb" class="v2-hub-build-back">
                <button type="button" class="v2-btn-ghost" on:click=move |_| on_back.run(())>"< All builds"</button>
            </nav>
            <div class="v2-create-row-between">
                <div class="v2-hub-build-editor-title">
                    <h3 id="publish-build-editor-title" class="v2-hub-card-title">{title}</h3>
                    {move || view! { <BuildStatusBadge status=status() /> }}
                </div>
                <Show when=move || state.with(|state| state.builds.len() > 1)>
                    <Show
                        when=move || confirming.get()
                        fallback=move || view! {
                            <button type="button" class="v2-btn-ghost v2-btn-danger" disabled=move || disabled.get() on:click=move |_| confirming.set(true)>"Remove build"</button>
                        }
                    >
                        <div class="v2-hub-confirm" role="group" aria-label="Confirm removing this build">
                            <span class="v2-create-help">"Remove this build and its launch options?"</span>
                            <button type="button" class="v2-btn-ghost v2-btn-danger" disabled=move || disabled.get() on:click=remove>"Remove"</button>
                            <button type="button" class="v2-btn-ghost" on:click=move |_| confirming.set(false)>"Cancel"</button>
                        </div>
                    </Show>
                </Show>
            </div>
        </div>
    }
}

/// Editor of the active build, in the order a developer works: its file, the
/// platforms it runs on, then what Play starts. Without children (a store
/// page without a build) only the platforms are shown.
#[component]
pub(super) fn PublishLaunchEditor(
    state: RwSignal<PublishState>,
    platforms_input: RwSignal<String>,
    distribution_revision: RwSignal<u64>,
    platform_revision: RwSignal<u64>,
    surfaced_warnings: RwSignal<Vec<String>>,
    disabled: Signal<bool>,
    /// The build file control; the file picker lives with the publish form.
    #[prop(optional)]
    children: Option<Children>,
) -> impl IntoView {
    let file_step = children;
    let has_file_step = file_step.is_some();
    let os_choice = RwSignal::new("windows".to_string());
    let arch_choice = RwSignal::new("x86_64".to_string());
    let picker = RwSignal::new(None::<OpenPicker>);
    let picker_search = RwSignal::new(String::new());
    let candidate_target = RwSignal::new(String::new());
    let picker_offset = RwSignal::new(0_u64);
    let picker_generation = RwSignal::new(0_u64);
    let picker_selection_id = RwSignal::new(None::<ArchiveSelectionId>);
    let picker_loading = RwSignal::new(false);
    let picker_error = RwSignal::new(None::<String>);
    let file_page = RwSignal::new(None::<ArchivePage<SelectableArchiveFile>>);
    let directory_page = RwSignal::new(None::<ArchivePage<SelectableWorkingDirectory>>);
    let candidate_page = RwSignal::new(None::<ArchivePage<ArchiveCandidate>>);
    let hazard_pages = RwSignal::new(Vec::<HazardPage>::new());
    let warning_pages = RwSignal::new(Vec::<WarningPage>::new());
    let hazard_loading = RwSignal::new(false);
    let hazard_error = RwSignal::new(None::<String>);
    let hazard_generation = RwSignal::new(0_u64);
    let archive_selection_id = Memo::new(move |_| {
        state.with(|state| {
            state
                .archive()
                .summary
                .as_ref()
                .map(|summary| summary.selection.selection_id.clone())
        })
    });

    let close_picker = Callback::new(move |()| {
        picker_generation.update(|generation| *generation = generation.wrapping_add(1));
        picker_selection_id.set(None);
        picker_loading.set(false);
        file_page.set(None);
        directory_page.set(None);
        candidate_page.set(None);
        picker.set(None);
    });

    Effect::new(move |_| {
        let current = archive_selection_id.get();
        if picker_selection_id
            .get_untracked()
            .is_some_and(|selection_id| Some(selection_id) != current)
        {
            close_picker.run(());
        }
    });

    Effect::new(move |_| {
        let selected = archive_selection_id.get();
        hazard_generation.update(|generation| *generation = generation.wrapping_add(1));
        let generation = hazard_generation.get_untracked();
        hazard_pages.set(Vec::new());
        warning_pages.set(Vec::new());
        surfaced_warnings.set(Vec::new());
        hazard_error.set(None);
        hazard_loading.set(false);
        let Some(selection_id) = selected else {
            return;
        };
        let snapshot = state.get_untracked();
        let owner = snapshot.archive().owner_npub.clone();
        let hazards = hazard_categories(&snapshot);
        let warnings = warning_categories(&snapshot);
        if hazards.is_empty() && warnings.is_empty() {
            return;
        }
        hazard_loading.set(true);
        spawn_local(async move {
            let page = match ArchivePageRequest::new(0, DETAIL_PAGE_SIZE) {
                Ok(page) => page,
                Err(error) => {
                    if hazard_generation.get_untracked() == generation {
                        hazard_error.set(Some(error.to_string()));
                        hazard_loading.set(false);
                    }
                    return;
                }
            };
            for (category, label, _) in hazards {
                let request_id = match archive_request_id() {
                    Ok(value) => value,
                    Err(error) => {
                        if hazard_generation.get_untracked() == generation {
                            hazard_error.set(Some(archive_error_message(&error)));
                        }
                        continue;
                    }
                };
                match invoke_query_archive_hazards(QueryArchiveHazardsRequest {
                    request_id,
                    selection_id: selection_id.clone(),
                    expected_publisher_npub: owner.clone(),
                    category,
                    page,
                })
                .await
                {
                    Ok(response)
                        if state
                            .get_untracked()
                            .archive()
                            .selection
                            .as_ref()
                            .is_some_and(|selection| selection.selection_id == selection_id) =>
                    {
                        hazard_pages.update(|pages| {
                            pages.push(HazardPage {
                                label,
                                page: response.page,
                            })
                        });
                    }
                    Ok(_) => return,
                    Err(error) if hazard_generation.get_untracked() == generation => {
                        hazard_error.set(Some(archive_error_message(&error)))
                    }
                    Err(_) => return,
                }
            }
            for (category, label, _) in warnings {
                let request_id = match archive_request_id() {
                    Ok(value) => value,
                    Err(error) => {
                        if hazard_generation.get_untracked() == generation {
                            hazard_error.set(Some(archive_error_message(&error)));
                        }
                        continue;
                    }
                };
                match invoke_query_archive_warnings(QueryArchiveWarningsRequest {
                    request_id,
                    selection_id: selection_id.clone(),
                    expected_publisher_npub: owner.clone(),
                    category,
                    page,
                })
                .await
                {
                    Ok(response)
                        if state
                            .get_untracked()
                            .archive()
                            .selection
                            .as_ref()
                            .is_some_and(|selection| selection.selection_id == selection_id) =>
                    {
                        let surfaced = response
                            .page
                            .items
                            .iter()
                            .map(warning_copy)
                            .collect::<Vec<_>>();
                        warning_pages.update(|pages| {
                            pages.push(WarningPage {
                                label,
                                page: response.page,
                            })
                        });
                        surfaced_warnings.update(|warnings| warnings.extend(surfaced));
                    }
                    Ok(_) => return,
                    Err(error) if hazard_generation.get_untracked() == generation => {
                        hazard_error.set(Some(archive_error_message(&error)))
                    }
                    Err(_) => return,
                }
            }
            if hazard_generation.get_untracked() == generation {
                hazard_loading.set(false);
            }
        });
    });

    Effect::new(move |_| {
        let open = picker.get();
        let search_text = picker_search.get();
        let candidate_target_value = candidate_target.get();
        let offset = picker_offset.get();
        let Some(open) = open else {
            return;
        };
        picker_generation.update(|generation| *generation = generation.wrapping_add(1));
        let generation = picker_generation.get_untracked();
        picker_loading.set(true);
        picker_error.set(None);
        file_page.set(None);
        directory_page.set(None);
        candidate_page.set(None);
        spawn_local(async move {
            TimeoutFuture::new(250).await;
            if picker_generation.get_untracked() != generation {
                return;
            }
            let search = match ArchiveSearch::parse(&search_text) {
                Ok(search) => search,
                Err(error) => {
                    picker_error.set(Some(error.to_string()));
                    picker_loading.set(false);
                    return;
                }
            };
            let page = match ArchivePageRequest::new(offset, PAGE_SIZE) {
                Ok(page) => page,
                Err(error) => {
                    picker_error.set(Some(error.to_string()));
                    picker_loading.set(false);
                    return;
                }
            };
            let snapshot = state.get_untracked();
            let Some(ref selection) = snapshot.archive().selection else {
                picker_error.set(Some("Select and inspect an archive first.".into()));
                picker_loading.set(false);
                return;
            };
            let queried_selection_id = selection.selection_id.clone();
            let owner = snapshot.archive().owner_npub.clone();
            let result = match open.kind {
                PickerKind::WorkingDirectory => {
                    let request_id = match archive_request_id() {
                        Ok(value) => value,
                        Err(error) => {
                            picker_error.set(Some(archive_error_message(&error)));
                            picker_loading.set(false);
                            return;
                        }
                    };
                    invoke_query_archive_working_directories(
                        QueryArchiveWorkingDirectoriesRequest {
                            request_id,
                            selection_id: selection.selection_id.clone(),
                            expected_publisher_npub: owner,
                            search,
                            page,
                        },
                    )
                    .await
                    .map(|response| {
                        if picker_generation.get_untracked() == generation
                            && picker_selection_id.get_untracked().as_ref()
                                == Some(&queried_selection_id)
                            && state
                                .get_untracked()
                                .archive()
                                .selection
                                .as_ref()
                                .is_some_and(|selection| {
                                    selection.selection_id == queried_selection_id
                                })
                        {
                            directory_page.set(Some(response.page));
                        }
                    })
                }
                PickerKind::Executable if open.browse_all => {
                    let request_id = match archive_request_id() {
                        Ok(value) => value,
                        Err(error) => {
                            picker_error.set(Some(archive_error_message(&error)));
                            picker_loading.set(false);
                            return;
                        }
                    };
                    invoke_query_archive_files(QueryArchiveFilesRequest {
                        request_id,
                        selection_id: selection.selection_id.clone(),
                        expected_publisher_npub: owner,
                        search,
                        page,
                    })
                    .await
                    .map(|response| {
                        if picker_generation.get_untracked() == generation
                            && picker_selection_id.get_untracked().as_ref()
                                == Some(&queried_selection_id)
                            && state
                                .get_untracked()
                                .archive()
                                .selection
                                .as_ref()
                                .is_some_and(|selection| {
                                    selection.selection_id == queried_selection_id
                                })
                        {
                            file_page.set(Some(response.page));
                        }
                    })
                }
                PickerKind::Executable => {
                    let target = snapshot
                        .launch_platforms()
                        .into_iter()
                        .find(|target| target == &candidate_target_value)
                        .or_else(|| snapshot.launch_platforms().first().cloned());
                    let Some(platform) = target.and_then(|raw| parse_platform_tag(&raw)) else {
                        picker_error.set(Some(
                            "Add a platform first, then choose the program to run.".into(),
                        ));
                        picker_loading.set(false);
                        return;
                    };
                    let request_id = match archive_request_id() {
                        Ok(value) => value,
                        Err(error) => {
                            picker_error.set(Some(archive_error_message(&error)));
                            picker_loading.set(false);
                            return;
                        }
                    };
                    invoke_query_archive_candidates(QueryArchiveCandidatesRequest {
                        request_id,
                        selection_id: selection.selection_id.clone(),
                        expected_publisher_npub: owner,
                        search,
                        platform,
                        page,
                    })
                    .await
                    .map(|response| {
                        if picker_generation.get_untracked() == generation
                            && picker_selection_id.get_untracked().as_ref()
                                == Some(&queried_selection_id)
                            && state
                                .get_untracked()
                                .archive()
                                .selection
                                .as_ref()
                                .is_some_and(|selection| {
                                    selection.selection_id == queried_selection_id
                                })
                        {
                            candidate_page.set(Some(response.page));
                        }
                    })
                }
            };
            if picker_generation.get_untracked() == generation {
                if let Err(error) = result {
                    picker_error.set(Some(archive_error_message(&error)));
                }
                picker_loading.set(false);
            }
        });
    });

    let choose_file = Callback::new(move |item: SelectableArchiveFile| {
        let Some(open) = picker.get_untracked() else {
            return;
        };
        let Some(selection_id) = picker_selection_id.get_untracked() else {
            return;
        };
        if state
            .get_untracked()
            .archive()
            .selection
            .as_ref()
            .is_none_or(|selection| selection.selection_id != selection_id)
        {
            close_picker.run(());
            return;
        }
        state.update(|state| {
            if let LaunchMode::Launchable(tier) = &mut state.launch {
                if let Some(profile) = tier
                    .profiles
                    .iter_mut()
                    .find(|profile| profile.row_id == open.row_id)
                {
                    profile.executable.confirm(
                        selection_id,
                        item.path.clone(),
                        item.path.as_str().to_string(),
                    );
                }
            }
        });
        distribution_revision.update(|revision| *revision = revision.wrapping_add(1));
        close_picker.run(());
    });

    let choose_candidate = Callback::new(move |item: ArchiveCandidate| {
        choose_file.run(SelectableArchiveFile {
            path: item.path,
            declared_size: 0,
        });
    });

    let choose_directory = Callback::new(move |item: SelectableWorkingDirectory| {
        let Some(open) = picker.get_untracked() else {
            return;
        };
        let Some(selection_id) = picker_selection_id.get_untracked() else {
            return;
        };
        if state
            .get_untracked()
            .archive()
            .selection
            .as_ref()
            .is_none_or(|selection| selection.selection_id != selection_id)
        {
            close_picker.run(());
            return;
        }
        state.update(|state| {
            if let LaunchMode::Launchable(tier) = &mut state.launch {
                if let Some(profile) = tier
                    .profiles
                    .iter_mut()
                    .find(|profile| profile.row_id == open.row_id)
                {
                    profile.working_dir.confirm(
                        selection_id,
                        item.directory.clone(),
                        item.directory.as_str().to_string(),
                    );
                }
            }
        });
        distribution_revision.update(|revision| *revision = revision.wrapping_add(1));
        close_picker.run(());
    });

    let open_picker = Callback::new(move |(row_id, kind): (DraftRowId, PickerKind)| {
        let Some(selection_id) = archive_selection_id.get_untracked() else {
            return;
        };
        picker_selection_id.set(Some(selection_id));
        picker_search.set(String::new());
        let snapshot = state.get_untracked();
        let assigned_target = match &snapshot.launch {
            LaunchMode::Launchable(tier) => tier
                .publisher_default_assignments
                .iter()
                .find(|assignment| assignment.row_id == row_id)
                .map(|assignment| assignment.target.clone()),
            LaunchMode::DownloadOnly => None,
        };
        candidate_target.set(
            assigned_target
                .or_else(|| snapshot.launch_platforms().first().cloned())
                .unwrap_or_default(),
        );
        picker_offset.set(0);
        file_page.set(None);
        directory_page.set(None);
        candidate_page.set(None);
        picker.set(Some(OpenPicker {
            row_id,
            kind,
            browse_all: false,
        }));
    });

    let launchable = move || matches!(state.get().launch, LaunchMode::Launchable(_));
    let profile_rows = move || {
        state.with(|state| match &state.launch {
            LaunchMode::Launchable(tier) => tier
                .profiles_for_build(state.active_build)
                .map(|profile| profile.row_id)
                .collect::<Vec<_>>(),
            LaunchMode::DownloadOnly => Vec::new(),
        })
    };

    let file_step = file_step.map(|children| view! {
        <div id="publish-build-step-file" class="v2-hub-block">
            <div class="v2-hub-block-heading">
                <h3 class="v2-hub-block-title">"1 · Build file"</h3>
                <p class="v2-create-help">"The archive players on this build's platforms download: ZIP, tar.gz or tar.zst."</p>
            </div>
            {children()}
            <ArchiveSafety state=state hazard_pages=hazard_pages warning_pages=warning_pages loading=hazard_loading error=hazard_error />
        </div>
    });
    let needs_play_here = move || {
        state.with(|state| state.build_status(state.active_build) == Some(BuildStatus::NeedsPlay))
    };

    view! {
        <section class="v2-create-launch v2-hub-block" aria-label=if has_file_step { "Build settings" } else { "Platforms" }>
            {file_step}

            <div class="v2-hub-block">
                <div class="v2-hub-block-heading">
                    <h3 id="publish-launch-title" class="v2-hub-block-title">{if has_file_step { "2 · Platforms it runs on" } else { "Platforms" }}</h3>
                    <p class="v2-create-help">{if has_file_step {
                        "Add every system this build runs on. Players only download the build for their own system."
                    } else {
                        "The systems your game will run on. Each one gets its own system requirements on the store page."
                    }}</p>
                </div>
                <PlatformEditor state=state platforms_input=platforms_input distribution_revision=distribution_revision platform_revision=platform_revision os_choice=os_choice arch_choice=arch_choice disabled=disabled />
            </div>

            <Show when=move || has_file_step && matches!(state.get().launch, LaunchMode::DownloadOnly)>
                <p class="v2-create-inline-note">"Download only: players download the file and run it themselves; there's no Play button."</p>
            </Show>

            <Show when=move || has_file_step && launchable()>
                <div id="publish-launch-profiles" class="v2-hub-block">
                    <div class="v2-hub-block-heading v2-create-row-between">
                        <div>
                            <h3 class="v2-hub-block-title">"3 · What Play starts"</h3>
                            <p class="v2-create-help">"Pick the program players start with Play. Add more launch options for things like a settings tool or a server."</p>
                        </div>
                        <button type="button" class="v2-btn-secondary v2-hub-add" disabled=move || disabled.get() on:click=move |_| {
                            state.update(|state| { state.add_profile(); });
                            distribution_revision.update(|revision| *revision = revision.wrapping_add(1));
                        }>"+ Add launch option"</button>
                    </div>
                    <Show when=move || needs_play_here() && !profile_rows().is_empty()>
                        <p class="v2-create-inline-error" role="alert">"Choose what Play starts on every platform of this build: tick \"Play starts this\" on one launch option."</p>
                    </Show>
                    <Show when=move || state.get().archive().summary.is_none() && !profile_rows().is_empty()>
                        <p class="v2-create-help" role="note">"Choose the build file first; then you can pick the program from inside it."</p>
                    </Show>
                    <Show
                        when=move || !profile_rows().is_empty()
                        fallback=|| view! { <p class="v2-create-empty">"No launch options yet. Add one, then choose the program Play starts."</p> }
                    >
                        <div class="v2-hub-profile-list">
                            <For each=profile_rows key=|row| *row let:row_id>
                                <ProfileCard state=state row_id=row_id rows=Signal::derive(profile_rows) open_picker=open_picker distribution_revision=distribution_revision disabled=disabled />
                            </For>
                        </div>
                    </Show>
                </div>
            </Show>

            <Dialog
                id="publish-path-picker"
                open=Signal::derive(move || picker.get().is_some())
                title=Signal::derive(move || match picker.get().map(|open| open.kind) {
                    Some(PickerKind::WorkingDirectory) => "Choose the working directory".to_string(),
                    _ => "Choose the program Play starts".to_string(),
                })
                kicker="From your build"
                width=DialogWidth::Wide
                policy=DialogClosePolicy::Dismissible
                dismissal=DialogDismissal::keyboard_and_button()
                close_label="Cancel"
                on_close=UnsyncCallback::new(move |_: DialogCloseRequest| close_picker.run(()))
            >
                <Show when=move || picker.get().is_some()>
                    <PathPickerShell picker=picker search=picker_search candidate_target=candidate_target offset=picker_offset loading=picker_loading error=picker_error file_page=file_page directory_page=directory_page candidate_page=candidate_page choose_file=choose_file choose_directory=choose_directory choose_candidate=choose_candidate state=state />
                </Show>
            </Dialog>
        </section>
    }
}

fn update_profile(
    state: RwSignal<PublishState>,
    row_id: DraftRowId,
    edit: impl FnOnce(&mut LaunchProfileDraft),
) {
    state.update(|state| {
        if let LaunchMode::Launchable(tier) = &mut state.launch {
            if let Some(profile) = tier
                .profiles
                .iter_mut()
                .find(|profile| profile.row_id == row_id)
            {
                edit(profile);
            }
        }
    });
}

/// One launch option. Keyed by its row so typing never rebuilds the card and
/// focus stays in the field being edited.
#[component]
fn ProfileCard(
    state: RwSignal<PublishState>,
    row_id: DraftRowId,
    rows: Signal<Vec<DraftRowId>>,
    open_picker: Callback<(DraftRowId, PickerKind)>,
    distribution_revision: RwSignal<u64>,
    disabled: Signal<bool>,
) -> impl IntoView {
    let profile = move || {
        state.with(|state| match &state.launch {
            LaunchMode::Launchable(tier) => tier
                .profiles
                .iter()
                .find(|profile| profile.row_id == row_id)
                .cloned(),
            LaunchMode::DownloadOnly => None,
        })
    };
    let bump =
        move || distribution_revision.update(|revision| *revision = revision.wrapping_add(1));
    let index = move || {
        rows.get()
            .iter()
            .position(|row| *row == row_id)
            .unwrap_or_default()
    };
    let count = move || rows.get().len();
    let archive_ready = move || state.with(|state| state.archive().summary.is_some());
    let errors = move || {
        let validation = state.with(|state| match &state.launch {
            LaunchMode::Launchable(tier) => tier
                .live_profile_validation()
                .into_iter()
                .find(|entry| entry.row_id == row_id)
                .map(|entry| entry.errors)
                .unwrap_or_default(),
            LaunchMode::DownloadOnly => Vec::new(),
        });
        visible_profile_errors(validation, archive_ready())
    };
    let has_error = move |kind: ProfileDraftError| errors().contains(&kind);
    let is_game = move || profile().is_some_and(|profile| profile.launch_type == LaunchType::Game);
    let is_default = move || matches!(state.get().launch, LaunchMode::Launchable(tier) if tier.profile_has_publisher_defaults(row_id));
    let targets = move || match state.get().launch {
        LaunchMode::Launchable(tier) => tier.profile_targets(row_id),
        LaunchMode::DownloadOnly => Vec::new(),
    };
    // Advanced fields hide behind a disclosure unless one of them is wrong.
    let advanced_problem = move || {
        errors().iter().any(|error| {
            matches!(
                error,
                ProfileDraftError::InvalidArguments
                    | ProfileDraftError::WorkingDirectoryNotConfirmed
            )
        })
    };
    let name_id = format!("publish-profile-{}-name", row_id_text(row_id));
    let type_id = format!("publish-profile-{}-type", row_id_text(row_id));
    let program_label_id = format!("publish-profile-{}-program", row_id_text(row_id));
    let workdir_label_id = format!("publish-profile-{}-workdir", row_id_text(row_id));

    view! {
        <article class="v2-hub-card v2-hub-profile-card">
            <div class="v2-create-row-between">
                <h4 class="v2-hub-card-title">{move || {
                    let name = profile().map(|profile| profile.display_name).unwrap_or_default();
                    if name.trim().is_empty() { format!("Launch option {}", index() + 1) } else { name }
                }}</h4>
                <div class="v2-hub-card-actions">
                    <Show when=move || { count() > 1 }>
                        <button type="button" class="v2-btn-ghost v2-hub-icon-btn" aria-label="Move up" title="Move up" disabled=move || disabled.get() || index() == 0 on:click=move |_| {
                            let target = index().saturating_sub(1);
                            state.update(|state| if let LaunchMode::Launchable(tier) = &mut state.launch { tier.reorder_profile(row_id, target); });
                            bump();
                        }>"↑"</button>
                        <button type="button" class="v2-btn-ghost v2-hub-icon-btn" aria-label="Move down" title="Move down" disabled=move || { disabled.get() || index() + 1 >= count() } on:click=move |_| {
                            let target = index() + 1;
                            state.update(|state| if let LaunchMode::Launchable(tier) = &mut state.launch { tier.reorder_profile(row_id, target); });
                            bump();
                        }>"↓"</button>
                    </Show>
                    <button type="button" class="v2-btn-ghost v2-btn-danger" disabled=move || disabled.get() on:click=move |_| {
                        state.update(|state| if let LaunchMode::Launchable(tier) = &mut state.launch { tier.remove_profile(row_id); });
                        bump();
                    }>"Remove"</button>
                </div>
            </div>

            <div class="v2-create-field-pair">
                <div class="v2-hub-field">
                    <label for=name_id.clone() class="v2-create-field-label">"Name players see"</label>
                    <input id=name_id class="v2-input" placeholder="Play"
                        aria-invalid=move || if has_error(ProfileDraftError::InvalidDisplayName) { "true" } else { "false" }
                        prop:value=move || profile().map(|profile| profile.display_name).unwrap_or_default()
                        on:input:target=move |event| {
                            let next = event.target().value();
                            update_profile(state, row_id, |profile| profile.display_name = next);
                            bump();
                        }
                        disabled=move || disabled.get() />
                    {move || has_error(ProfileDraftError::InvalidDisplayName).then(|| view! { <p class="v2-create-inline-error">"Enter a name of 1–64 characters."</p> })}
                </div>
                <div class="v2-hub-field">
                    <span id=program_label_id.clone() class="v2-create-field-label">"Program"</span>
                    <button type="button" class="v2-create-file-button"
                        aria-labelledby=program_label_id
                        aria-invalid=move || if has_error(ProfileDraftError::ExecutableNotConfirmed) { "true" } else { "false" }
                        disabled=move || disabled.get() || !archive_ready()
                        on:click=move |_| open_picker.run((row_id, PickerKind::Executable))>
                        {move || {
                            let text = profile().map(|profile| profile.executable.text).unwrap_or_default();
                            if !archive_ready() && text.is_empty() { "Choose the build file first".to_string() }
                            else if text.is_empty() { "Choose the program…".to_string() }
                            else { text }
                        }}
                    </button>
                    {move || has_error(ProfileDraftError::ExecutableNotConfirmed).then(|| view! {
                        <p class="v2-create-inline-error">{if profile().is_some_and(|profile| profile.executable.stale) { "The build file changed. Choose the program again." } else { "Choose the program Play starts." }}</p>
                    })}
                </div>
            </div>

            <Show when=is_game>
                <div class="v2-hub-play-default">
                    <label class="v2-create-checkbox-row">
                        <input type="checkbox"
                            prop:checked=is_default
                            on:change:target=move |event| {
                                let checked = event.target().checked();
                                state.update(|state| if let LaunchMode::Launchable(tier) = &mut state.launch { tier.set_publisher_default_profile(row_id, checked); });
                                bump();
                            }
                            disabled=move || disabled.get() />
                        "Play starts this"
                    </label>
                    <Show when=move || { is_default() && targets().len() > 1 }>
                        <fieldset class="v2-hub-inline-fieldset">
                            <legend class="v2-create-help">"On these platforms:"</legend>
                            {move || targets().into_iter().map(|target| {
                                let checked_target = target.clone();
                                let changed_target = target.clone();
                                view! {
                                    <label class="v2-create-checkbox-row">
                                        <input type="checkbox"
                                            prop:checked=move || matches!(state.get().launch, LaunchMode::Launchable(tier) if tier.publisher_default_assignments.iter().any(|assignment| assignment.row_id == row_id && assignment.target == checked_target))
                                            on:change:target=move |event| {
                                                let checked = event.target().checked();
                                                state.update(|state| if let LaunchMode::Launchable(tier) = &mut state.launch { tier.assign_publisher_default(row_id, &changed_target, checked); });
                                                bump();
                                            }
                                            disabled=move || disabled.get() />
                                        {target}
                                    </label>
                                }
                            }).collect_view()}
                        </fieldset>
                    </Show>
                </div>
            </Show>

            <details class="v2-hub-more" prop:open=move || advanced_problem()>
                <summary>"More options · type, working directory, arguments"</summary>
                <div class="v2-hub-more-body">
                    <div class="v2-create-field-pair">
                        <div class="v2-hub-field">
                            <label for=type_id.clone() class="v2-create-field-label">"Type"</label>
                            <select id=type_id class="v2-input"
                                prop:value=move || profile().map(|profile| launch_type_value(&profile.launch_type)).unwrap_or("game")
                                on:change:target=move |event| {
                                    let value = parse_launch_type(&event.target().value());
                                    state.update(|state| if let LaunchMode::Launchable(tier) = &mut state.launch { tier.set_profile_launch_type(row_id, value); });
                                    bump();
                                }
                                disabled=move || disabled.get()>
                                <option value="game">"Game"</option>
                                <option value="config">"Settings / configuration"</option>
                                <option value="server">"Server"</option>
                                <option value="editor">"Editor"</option>
                                <option value="tool">"Tool"</option>
                            </select>
                        </div>
                    </div>
                    <div class="v2-hub-field">
                        <span id=workdir_label_id.clone() class="v2-create-field-label">"Working directory"</span>
                        <button type="button" class="v2-create-file-button"
                            aria-labelledby=workdir_label_id
                            aria-invalid=move || if has_error(ProfileDraftError::WorkingDirectoryNotConfirmed) { "true" } else { "false" }
                            disabled=move || disabled.get() || !archive_ready()
                            on:click=move |_| open_picker.run((row_id, PickerKind::WorkingDirectory))>
                            {move || {
                                let text = profile().map(|profile| profile.working_dir.text).unwrap_or_default();
                                if text.is_empty() || text == "." { ". (the game's install folder)".to_string() } else { text }
                            }}
                        </button>
                        {move || has_error(ProfileDraftError::WorkingDirectoryNotConfirmed).then(|| view! { <p class="v2-create-inline-error">"The build file changed. Choose the working directory again."</p> })}
                    </div>
                    <div class="v2-hub-field">
                        <div class="v2-create-row-between">
                            <span class="v2-create-field-label">"Arguments"</span>
                            <span class="v2-create-help">{move || format!("{} of {ARGUMENT_MAX}", profile().map(|profile| profile.arguments.len()).unwrap_or_default())}</span>
                        </div>
                        <For
                            each={move || (0..profile().map(|profile| profile.arguments.len()).unwrap_or_default()).collect::<Vec<usize>>()}
                            key=|argument_index| *argument_index
                            let:argument_index
                        >
                            <div class="v2-create-inline-row">
                                <input class="v2-input" aria-label=format!("Argument {}", argument_index + 1)
                                    prop:value=move || profile().and_then(|profile| profile.arguments.get(argument_index).cloned()).unwrap_or_default()
                                    on:input:target=move |event| {
                                        let value = event.target().value();
                                        update_profile(state, row_id, |profile| if let Some(argument) = profile.arguments.get_mut(argument_index) { *argument = value; });
                                        bump();
                                    }
                                    disabled=move || disabled.get() />
                                <button type="button" class="v2-btn-ghost v2-btn-danger" aria-label=format!("Remove argument {}", argument_index + 1) on:click=move |_| {
                                    update_profile(state, row_id, |profile| if argument_index < profile.arguments.len() { profile.arguments.remove(argument_index); });
                                    bump();
                                } disabled=move || disabled.get()>"Remove"</button>
                            </div>
                        </For>
                        {move || has_error(ProfileDraftError::InvalidArguments).then(|| view! { <p class="v2-create-inline-error">{profile_error_copy(ProfileDraftError::InvalidArguments)}</p> })}
                        <div class="v2-create-inline-row">
                            <button type="button" class="v2-btn-secondary" disabled=move || { disabled.get() || state.get().launch_profile_argument_count(row_id) >= ARGUMENT_MAX } on:click=move |_| {
                                update_profile(state, row_id, |profile| if profile.arguments.len() < ARGUMENT_MAX { profile.arguments.push(String::new()); });
                                bump();
                            }>"+ Add argument"</button>
                        </div>
                        <p class="v2-create-help">"Each box is passed to the program exactly as typed, one argument per box."</p>
                    </div>
                </div>
            </details>
        </article>
    }
}

fn row_id_text(row_id: DraftRowId) -> String {
    format!("{row_id:?}")
        .chars()
        .filter(char::is_ascii_digit)
        .collect()
}

#[component]
pub(super) fn PublishLaunchReview(
    state: RwSignal<PublishState>,
    artifact_enabled: Signal<bool>,
    surfaced_warnings: RwSignal<Vec<String>>,
) -> impl IntoView {
    view! {
        <section class="v2-create-subpanel" aria-labelledby="publish-launch-review-title">
            <h3 id="publish-launch-review-title" class="v2-create-subsection-title">"Exact signed launch review"</h3>
            {move || {
                let snapshot = state.get();
                match validated_review_projection(
                    &snapshot,
                    artifact_enabled.get(),
                    surfaced_warnings.get(),
                ) {
                Err(error) => view! { <p class="v2-create-alert v2-create-alert-error" role="alert">{error}</p> }.into_any(),
                Ok(review) => {
                    let artifact = if review.builds.is_empty() {
                        view! { <p class="v2-create-mono-value">"No distribution artifact"</p> }.into_any()
                    } else {
                        view! { <ul>{review.builds.into_iter().map(|build| {
                            let format = build.format.as_ref().map(package_format_label).unwrap_or("unknown format");
                            let file = match build.artifact {
                                ReviewArtifact::Selected { filename, digest: Some(digest) } => format!("new file {filename} (SHA-256 {digest})"),
                                ReviewArtifact::Selected { filename, digest: None } => format!("new file {filename} (checked and hashed when you publish)"),
                                ReviewArtifact::Existing { digest } => format!("current file kept (SHA-256 {digest})"),
                                ReviewArtifact::None => "no file selected".to_string(),
                            };
                            view! { <li class="v2-create-mono-value">{format!("{} — {format}, {file}", build.label)}</li> }
                        }).collect_view()}</ul> }.into_any()
                    };
                    match review.launch_tier {
                        None => view! {
                            <div class="v2-create-fields">
                                <p><strong>"Download only."</strong> " Players download the file; there's no Play button."</p>
                                {artifact}
                                <ReviewWarnings warnings=review.warnings />
                            </div>
                        }.into_any(),
                        Some(tier) => {
                            let publisher_defaults = tier.publisher_defaults;
                            let profiles = tier.launch_profiles;
                            view! {
                                <div class="v2-create-fields">
                                    <p><strong>"Installs and plays."</strong> " These launch settings will be published."</p>
                                    <dl class="v2-create-review-facts">
                                        <div><dt>"Builds"</dt><dd>{artifact}</dd></div>
                                        <div><dt>"What Play starts"</dt><dd>
                                            <ul>{publisher_defaults.into_iter().flat_map(|default| {
                                                let profile_id = default.profile_id.as_str().to_string();
                                                default.targets.into_iter().map(move |target| {
                                                    let profile_id = profile_id.clone();
                                                    view! { <li>{format!("{}-{} → {}", target.os, target.arch, profile_id)}</li> }
                                                })
                                            }).collect_view()}</ul>
                                        </dd></div>
                                    </dl>
                                    <ol>
                                        {profiles.into_iter().map(|entry| {
                                            let build_id = entry.artifact_id.as_str().to_string();
                                            let profile = entry.profile;
                                            let profile_id = profile.id.as_str().to_string();
                                            let display_name = profile.display_name;
                                            let launch_type = launch_type_value(&profile.launch_type);
                                            let executable = profile.executable.as_str().to_string();
                                            let working_dir = profile.working_dir.as_str().to_string();
                                            let arguments = profile.arguments;
                                            view! {
                                                <li class="v2-create-profile-card">
                                                    <dl class="v2-create-review-facts">
                                                        <div><dt>"ID"</dt><dd>{profile_id}</dd></div>
                                                        <div><dt>"Build"</dt><dd>{build_id}</dd></div>
                                                        <div><dt>"Display name"</dt><dd>{display_name}</dd></div>
                                                        <div><dt>"Type"</dt><dd>{launch_type}</dd></div>
                                                        <div><dt>"Executable"</dt><dd>{executable}</dd></div>
                                                        <div><dt>"Working directory"</dt><dd>{working_dir}</dd></div>
                                                    </dl>
                                                    <p class="v2-create-field-label">"Arguments, in order"</p>
                                                    {if arguments.is_empty() {
                                                        view! { <p class="v2-create-help">"No arguments"</p> }.into_any()
                                                    } else {
                                                        view! { <ol>{arguments.into_iter().map(|argument| view! { <li class="v2-create-mono-value">{argument}</li> }).collect_view()}</ol> }.into_any()
                                                    }}
                                                </li>
                                            }
                                        }).collect_view()}
                                    </ol>
                                    <ReviewWarnings warnings=review.warnings />
                                </div>
                            }.into_any()
                        }
                    }
                }
            }}}
        </section>
    }
}

#[component]
fn ReviewWarnings(warnings: Vec<String>) -> impl IntoView {
    (!warnings.is_empty()).then(|| view! {
        <div class="v2-create-warning-group">
            <strong>"Archive warnings surfaced during inspection"</strong>
            <ul>{warnings.into_iter().map(|warning| view! { <li>{warning}</li> }).collect_view()}</ul>
        </div>
    })
}

trait LaunchStateUi {
    fn launch_platforms(&self) -> Vec<String>;
    fn launch_profile_argument_count(&self, row_id: DraftRowId) -> usize;
}

impl LaunchStateUi for PublishState {
    /// Targets the picker can suggest executables for: the active build's.
    fn launch_platforms(&self) -> Vec<String> {
        match &self.launch {
            LaunchMode::Launchable(_) => self.active().draft.targets.clone(),
            LaunchMode::DownloadOnly => Vec::new(),
        }
    }

    fn launch_profile_argument_count(&self, row_id: DraftRowId) -> usize {
        match &self.launch {
            LaunchMode::Launchable(tier) => tier
                .profiles
                .iter()
                .find(|profile| profile.row_id == row_id)
                .map(|profile| profile.arguments.len())
                .unwrap_or_default(),
            LaunchMode::DownloadOnly => 0,
        }
    }
}

#[component]
fn PlatformEditor(
    state: RwSignal<PublishState>,
    platforms_input: RwSignal<String>,
    distribution_revision: RwSignal<u64>,
    platform_revision: RwSignal<u64>,
    os_choice: RwSignal<String>,
    arch_choice: RwSignal<String>,
    disabled: Signal<bool>,
) -> impl IntoView {
    view! {
        <div id="publish-launch-platforms" class="v2-hub-platforms">
            <div class="v2-create-chip-row" role="list" aria-label="Platforms of this build">
                {move || {
                    let targets = active_build_targets(&state.get());
                    if targets.is_empty() {
                        view! { <span class="v2-create-inline-error" role="listitem">"No platform yet. Add the systems this build runs on."</span> }.into_any()
                    } else {
                        targets.into_iter().map(|target| { let removed = target.clone(); view! { <span class="v2-create-chip" role="listitem">{target}<button type="button" class="v2-create-chip-remove" aria-label=format!("Remove {removed}") disabled=move || disabled.get() on:click=move |_| { let values = active_build_targets(&state.get_untracked()).into_iter().filter(|value| value != &removed).collect::<Vec<_>>(); set_active_build_targets(state, platforms_input, values); distribution_revision.update(|revision| *revision = revision.wrapping_add(1)); platform_revision.update(|revision| *revision = revision.wrapping_add(1)); }>"×"</button></span> } }).collect_view().into_any()
                    }
                }}
            </div>
            <div class="v2-hub-platform-add">
                <label><span class="sr-only">"Operating system"</span><select class="v2-input" prop:value=move || os_choice.get() on:change:target=move |event| os_choice.set(event.target().value()) disabled=move || disabled.get()><option value="windows">"Windows"</option><option value="linux">"Linux"</option><option value="macos">"macOS"</option></select></label>
                <label><span class="sr-only">"Architecture"</span><select class="v2-input" prop:value=move || arch_choice.get() on:change:target=move |event| arch_choice.set(event.target().value()) disabled=move || disabled.get()><option value="x86_64">"x86_64 (Intel/AMD 64-bit)"</option><option value="aarch64">"aarch64 (ARM 64-bit)"</option></select></label>
                <button type="button" class="v2-btn-secondary" disabled=move || disabled.get() on:click=move |_| {
                    let target = format!("{}-{}", os_choice.get_untracked(), arch_choice.get_untracked());
                    let mut values = active_build_targets(&state.get_untracked());
                    if !values.contains(&target) {
                        values.push(target);
                    }
                    set_active_build_targets(state, platforms_input, values);
                    distribution_revision.update(|revision| *revision = revision.wrapping_add(1));
                    platform_revision.update(|revision| *revision = revision.wrapping_add(1));
                }>"+ Add platform"</button>
            </div>
            {move || {
                let target = format!("{}-{}", os_choice.get(), arch_choice.get());
                let label = platform_display(&target);
                state.with(|state| {
                    if state.active().draft.targets.contains(&target) {
                        Some(format!("{label} is already in this build."))
                    } else {
                        state
                            .builds
                            .iter()
                            .find(|build| build.draft.row_id != state.active_build && build.draft.targets.contains(&target))
                            .map(|other| format!("{label} is in your {} build. Adding it here moves it.", build_title(other)))
                    }
                })
                .map(|note| view! { <p class="v2-create-help" role="status">{note}</p> })
            }}
        </div>
    }
}

fn download_only_capability_copy(reason: &NoLaunchTierReason) -> Option<&'static str> {
    match reason {
        NoLaunchTierReason::DownloadOnly => {
            Some("Download only: this game currently has no Play button.")
        }
        _ => None,
    }
}

/// Game-wide state of the signed launch settings. Defect links call
/// `on_target` with the control's DOM id, which may live in a build editor.
#[component]
pub(super) fn AuthoritativeLaunchStatus(
    model: AuthoritativeEditModel,
    defect_review: RwSignal<DefectReviewState>,
    disabled: Signal<bool>,
    on_target: Callback<&'static str>,
) -> impl IntoView {
    match model.state {
        AuthoritativeEditState::Loading => view! { <div class="v2-create-alert">"Loading the game's current launch settings…"</div> }.into_any(),
        AuthoritativeEditState::Absent => {
            let copy = download_only_capability_copy(&NoLaunchTierReason::DownloadOnly)
                .expect("download-only has capability copy");
            view! { <div class="v2-create-inline-note">{copy}</div> }.into_any()
        },
        AuthoritativeEditState::PresentValid(_) => view! { <div class="v2-create-inline-note">"Loaded the game's current launch settings."</div> }.into_any(),
        AuthoritativeEditState::PresentDefective(metadata) => {
            let defect_count = metadata.defects.len();
            let defect_views = metadata
                .defects
                .iter()
                .map(|defect| {
                    let (copy, target) = defect_copy(defect);
                    view! { <li><a href=format!("#{target}") on:click=move |event| { event.prevent_default(); on_target.run(target); }>{copy}</a></li> }
                })
                .collect_view();
            view! {
                <section class="v2-create-defects" aria-labelledby="publish-launch-defects-title">
                    <h4 id="publish-launch-defects-title" class="v2-create-field-label">"Problems in the current launch settings — fix before publishing"</h4>
                    <p class="v2-create-help">"Malformed signed tags are shown as evidence and are not silently repaired or preloaded."</p>
                    <ul>{defect_views}</ul>
                    <label class="v2-create-checkbox-row"><input type="checkbox" checked=move || defect_review.get().reviewed disabled=move || disabled.get() on:change:target=move |event| defect_review.update(|review| { review.reviewed = event.target().checked(); review.accepted_defect_indices = if review.reviewed { (0..defect_count).collect() } else { Vec::new() }; }) />"I've reviewed these problems; publish the settings below instead."</label>
                </section>
            }.into_any()
        },
        AuthoritativeEditState::RelayError(error) | AuthoritativeEditState::NotFound(error) => view! { <div class="v2-create-alert v2-create-alert-error" role="alert">{format!("The game's current launch settings couldn't be loaded: {error}")}</div> }.into_any(),
        AuthoritativeEditState::Stale(error) => view! {
            <div class="v2-create-alert v2-create-alert-error" role="alert">
                <strong>"This game was updated somewhere else. Publishing is blocked."</strong>
                <p>{format!("Your local work is preserved and was not overwritten ({error}). Leave this workflow, return to Published games, and reopen the latest revision before publishing.")}</p>
            </div>
        }.into_any(),
        AuthoritativeEditState::InvalidAuthority(error) => view! { <div class="v2-create-alert v2-create-alert-error" role="alert">{format!("The game's current launch settings are invalid: {error:?}")}</div> }.into_any(),
    }
}

#[component]
fn ArchiveSafety(
    state: RwSignal<PublishState>,
    hazard_pages: RwSignal<Vec<HazardPage>>,
    warning_pages: RwSignal<Vec<WarningPage>>,
    loading: RwSignal<bool>,
    error: RwSignal<Option<String>>,
) -> impl IntoView {
    let format_label = move || {
        let snapshot = state.get();
        let build = snapshot.active();
        match (&build.archive.summary, &build.draft.existing) {
            (Some(summary), _) => Some(package_format_label(&summary.detected_format).to_string()),
            (None, Some(existing)) => Some(format!(
                "{} · current build",
                package_format_label(&existing.format)
            )),
            (None, None) => None,
        }
    };
    let blocking = move || {
        state
            .get()
            .archive()
            .summary
            .as_ref()
            .is_some_and(|summary| summary.blocking_hazards)
    };
    let has_details = move || !hazard_pages.get().is_empty() || !warning_pages.get().is_empty();
    view! {
        <Show when=move || format_label().is_some()>
            <section id="publish-archive-safety" class=move || if blocking() { "v2-hub-archive-status v2-hub-archive-bad" } else { "v2-hub-archive-status" } aria-label="Build file check">
                <p class="v2-hub-archive-line" role=move || if blocking() { "alert" } else { "status" }>
                    <span class="v2-hub-archive-icon" aria-hidden="true">{move || if blocking() { "✕" } else { "✓" }}</span>
                    <span>{move || {
                        let format = format_label().unwrap_or_default();
                        match state.get().archive().summary.as_ref() {
                            Some(summary) if summary.blocking_hazards => format!("{format} · this file has problems that block publishing. Fix them and export it again."),
                            Some(_) if !warning_pages.get().is_empty() => format!("{format} · checked, with warnings"),
                            Some(_) => format!("{format} · checked, no problems found"),
                            None => format,
                        }
                    }}</span>
                </p>
                <Show when=move || loading.get()><p class="v2-create-help">"Checking the file's contents…"</p></Show>
                {move || error.get().map(|error| view! { <p class="v2-create-inline-error" role="alert">{error}</p> })}
                <Show when=has_details>
                    <details class="v2-hub-more" prop:open=blocking>
                        <summary>"Problem details"</summary>
                        <div class="v2-hub-more-body">
                            {move || hazard_pages.get().into_iter().map(|group| view! { <div class="v2-create-hazard-group"><strong>{format!("{} — showing {} of {}", group.label, group.page.items.len(), group.page.total)}</strong><ul>{group.page.items.iter().map(|detail| view! { <li>{hazard_copy(detail)}</li> }).collect_view()}</ul>{group.page.next_offset.is_some().then(|| view! { <p class="v2-create-help">{format!("Only the first {DETAIL_PAGE_SIZE} are listed. Fix these, then choose the file again to check the rest.")}</p> })}</div> }).collect_view()}
                            {move || warning_pages.get().into_iter().map(|group| view! { <div class="v2-create-warning-group"><strong>{format!("{} — showing {} of {}", group.label, group.page.items.len(), group.page.total)}</strong><ul>{group.page.items.iter().map(|detail| view! { <li>{warning_copy(detail)}</li> }).collect_view()}</ul></div> }).collect_view()}
                        </div>
                    </details>
                </Show>
            </section>
        </Show>
    }
}

#[component]
fn PathPickerShell(
    picker: RwSignal<Option<OpenPicker>>,
    search: RwSignal<String>,
    candidate_target: RwSignal<String>,
    offset: RwSignal<u64>,
    loading: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    file_page: RwSignal<Option<ArchivePage<SelectableArchiveFile>>>,
    directory_page: RwSignal<Option<ArchivePage<SelectableWorkingDirectory>>>,
    candidate_page: RwSignal<Option<ArchivePage<ArchiveCandidate>>>,
    choose_file: Callback<SelectableArchiveFile>,
    choose_directory: Callback<SelectableWorkingDirectory>,
    choose_candidate: Callback<ArchiveCandidate>,
    state: RwSignal<PublishState>,
) -> impl IntoView {
    let kind = move || picker.get().map(|picker| picker.kind);
    let page_total = move || match kind() {
        Some(PickerKind::WorkingDirectory) => directory_page.get().map(|page| page.total),
        Some(PickerKind::Executable) if picker.get().is_some_and(|picker| !picker.browse_all) => {
            candidate_page.get().map(|page| page.total)
        }
        Some(PickerKind::Executable) => file_page.get().map(|page| page.total),
        None => None,
    };
    let next_offset = move || match kind() {
        Some(PickerKind::WorkingDirectory) => {
            directory_page.get().and_then(|page| page.next_offset)
        }
        Some(PickerKind::Executable) if picker.get().is_some_and(|picker| !picker.browse_all) => {
            candidate_page.get().and_then(|page| page.next_offset)
        }
        Some(PickerKind::Executable) => file_page.get().and_then(|page| page.next_offset),
        None => None,
    };
    view! {
        <section class="v2-create-picker" aria-label="Files in your build">
            <p class="v2-create-help">{move || kind().map(source_property).unwrap_or_default()}</p>
            <label><span class="v2-create-field-label">"Search complete archive paths"</span><input class="v2-input" type="search" prop:value=move || search.get() on:input:target=move |event| { search.set(event.target().value()); offset.set(0); } placeholder="Type part of a path" /></label>
            <Show when=move || matches!(kind(), Some(PickerKind::Executable)) && picker.get().is_some_and(|picker| !picker.browse_all)>
                <label><span class="v2-create-field-label">"Candidate target"</span><select class="v2-input" on:change:target=move |event| { candidate_target.set(event.target().value()); offset.set(0); }>{move || state.get().launch_platforms().into_iter().map(|target| { let selected = target.clone(); let label = target.clone(); view! { <option value=target selected=move || candidate_target.get() == selected>{label}</option> } }).collect_view()}</select></label>
            </Show>
            <Show when=move || matches!(kind(), Some(PickerKind::Executable)) && picker.get().is_some_and(|picker| !picker.browse_all)><div class="v2-create-row-between"><p class="v2-create-help">"Ranked candidates are suggestions only; none is preselected."</p><button type="button" class="v2-create-media-link" on:click=move |_| { picker.update(|open| if let Some(open) = open { open.browse_all = true; }); offset.set(0); }>"Browse all files"</button></div></Show>
            <Show when=move || matches!(kind(), Some(PickerKind::WorkingDirectory))><button type="button" class="v2-create-picker-option v2-create-picker-root" on:click=move |_| if let Ok(directory) = WorkingDir::parse(".") { choose_directory.run(SelectableWorkingDirectory { directory }); }><span class="v2-create-mono-inline">"."</span><span>"Installation root (pinned)"</span></button></Show>
            {move || error.get().map(|error| view! { <p class="v2-create-inline-error" role="alert">{error}</p> })}
            <p class="v2-create-help" role="status" aria-live="polite" aria-atomic="true">
                {move || if loading.get() {
                    "Searching archive index…".to_string()
                } else {
                    page_total().map(|total| if total == 0 {
                        "No archive picker results.".to_string()
                    } else {
                        format!("{total} archive picker result(s) available.")
                    }).unwrap_or_default()
                }}
            </p>
            <div class="v2-create-picker-results">
                {move || candidate_page.get().filter(|_| matches!(kind(), Some(PickerKind::Executable)) && picker.get().is_some_and(|picker| !picker.browse_all)).map(|page| page.items.into_iter().map(|candidate| { let chosen = candidate.clone(); view! { <button type="button" class="v2-create-picker-option" on:click=move |_| choose_candidate.run(chosen.clone())><span class="v2-create-mono-inline">{candidate.path.as_str().to_string()}</span><span>{format!("{} · {}", candidate_confidence(candidate.confidence), candidate_reason(candidate.reason))}</span></button> } }).collect_view())}
                {move || file_page.get().filter(|_| matches!(kind(), Some(PickerKind::Executable)) && picker.get().is_some_and(|picker| picker.browse_all)).map(|page| page.items.into_iter().map(|file| { let chosen = file.clone(); view! { <button type="button" class="v2-create-picker-option" on:click=move |_| choose_file.run(chosen.clone())><span class="v2-create-mono-inline">{file.path.as_str().to_string()}</span><span>{format!("{} bytes", file.declared_size)}</span></button> } }).collect_view())}
                {move || directory_page.get().filter(|_| matches!(kind(), Some(PickerKind::WorkingDirectory))).map(|page| page.items.into_iter().filter(|directory| !directory.directory.is_root()).map(|directory| { let chosen = directory.clone(); view! { <button type="button" class="v2-create-picker-option" on:click=move |_| choose_directory.run(chosen.clone())><span class="v2-create-mono-inline">{directory.directory.as_str().to_string()}</span></button> } }).collect_view())}
            </div>
            <Show when=move || !loading.get() && page_total() == Some(0)><p class="v2-create-empty">{move || if matches!(kind(), Some(PickerKind::Executable)) && picker.get().is_some_and(|picker| !picker.browse_all) { "No suggested executables match. This is valid; change the search or browse all files." } else if search.get().is_empty() { "No matching entries. Change the search or inspect another archive." } else { "No archive paths match this search." }}</p></Show>
            <Show when=move || search.get().is_empty() && page_total().is_some_and(|total| total >= LARGE_BROWSE_TOTAL)><p class="v2-create-help">{move || format!("This index has {} entries; browsing is impractical. Search by path instead.", page_total().unwrap_or_default())}</p></Show>
            <div class="v2-create-row-between"><button type="button" class="v2-btn-secondary" disabled=move || offset.get() == 0 || loading.get() on:click=move |_| offset.update(|value| *value = value.saturating_sub(PAGE_SIZE as u64))>"Previous"</button><span class="v2-create-help">{move || page_total().map(|total| format!("Showing from {} of {total}", offset.get())).unwrap_or_default()}</span><button type="button" class="v2-btn-secondary" disabled=move || next_offset().is_none() || loading.get() on:click=move |_| if let Some(next) = next_offset() { offset.set(next); }>"Next"</button></div>
            <p class="v2-create-help">{move || state.get().archive().summary.clone().map(|summary| format!("Inspected archive: {}", summary.selection.safe_filename.as_str())).unwrap_or_default()}</p>
        </section>
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn launch_binding_errors_wait_for_a_current_archive() {
        let errors = vec![
            ProfileDraftError::InvalidId,
            ProfileDraftError::ExecutableNotConfirmed,
            ProfileDraftError::WorkingDirectoryNotConfirmed,
        ];
        assert_eq!(
            super::visible_profile_errors(errors.clone(), false),
            vec![ProfileDraftError::InvalidId]
        );
        assert_eq!(super::visible_profile_errors(errors.clone(), true), errors);
    }

    use super::*;
    use arcadestr_core::distribution::ProfileId;

    #[test]
    fn invalid_build_id_is_named_and_points_at_the_build_field() {
        // Regression: an uppercase build ID used to surface as "every launch
        // option needs a name and a program", pointing at the wrong field.
        let violation = AdpPublishValidationViolation::UnknownLaunchArtifact {
            profile_id: ProfileId::parse("play").expect("profile id"),
            artifact_id: "Linux".into(),
        };
        let (copy, target) = launch_violation_copy(&violation);
        assert!(copy.contains("build ID \"Linux\""), "{copy}");
        assert!(copy.contains("lowercase"), "{copy}");
        assert_eq!(target, "publish-launch-builds");
    }

    #[test]
    fn launch_violations_get_specific_copy_and_targets() {
        let profile_id = ProfileId::parse("play").expect("profile id");
        let missing_program = AdpPublishValidationViolation::MalformedLaunchProfile {
            profile_id: "play".into(),
            rejection: AuthoritativeProfileRejection::MissingRequiredElement,
        };
        let (copy, target) = launch_violation_copy(&missing_program);
        assert!(copy.contains("no program"), "{copy}");
        assert_eq!(target, "publish-launch-profiles");

        let (copy, target) =
            launch_violation_copy(&AdpPublishValidationViolation::MissingLaunchDefault);
        assert_eq!(copy, "Choose which launch option Play starts.");
        assert_eq!(target, "publish-launch-profiles");

        let (copy, target) = launch_violation_copy(&AdpPublishValidationViolation::MissingArtifact);
        assert!(copy.contains("Add a build"), "{copy}");
        assert_eq!(target, "publish-build-file");

        let (copy, _) =
            launch_violation_copy(&AdpPublishValidationViolation::DuplicateLaunchProfileId {
                profile_id,
            });
        assert!(
            copy.contains("Two launch options use the ID \"play\""),
            "{copy}"
        );
    }

    #[test]
    fn canonical_control_choices_are_exact() {
        assert_eq!(
            ["windows", "linux", "macos"].join(","),
            "windows,linux,macos"
        );
        assert_eq!(["x86_64", "aarch64"].join(","), "x86_64,aarch64");
        assert!(parse_platform_tag("windows-x86_64").is_some());
    }

    #[test]
    fn intentional_download_only_is_capability_copy_not_defect_copy() {
        let copy = download_only_capability_copy(&NoLaunchTierReason::DownloadOnly)
            .expect("intentional download-only copy");

        assert_eq!(
            copy,
            "Download only: this game currently has no Play button."
        );
        for defect_word in ["error", "defect", "broken", "missing"] {
            assert!(!copy.to_lowercase().contains(defect_word));
        }
        assert_eq!(
            download_only_capability_copy(&NoLaunchTierReason::MissingLaunchProfiles),
            None
        );
        assert_eq!(
            download_only_capability_copy(&NoLaunchTierReason::NoGameProfile),
            None
        );
    }

    #[test]
    fn source_copy_never_describes_text_entry() {
        for kind in [PickerKind::Executable, PickerKind::WorkingDirectory] {
            let copy = source_property(kind).to_lowercase();
            assert!(copy.contains("inside the build"), "{copy}");
            for text_entry in ["type", "enter", "paste"] {
                assert!(!copy.contains(text_entry), "{copy}");
            }
        }
        assert!(source_property(PickerKind::WorkingDirectory).contains("\".\""));
    }

    #[test]
    fn original_indices_are_preserved_in_copy() {
        assert_eq!(format_indices(&[2, 7]), "tag indices 2, 7");
        assert_eq!(format_indices(&[]), "listing-level (no individual tag)");
    }

    #[test]
    fn review_projection_uses_validated_canonical_launch_values() {
        let mut state = PublishState::new(
            "npub-test".into(),
            LaunchMode::Launchable(crate::publish_state::LaunchTierDraft::default()),
        );
        let build_row = state.active_build;
        state.apply_authoritative(
            vec![crate::publish_state::BuildDraft {
                row_id: build_row,
                artifact_id: "win".into(),
                targets: vec!["windows-x86_64".into()],
                existing: Some(crate::publish_state::ExistingArtifactDraft {
                    digest: "a".repeat(64),
                    format: PackageFormat::Zip,
                }),
            }],
            LaunchMode::Launchable(crate::publish_state::LaunchTierDraft::default()),
        );
        let build_row = state.active_build;
        let LaunchMode::Launchable(tier) = &mut state.launch else {
            panic!("launchable");
        };
        let row = tier.add_profile(build_row);
        let profile = tier
            .profiles
            .iter_mut()
            .find(|profile| profile.row_id == row)
            .expect("added profile must exist");
        profile.profile_id = "default".into();
        profile.display_name = "Play".into();
        profile.executable.authoritative_value = Some(
            arcadestr_core::distribution::RelativePath::parse("bin/Game.exe")
                .expect("test executable must be valid"),
        );
        profile.working_dir.authoritative_value =
            Some(WorkingDir::parse("bin").expect("test working directory must be valid"));
        profile.arguments = vec!["--renderer".into(), "vulkan".into()];
        assert!(tier.set_publisher_default_profile(row, true));

        let projection =
            validated_review_projection(&state, true, vec!["Filename extension mismatch".into()])
                .expect("complete launch tier must project");
        let intent = projection.launch_tier.expect("launchable tier expected");
        assert_eq!(intent.launch_profiles[0].profile.id.as_str(), "default");
        assert_eq!(intent.launch_profiles[0].artifact_id.as_str(), "win");
        assert_eq!(intent.publisher_defaults[0].profile_id.as_str(), "default");
        assert_eq!(
            intent.publisher_defaults[0].targets,
            vec![
                arcadestr_core::distribution::parse_platform_tag("windows-x86_64").expect("target")
            ]
        );
        assert_eq!(
            intent.launch_profiles[0].profile.executable.as_str(),
            "bin/Game.exe"
        );
        assert_eq!(
            intent.launch_profiles[0].profile.arguments,
            vec!["--renderer".to_string(), "vulkan".to_string()]
        );
        assert_eq!(projection.builds.len(), 1);
        assert_eq!(projection.builds[0].format, Some(PackageFormat::Zip));
        assert_eq!(
            projection.warnings,
            vec!["Filename extension mismatch".to_string()]
        );
        assert!(matches!(
            projection.builds[0].artifact,
            ReviewArtifact::Existing { .. }
        ));
    }

    #[test]
    fn launch_default_defects_use_existing_review_targets() {
        let dangling = AuthoritativeAdpEditDefect::DanglingLaunchDefault {
            event_tag_index: 7,
            profile_id: arcadestr_core::distribution::ProfileId::parse("missing")
                .expect("profile id"),
        };
        let malformed = AuthoritativeAdpEditDefect::MalformedLaunchDefault {
            event_tag_index: 8,
            raw_profile_id: Some("Bad".to_string()),
        };

        let (dangling_copy, dangling_target) = defect_copy(&dangling);
        let (malformed_copy, malformed_target) = defect_copy(&malformed);
        assert!(dangling_copy.contains("Automatic Play profile"));
        assert!(malformed_copy.contains("Automatic Play profile"));
        assert_eq!(dangling_target, "publish-launch-profiles");
        assert_eq!(malformed_target, "publish-launch-profiles");
    }
}
