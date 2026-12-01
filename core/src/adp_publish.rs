//! Pure ADP publish event builders, final-tag validation, and authoritative decoding.

use std::collections::HashSet;

use nostr::{EventBuilder, Kind, Tag, TagKind};
use thiserror::Error;

pub use crate::adp_publish_contract::{
    AdpLaunchTierIntent as AdpLaunchTierInput, PublisherLaunchDefault, PublisherLaunchProfile,
};
use crate::adp_publish_contract::{
    AdpPublishValidationViolation, ArgumentRejection, AuthoritativeAdpEditDefect,
    AuthoritativeAdpEditMetadata, AuthoritativeAdpEditMetadataPresent, AuthoritativeAdpEditTag,
    AuthoritativeArtifact, AuthoritativeArtifactRejection, AuthoritativeProfileRejection,
    DisplayNameRejection, PathRejection, ProfileIdRejection, PublishAdpListingError,
};
use crate::authorization::{
    AuthorizationTerms, CAPABILITY_ISSUE_GRANT, CAPABILITY_ISSUE_RECEIPT, CAPABILITY_UPLOAD_BUILD,
    FULFILLMENT_AUTHORIZATION_KIND,
};
use crate::distribution::{
    canonical_target, package_format_token, parse_artifact_tag, parse_launch_tag,
    parse_platform_tag, ArtifactId, LaunchType, PackageFormat, PlatformTarget, ProfileId,
};
use crate::marketplace::AcquisitionPolicy;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FulfillmentAuthorizationInput {
    pub root_event_id: String,
    pub fulfillment_pubkey: String,
    pub relay_hint: Option<String>,
}

/// One artifact declared by a listing: a build slot, its digest, format, and targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdpArtifactInput {
    pub id: ArtifactId,
    pub digest: String,
    pub format: PackageFormat,
    pub targets: Vec<PlatformTarget>,
}

/// Input required to construct an ADP NIP-99 listing event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdpListingInput {
    pub d_tag: String,
    pub title: String,
    pub description: String,
    pub price_sats: u64,
    pub lud16: Option<String>,
    pub tags: Vec<String>,
    pub images: Vec<String>,
    pub servers: Vec<String>,
    /// Downloadable artifacts. Their targets define the listing's `platform` tags.
    pub artifacts: Vec<AdpArtifactInput>,
    pub version: Option<String>,
    pub fulfillment_authorizations: Vec<FulfillmentAuthorizationInput>,
    pub acquisition: AcquisitionPolicy,
    /// Informational platforms for a buy-only listing. With artifacts, this must
    /// be empty or equal to the artifact target set.
    pub platforms: Vec<String>,
    pub campaigns: Vec<(String, Option<String>)>,
    pub nip94_event_id: Option<String>,
    pub preserved_tags: Vec<Vec<String>>,
}

/// Optional typed launch metadata layered over a listing input.
#[derive(Debug, Clone, Copy)]
pub struct AdpListingPublishInput<'a> {
    pub listing: &'a AdpListingInput,
    pub launch_tier: Option<&'a AdpLaunchTierInput>,
}

impl<'a> From<&'a AdpListingInput> for AdpListingPublishInput<'a> {
    fn from(listing: &'a AdpListingInput) -> Self {
        Self {
            listing,
            launch_tier: None,
        }
    }
}

/// Tag names whose values the publish form manages and re-emits on every revision.
pub const ARTIFACT_LAUNCH_TAG_NAMES: [&str; 4] =
    ["artifact", "platform", "launch", "launch_default"];

// ---------------------------------------------------------------------------
// Authoritative decoding
// ---------------------------------------------------------------------------

fn push_index<K: PartialEq>(entries: &mut Vec<(K, Vec<usize>)>, key: K, index: usize) {
    if let Some((_, indices)) = entries.iter_mut().find(|(existing, _)| existing == &key) {
        indices.push(index);
    } else {
        entries.push((key, vec![index]));
    }
}

/// Decodes authoritative artifact and launch metadata from a signed event's tags.
///
/// The decoder is evidentiary: it retains every relevant raw tag in signed order
/// and reports defects without normalization, repair, deduplication, or failure.
/// A listing with no `artifact`, `launch`, or `launch_default` tag is `Absent`.
pub fn decode_authoritative_launch_tier(event: &nostr::Event) -> AuthoritativeAdpEditMetadata {
    let claims = event.tags.iter().any(|tag| {
        tag.as_slice()
            .first()
            .is_some_and(|name| name == "artifact" || name == "launch" || name == "launch_default")
    });
    if !claims {
        return AuthoritativeAdpEditMetadata::Absent;
    }

    let mut tags = Vec::new();
    let mut defects = Vec::new();
    let mut declared_targets = Vec::<PlatformTarget>::new();
    let mut artifact_id_indices = Vec::<(ArtifactId, Vec<usize>)>::new();
    let mut digest_indices = Vec::<(String, Vec<usize>)>::new();
    let mut artifact_target_indices = Vec::<(PlatformTarget, Vec<usize>)>::new();
    let mut valid_artifacts = Vec::<(usize, AuthoritativeArtifact)>::new();
    let mut profile_id_indices = Vec::<(ProfileId, Vec<usize>)>::new();
    let mut valid_profiles = Vec::<(crate::distribution::LaunchProfile, Option<ArtifactId>)>::new();
    let mut launch_defaults = Vec::<(usize, Option<ProfileId>, Vec<PlatformTarget>)>::new();
    let mut saw_platform = false;
    let mut saw_launch = false;

    for (event_tag_index, tag) in event.tags.iter().enumerate() {
        let raw = tag.as_slice();
        match raw.first().map(String::as_str) {
            Some("artifact") => {
                let parsed = parse_artifact_tag(raw);
                if let Some(id) = parsed.valid_artifact_id.clone() {
                    push_index(&mut artifact_id_indices, id, event_tag_index);
                }
                let (artifact, rejection) = match parsed.artifact {
                    Ok(artifact) => {
                        if artifact.format.is_none() {
                            defects.push(AuthoritativeAdpEditDefect::UnsupportedArtifactFormat {
                                event_tag_index,
                                raw_format: artifact.raw_format.clone(),
                            });
                        }
                        for raw_target in &artifact.raw_targets {
                            push_target_defects(
                                &mut defects,
                                event_tag_index,
                                raw_target,
                                TargetDefectKind::Artifact,
                            );
                        }
                        push_index(
                            &mut digest_indices,
                            artifact.digest.as_str().to_owned(),
                            event_tag_index,
                        );
                        for target in &artifact.targets {
                            push_index(
                                &mut artifact_target_indices,
                                target.clone(),
                                event_tag_index,
                            );
                        }
                        let decoded = AuthoritativeArtifact {
                            id: artifact.id,
                            digest: artifact.digest.as_str().to_owned(),
                            raw_format: artifact.raw_format,
                            format: artifact.format,
                            raw_targets: artifact.raw_targets,
                            targets: artifact.targets,
                        };
                        valid_artifacts.push((event_tag_index, decoded.clone()));
                        (Some(decoded), None)
                    }
                    Err(reason) => {
                        let rejection = AuthoritativeArtifactRejection::from(reason);
                        defects.push(AuthoritativeAdpEditDefect::MalformedArtifact {
                            event_tag_index,
                            rejection: rejection.clone(),
                        });
                        (None, Some(rejection))
                    }
                };
                tags.push(AuthoritativeAdpEditTag::Artifact {
                    event_tag_index,
                    raw: raw.to_vec(),
                    raw_artifact_id: parsed.raw_artifact_id,
                    valid_artifact_id: parsed.valid_artifact_id,
                    artifact,
                    rejection,
                });
            }
            Some("platform") => {
                saw_platform = true;
                let raw_platform = raw.get(1).cloned();
                let target = raw_platform.as_deref().and_then(parse_platform_tag);
                if raw.len() != 2 {
                    defects.push(AuthoritativeAdpEditDefect::MalformedPlatform { event_tag_index });
                }
                match (&raw_platform, &target) {
                    (Some(raw_platform), Some(target)) => {
                        let canonical = canonical_target(target);
                        if raw_platform != &canonical {
                            defects.push(AuthoritativeAdpEditDefect::NonCanonicalPlatform {
                                event_tag_index,
                                raw_platform: raw_platform.clone(),
                                canonical,
                            });
                        }
                        if !declared_targets.contains(target) {
                            declared_targets.push(target.clone());
                        }
                    }
                    _ => defects.push(AuthoritativeAdpEditDefect::InvalidPlatform {
                        event_tag_index,
                        raw_platform: raw_platform.clone(),
                    }),
                }
                tags.push(AuthoritativeAdpEditTag::Platform {
                    event_tag_index,
                    raw: raw.to_vec(),
                    raw_platform,
                    target,
                });
            }
            Some("launch") => {
                saw_launch = true;
                let parsed = parse_launch_tag(raw);
                if let Some(profile_id) = parsed.valid_profile_id.clone() {
                    push_index(&mut profile_id_indices, profile_id, event_tag_index);
                }
                if let Some(raw_launch_type) = raw.get(5).filter(|value| {
                    !matches!(
                        value.as_str(),
                        "game" | "config" | "server" | "editor" | "tool"
                    )
                }) {
                    defects.push(AuthoritativeAdpEditDefect::UnknownLaunchType {
                        event_tag_index,
                        raw_launch_type: raw_launch_type.clone(),
                    });
                }
                let (profile, rejection) = match parsed.profile {
                    Ok(profile) => {
                        valid_profiles.push((profile.clone(), parsed.valid_artifact_id.clone()));
                        (Some(profile), None)
                    }
                    Err(reason) => {
                        let rejection = AuthoritativeProfileRejection::from(reason);
                        defects.push(AuthoritativeAdpEditDefect::MalformedLaunch {
                            event_tag_index,
                            rejection: rejection.clone(),
                        });
                        (None, Some(rejection))
                    }
                };
                tags.push(AuthoritativeAdpEditTag::Launch {
                    event_tag_index,
                    raw: raw.to_vec(),
                    raw_profile_id: parsed.raw_profile_id,
                    valid_profile_id: parsed.valid_profile_id,
                    raw_artifact_id: parsed.raw_artifact_id,
                    valid_artifact_id: parsed.valid_artifact_id,
                    profile,
                    rejection,
                });
            }
            Some("launch_default") => {
                let raw_profile_id = raw.get(1).cloned();
                let valid_profile_id = raw_profile_id
                    .as_deref()
                    .and_then(|value| ProfileId::parse(value).ok());
                if raw.len() < 3 || valid_profile_id.is_none() {
                    defects.push(AuthoritativeAdpEditDefect::MalformedLaunchDefault {
                        event_tag_index,
                        raw_profile_id: raw_profile_id.clone(),
                    });
                }
                let raw_targets = raw.iter().skip(2).cloned().collect::<Vec<_>>();
                let mut targets = Vec::new();
                for raw_target in &raw_targets {
                    if let Some(target) = push_target_defects(
                        &mut defects,
                        event_tag_index,
                        raw_target,
                        TargetDefectKind::LaunchDefault,
                    ) {
                        targets.push(target);
                    }
                }
                launch_defaults.push((event_tag_index, valid_profile_id.clone(), targets.clone()));
                tags.push(AuthoritativeAdpEditTag::LaunchDefault {
                    event_tag_index,
                    raw: raw.to_vec(),
                    raw_profile_id,
                    valid_profile_id,
                    raw_targets,
                    targets,
                });
            }
            _ => {}
        }
    }

    // Artifact-set defects.
    if valid_artifacts.is_empty() {
        defects.push(AuthoritativeAdpEditDefect::MissingArtifact);
    }
    for (artifact_id, event_tag_indices) in &artifact_id_indices {
        if event_tag_indices.len() > 1 {
            defects.push(AuthoritativeAdpEditDefect::DuplicateArtifactId {
                artifact_id: artifact_id.clone(),
                event_tag_indices: event_tag_indices.clone(),
            });
        }
    }
    for (digest, event_tag_indices) in digest_indices {
        if event_tag_indices.len() > 1 {
            defects.push(AuthoritativeAdpEditDefect::DuplicateArtifactDigest {
                digest,
                event_tag_indices,
            });
        }
    }
    if !saw_platform {
        defects.push(AuthoritativeAdpEditDefect::MissingPlatform);
    }
    for (target, event_tag_indices) in &artifact_target_indices {
        if event_tag_indices.len() > 1 {
            defects.push(AuthoritativeAdpEditDefect::OverlappingArtifactTarget {
                target: target.clone(),
                event_tag_indices: event_tag_indices.clone(),
            });
        }
        if !declared_targets.contains(target) {
            defects.push(AuthoritativeAdpEditDefect::UndeclaredArtifactTarget {
                event_tag_index: event_tag_indices[0],
                target: target.clone(),
            });
        }
    }
    for target in &declared_targets {
        if !artifact_target_indices
            .iter()
            .any(|(claimed, _)| claimed == target)
        {
            defects.push(AuthoritativeAdpEditDefect::UncoveredPlatformTarget {
                target: target.clone(),
            });
        }
    }

    // Launch defects.
    for (profile_id, event_tag_indices) in profile_id_indices {
        if event_tag_indices.len() > 1 {
            defects.push(AuthoritativeAdpEditDefect::DuplicateProfileId {
                profile_id,
                event_tag_indices,
            });
        }
    }
    let artifact_targets = |id: &ArtifactId| {
        valid_artifacts
            .iter()
            .find(|(_, artifact)| &artifact.id == id)
            .map(|(_, artifact)| artifact.targets.clone())
    };
    for tag in &tags {
        if let AuthoritativeAdpEditTag::Launch {
            event_tag_index,
            raw_artifact_id: Some(raw_artifact_id),
            profile: Some(_),
            valid_artifact_id: Some(artifact_id),
            ..
        } = tag
        {
            if artifact_targets(artifact_id).is_none() {
                defects.push(AuthoritativeAdpEditDefect::UnknownLaunchArtifact {
                    event_tag_index: *event_tag_index,
                    artifact_id: raw_artifact_id.clone(),
                });
            }
        }
    }
    if saw_launch {
        for (_, artifact) in &valid_artifacts {
            let has_game = valid_profiles.iter().any(|(profile, artifact_id)| {
                artifact_id.as_ref() == Some(&artifact.id)
                    && profile.launch_type == LaunchType::Game
            });
            if !has_game {
                defects.push(AuthoritativeAdpEditDefect::ArtifactWithoutGameProfile {
                    artifact_id: artifact.id.clone(),
                });
            }
        }
    }

    // Publisher-default defects and recovered mappings.
    let mut profile_claims = Vec::<(ProfileId, Vec<usize>)>::new();
    let mut target_claims = Vec::<(PlatformTarget, Vec<usize>)>::new();
    let mut publisher_defaults = Vec::new();
    for (event_tag_index, profile_id, targets) in &launch_defaults {
        let Some(profile_id) = profile_id else {
            continue;
        };
        push_index(&mut profile_claims, profile_id.clone(), *event_tag_index);
        let profile = valid_profiles
            .iter()
            .find(|(profile, _)| &profile.id == profile_id);
        let valid_game = match profile {
            None => {
                defects.push(AuthoritativeAdpEditDefect::DanglingLaunchDefault {
                    event_tag_index: *event_tag_index,
                    profile_id: profile_id.clone(),
                });
                false
            }
            Some((profile, _)) if profile.launch_type != LaunchType::Game => {
                defects.push(AuthoritativeAdpEditDefect::NonGameLaunchDefault {
                    event_tag_index: *event_tag_index,
                    profile_id: profile_id.clone(),
                });
                false
            }
            Some(_) => true,
        };
        let profile_artifact_targets = profile
            .and_then(|(_, artifact_id)| artifact_id.as_ref())
            .and_then(artifact_targets)
            .unwrap_or_default();

        let mut retained_targets = Vec::new();
        for target in targets {
            if !declared_targets.contains(target) {
                defects.push(AuthoritativeAdpEditDefect::UndeclaredLaunchDefaultTarget {
                    event_tag_index: *event_tag_index,
                    target: target.clone(),
                });
                continue;
            }
            push_index(&mut target_claims, target.clone(), *event_tag_index);
            if profile.is_some() && !profile_artifact_targets.contains(target) {
                defects.push(AuthoritativeAdpEditDefect::LaunchDefaultOutsideArtifact {
                    event_tag_index: *event_tag_index,
                    profile_id: profile_id.clone(),
                    target: target.clone(),
                });
                continue;
            }
            if !retained_targets.contains(target) {
                retained_targets.push(target.clone());
            }
        }
        if valid_game && !retained_targets.is_empty() {
            publisher_defaults.push(PublisherLaunchDefault {
                profile_id: profile_id.clone(),
                targets: retained_targets,
            });
        }
    }
    for (profile_id, event_tag_indices) in profile_claims {
        if event_tag_indices.len() > 1 {
            defects.push(AuthoritativeAdpEditDefect::DuplicateLaunchDefaultProfile {
                profile_id,
                event_tag_indices,
            });
        }
    }
    for (target, event_tag_indices) in &target_claims {
        if event_tag_indices.len() > 1 {
            defects.push(AuthoritativeAdpEditDefect::OverlappingLaunchDefaultTarget {
                target: target.clone(),
                event_tag_indices: event_tag_indices.clone(),
            });
        }
    }
    if !launch_defaults.is_empty() {
        for target in &declared_targets {
            if !target_claims.iter().any(|(claimed, _)| claimed == target) {
                defects.push(AuthoritativeAdpEditDefect::UncoveredLaunchDefaultTarget {
                    target: target.clone(),
                });
            }
        }
    }

    AuthoritativeAdpEditMetadata::Present(AuthoritativeAdpEditMetadataPresent {
        tags,
        defects,
        publisher_defaults,
    })
}

#[derive(Clone, Copy)]
enum TargetDefectKind {
    Artifact,
    LaunchDefault,
}

/// Reports invalid or non-canonical target spellings and returns the parsed target.
fn push_target_defects(
    defects: &mut Vec<AuthoritativeAdpEditDefect>,
    event_tag_index: usize,
    raw_target: &str,
    kind: TargetDefectKind,
) -> Option<PlatformTarget> {
    let Some(target) = parse_platform_tag(raw_target) else {
        defects.push(match kind {
            TargetDefectKind::Artifact => AuthoritativeAdpEditDefect::InvalidArtifactTarget {
                event_tag_index,
                raw_target: raw_target.to_owned(),
            },
            TargetDefectKind::LaunchDefault => {
                AuthoritativeAdpEditDefect::InvalidLaunchDefaultTarget {
                    event_tag_index,
                    raw_target: raw_target.to_owned(),
                }
            }
        });
        return None;
    };
    let canonical = canonical_target(&target);
    if raw_target != canonical {
        defects.push(match kind {
            TargetDefectKind::Artifact => AuthoritativeAdpEditDefect::NonCanonicalArtifactTarget {
                event_tag_index,
                raw_target: raw_target.to_owned(),
                canonical,
            },
            TargetDefectKind::LaunchDefault => {
                AuthoritativeAdpEditDefect::NonCanonicalLaunchDefaultTarget {
                    event_tag_index,
                    raw_target: raw_target.to_owned(),
                    canonical,
                }
            }
        });
    }
    Some(target)
}

impl From<crate::distribution::ArtifactRejection> for AuthoritativeArtifactRejection {
    fn from(rejection: crate::distribution::ArtifactRejection) -> Self {
        match rejection {
            crate::distribution::ArtifactRejection::MissingRequiredElement => {
                Self::MissingRequiredElement
            }
            crate::distribution::ArtifactRejection::ArtifactId(reason) => {
                Self::ArtifactId(reason.into())
            }
            crate::distribution::ArtifactRejection::Digest(_) => Self::Digest,
        }
    }
}

impl From<crate::distribution::ProfileRejection> for AuthoritativeProfileRejection {
    fn from(rejection: crate::distribution::ProfileRejection) -> Self {
        match rejection {
            crate::distribution::ProfileRejection::MissingRequiredElement => {
                Self::MissingRequiredElement
            }
            crate::distribution::ProfileRejection::ProfileId(reason) => {
                Self::ProfileId(reason.into())
            }
            crate::distribution::ProfileRejection::Executable(reason) => {
                Self::Executable(reason.into())
            }
            crate::distribution::ProfileRejection::WorkingDir(reason) => {
                Self::WorkingDir(reason.into())
            }
            crate::distribution::ProfileRejection::Arguments(reason) => {
                Self::Arguments(reason.into())
            }
            crate::distribution::ProfileRejection::DisplayName(reason) => {
                Self::DisplayName(reason.into())
            }
            crate::distribution::ProfileRejection::ArtifactId(reason) => {
                Self::ArtifactId(reason.into())
            }
            crate::distribution::ProfileRejection::UnknownArtifact { artifact_id } => {
                Self::UnknownArtifact { artifact_id }
            }
        }
    }
}

impl From<crate::distribution::ProfileIdError> for ProfileIdRejection {
    fn from(reason: crate::distribution::ProfileIdError) -> Self {
        match reason {
            crate::distribution::ProfileIdError::InvalidGrammar => Self::InvalidGrammar,
        }
    }
}

impl From<crate::distribution::PathError> for PathRejection {
    fn from(reason: crate::distribution::PathError) -> Self {
        match reason {
            crate::distribution::PathError::Rule1Absolute => Self::Rule1Absolute,
            crate::distribution::PathError::Rule2ParentSegment => Self::Rule2ParentSegment,
            crate::distribution::PathError::Rule3Backslash => Self::Rule3Backslash,
            crate::distribution::PathError::Rule4ColonOrPrefix => Self::Rule4ColonOrPrefix,
            crate::distribution::PathError::Rule5ControlCharacter => Self::Rule5ControlCharacter,
            crate::distribution::PathError::Rule6EmptyOrDotSegment => Self::Rule6EmptyOrDotSegment,
            crate::distribution::PathError::Rule7TrailingSpaceOrPeriod => {
                Self::Rule7TrailingSpaceOrPeriod
            }
            crate::distribution::PathError::Rule8ReservedDeviceName => {
                Self::Rule8ReservedDeviceName
            }
            crate::distribution::PathError::Rule9LengthExceeded => Self::Rule9LengthExceeded,
        }
    }
}

impl From<crate::distribution::ArgumentError> for ArgumentRejection {
    fn from(reason: crate::distribution::ArgumentError) -> Self {
        match reason {
            crate::distribution::ArgumentError::InvalidJsonShape => Self::InvalidJsonShape,
            crate::distribution::ArgumentError::TooMany => Self::TooMany,
            crate::distribution::ArgumentError::ElementTooLong => Self::ElementTooLong,
            crate::distribution::ArgumentError::ContainsNul => Self::ContainsNul,
        }
    }
}

impl From<crate::distribution::DisplayNameError> for DisplayNameRejection {
    fn from(reason: crate::distribution::DisplayNameError) -> Self {
        match reason {
            crate::distribution::DisplayNameError::InvalidLength => Self::InvalidLength,
            crate::distribution::DisplayNameError::ControlCharacter => Self::ControlCharacter,
        }
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors returned while building or validating ADP publish events.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AdpPublishError {
    #[error("priced ADP listing requires lud16 tag")]
    MissingLud16,
    #[error("fulfillment tier is incomplete; missing: {missing}")]
    IncompleteFulfillmentTier { missing: String },
    #[error("malformed ADP server URL: {url}")]
    MalformedServerUrl { url: String },
    #[error("timed access end must be after its start")]
    InvalidTimedAccess,
    #[error("malformed preserved listing tag")]
    MalformedPreservedTag,
    #[error("malformed image URL: {url}")]
    MalformedImageUrl { url: String },
    #[error("malformed or duplicate platform tag: {platform}")]
    InvalidPlatform { platform: String },
    #[error("unsupported platform operating system: {os}")]
    UnsupportedPlatformOs { os: String },
    #[error("unsupported platform architecture: {arch}")]
    UnsupportedPlatformArch { arch: String },
    #[error("invalid display name for launch profile {profile_id}: {source}")]
    InvalidLaunchDisplayName {
        profile_id: String,
        source: crate::distribution::DisplayNameError,
    },
    #[error("invalid arguments for launch profile {profile_id}: {source}")]
    InvalidLaunchArguments {
        profile_id: String,
        source: crate::distribution::ArgumentError,
    },
    #[error("could not serialize arguments for launch profile {profile_id}")]
    LaunchArgumentsSerialization { profile_id: String },
    #[error("listing declares no artifact")]
    MissingArtifact,
    #[error("malformed artifact {artifact_id}: {rejection}")]
    MalformedArtifact {
        artifact_id: String,
        rejection: crate::distribution::ArtifactRejection,
    },
    #[error("unsupported package format {format} for artifact {artifact_id}")]
    UnsupportedArtifactFormat { artifact_id: String, format: String },
    #[error("duplicate artifact ID: {artifact_id:?}")]
    DuplicateArtifactId { artifact_id: ArtifactId },
    #[error("two artifacts declare the same digest: {digest}")]
    DuplicateArtifactDigest { digest: String },
    #[error("artifact {artifact_id:?} declares no target")]
    EmptyArtifactTargets { artifact_id: ArtifactId },
    #[error("invalid target {target} for artifact {artifact_id}")]
    InvalidArtifactTarget { artifact_id: String, target: String },
    #[error("noncanonical target {target} for artifact {artifact_id}; expected {canonical}")]
    NonCanonicalArtifactTarget {
        artifact_id: String,
        target: String,
        canonical: String,
    },
    #[error("target is claimed by more than one artifact: {target:?}")]
    OverlappingArtifactTarget { target: PlatformTarget },
    #[error("artifact target is not declared by a platform tag: {target:?}")]
    UndeclaredArtifactTarget { target: PlatformTarget },
    #[error("platform target has no artifact: {target:?}")]
    UncoveredPlatformTarget { target: PlatformTarget },
    #[error("launch profile {profile_id} has {actual} elements; expected 8")]
    InvalidLaunchTagLength { profile_id: String, actual: usize },
    #[error("malformed launch profile {profile_id}: {rejection}")]
    MalformedLaunchProfile {
        profile_id: String,
        rejection: crate::distribution::ProfileRejection,
    },
    #[error("unsupported launch type for profile {profile_id}: {launch_type}")]
    UnsupportedLaunchType {
        profile_id: String,
        launch_type: String,
    },
    #[error("duplicate launch profile ID")]
    DuplicateLaunchProfileId { profile_id: ProfileId },
    #[error("launch profile {profile_id:?} references unknown artifact {artifact_id}")]
    UnknownLaunchArtifact {
        profile_id: ProfileId,
        artifact_id: String,
    },
    #[error("artifact {artifact_id:?} has no game launch profile")]
    ArtifactWithoutGameProfile { artifact_id: ArtifactId },
    #[error("invalid platform tag: {platform}")]
    InvalidLaunchPlatform { platform: String },
    #[error("noncanonical platform tag {platform}; expected {canonical}")]
    NonCanonicalLaunchPlatform { platform: String, canonical: String },
    #[error("listing with artifacts requires at least one platform tag")]
    MissingLaunchPlatform,
    #[error("launch tier requires at least one valid game launch profile")]
    MissingGameLaunchProfile,
    #[error("launch tier requires at least one launch_default tag")]
    MissingLaunchDefault,
    #[error("launch_default for profile {profile_id:?} has no targets")]
    EmptyLaunchDefaultTargets { profile_id: ProfileId },
    #[error("malformed launch_default tag")]
    MalformedLaunchDefault,
    #[error("launch_default profile appears more than once: {profile_id:?}")]
    DuplicateLaunchDefaultProfile { profile_id: ProfileId },
    #[error("invalid launch_default target: {target}")]
    InvalidLaunchDefaultTarget { target: String },
    #[error("noncanonical launch_default target {target}; expected {canonical}")]
    NonCanonicalLaunchDefaultTarget { target: String, canonical: String },
    #[error("launch_default target is not declared by the listing: {target:?}")]
    UndeclaredLaunchDefaultTarget { target: PlatformTarget },
    #[error("launch_default target is claimed more than once: {target:?}")]
    OverlappingLaunchDefaultTarget { target: PlatformTarget },
    #[error("launch_default target is uncovered: {target:?}")]
    UncoveredLaunchDefaultTarget { target: PlatformTarget },
    #[error("launch_default profile {profile_id:?} does not run on {target:?}")]
    LaunchDefaultOutsideArtifact {
        profile_id: ProfileId,
        target: PlatformTarget,
    },
    #[error("launch_default references missing profile {profile_id:?}")]
    DanglingLaunchDefault { profile_id: ProfileId },
    #[error("launch_default references non-game profile {profile_id:?}")]
    NonGameLaunchDefault { profile_id: ProfileId },
    #[error("malformed campaign pointer")]
    InvalidCampaignPointer,
    #[error("malformed NIP-94 event ID")]
    InvalidNip94EventId,
    #[error("malformed fulfillment authorization reference")]
    InvalidFulfillmentAuthorization,
}

impl From<AdpPublishError> for PublishAdpListingError {
    fn from(error: AdpPublishError) -> Self {
        use AdpPublishValidationViolation as V;
        let message = error.to_string();
        let violation = match error {
            AdpPublishError::MissingLud16 => V::MissingLud16,
            AdpPublishError::IncompleteFulfillmentTier { missing } => {
                V::IncompleteFulfillmentTier { missing }
            }
            AdpPublishError::MalformedServerUrl { url } => V::MalformedServerUrl { url },
            AdpPublishError::InvalidTimedAccess => V::InvalidTimedAccess,
            AdpPublishError::MalformedPreservedTag => V::MalformedPreservedTag,
            AdpPublishError::MalformedImageUrl { url } => V::MalformedImageUrl { url },
            AdpPublishError::InvalidPlatform { platform } => V::InvalidPlatform { platform },
            AdpPublishError::UnsupportedPlatformOs { os } => V::UnsupportedPlatformOs { os },
            AdpPublishError::UnsupportedPlatformArch { arch } => {
                V::UnsupportedPlatformArch { arch }
            }
            AdpPublishError::InvalidLaunchDisplayName { profile_id, source } => {
                V::InvalidLaunchDisplayName {
                    profile_id,
                    reason: source.into(),
                }
            }
            AdpPublishError::InvalidLaunchArguments { profile_id, source } => {
                V::InvalidLaunchArguments {
                    profile_id,
                    reason: source.into(),
                }
            }
            AdpPublishError::LaunchArgumentsSerialization { profile_id } => {
                V::LaunchArgumentsSerialization { profile_id }
            }
            AdpPublishError::MissingArtifact => V::MissingArtifact,
            AdpPublishError::MalformedArtifact {
                artifact_id,
                rejection,
            } => V::MalformedArtifact {
                artifact_id,
                rejection: rejection.into(),
            },
            AdpPublishError::UnsupportedArtifactFormat {
                artifact_id,
                format,
            } => V::UnsupportedArtifactFormat {
                artifact_id,
                format,
            },
            AdpPublishError::DuplicateArtifactId { artifact_id } => {
                V::DuplicateArtifactId { artifact_id }
            }
            AdpPublishError::DuplicateArtifactDigest { digest } => {
                V::DuplicateArtifactDigest { digest }
            }
            AdpPublishError::EmptyArtifactTargets { artifact_id } => {
                V::EmptyArtifactTargets { artifact_id }
            }
            AdpPublishError::InvalidArtifactTarget {
                artifact_id,
                target,
            } => V::InvalidArtifactTarget {
                artifact_id,
                target,
            },
            AdpPublishError::NonCanonicalArtifactTarget {
                artifact_id,
                target,
                canonical,
            } => V::NonCanonicalArtifactTarget {
                artifact_id,
                target,
                canonical,
            },
            AdpPublishError::OverlappingArtifactTarget { target } => {
                V::OverlappingArtifactTarget { target }
            }
            AdpPublishError::UndeclaredArtifactTarget { target } => {
                V::UndeclaredArtifactTarget { target }
            }
            AdpPublishError::UncoveredPlatformTarget { target } => {
                V::UncoveredPlatformTarget { target }
            }
            AdpPublishError::InvalidLaunchTagLength { profile_id, actual } => {
                V::InvalidLaunchTagLength { profile_id, actual }
            }
            AdpPublishError::MalformedLaunchProfile {
                profile_id,
                rejection,
            } => V::MalformedLaunchProfile {
                profile_id,
                rejection: rejection.into(),
            },
            AdpPublishError::UnsupportedLaunchType {
                profile_id,
                launch_type,
            } => V::UnsupportedLaunchType {
                profile_id,
                launch_type,
            },
            AdpPublishError::DuplicateLaunchProfileId { profile_id } => {
                V::DuplicateLaunchProfileId { profile_id }
            }
            AdpPublishError::UnknownLaunchArtifact {
                profile_id,
                artifact_id,
            } => V::UnknownLaunchArtifact {
                profile_id,
                artifact_id,
            },
            AdpPublishError::ArtifactWithoutGameProfile { artifact_id } => {
                V::ArtifactWithoutGameProfile { artifact_id }
            }
            AdpPublishError::InvalidLaunchPlatform { platform } => {
                V::InvalidLaunchPlatform { platform }
            }
            AdpPublishError::NonCanonicalLaunchPlatform {
                platform,
                canonical,
            } => V::NonCanonicalLaunchPlatform {
                platform,
                canonical,
            },
            AdpPublishError::MissingLaunchPlatform => V::MissingLaunchPlatform,
            AdpPublishError::MissingGameLaunchProfile => V::MissingGameLaunchProfile,
            AdpPublishError::MissingLaunchDefault => V::MissingLaunchDefault,
            AdpPublishError::EmptyLaunchDefaultTargets { profile_id } => {
                V::EmptyLaunchDefaultTargets { profile_id }
            }
            AdpPublishError::MalformedLaunchDefault => V::MalformedLaunchDefault,
            AdpPublishError::DuplicateLaunchDefaultProfile { profile_id } => {
                V::DuplicateLaunchDefaultProfile { profile_id }
            }
            AdpPublishError::InvalidLaunchDefaultTarget { target } => {
                V::InvalidLaunchDefaultTarget { target }
            }
            AdpPublishError::NonCanonicalLaunchDefaultTarget { target, canonical } => {
                V::NonCanonicalLaunchDefaultTarget { target, canonical }
            }
            AdpPublishError::UndeclaredLaunchDefaultTarget { target } => {
                V::UndeclaredLaunchDefaultTarget { target }
            }
            AdpPublishError::OverlappingLaunchDefaultTarget { target } => {
                V::OverlappingLaunchDefaultTarget { target }
            }
            AdpPublishError::UncoveredLaunchDefaultTarget { target } => {
                V::UncoveredLaunchDefaultTarget { target }
            }
            AdpPublishError::LaunchDefaultOutsideArtifact { profile_id, target } => {
                V::LaunchDefaultOutsideArtifact { profile_id, target }
            }
            AdpPublishError::DanglingLaunchDefault { profile_id } => {
                V::DanglingLaunchDefault { profile_id }
            }
            AdpPublishError::NonGameLaunchDefault { profile_id } => {
                V::NonGameLaunchDefault { profile_id }
            }
            AdpPublishError::InvalidCampaignPointer => V::InvalidCampaignPointer,
            AdpPublishError::InvalidNip94EventId => V::InvalidNip94EventId,
            AdpPublishError::InvalidFulfillmentAuthorization => V::InvalidFulfillmentAuthorization,
        };
        PublishAdpListingError::CoreValidation { violation, message }
    }
}

// ---------------------------------------------------------------------------
// Builders
// ---------------------------------------------------------------------------

fn is_http_url(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && !value
                .strip_prefix("https://")
                .or_else(|| value.strip_prefix("http://"))
                .is_some_and(|remainder| remainder.starts_with('/'))
    })
}

fn is_platform_tag(value: &str) -> bool {
    let Some((os, arch)) = value.split_once('-') else {
        return false;
    };
    !os.is_empty()
        && !arch.is_empty()
        && !arch.contains('-')
        && os
            .chars()
            .chain(arch.chars())
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// Builds a developer-signed fulfillment authorization root.
pub fn build_fulfillment_authorization_event_builder(
    terms: &AuthorizationTerms,
) -> Result<EventBuilder, AdpPublishError> {
    if terms.authorization_id.is_empty()
        || !terms.capabilities.iter().any(|capability| {
            matches!(
                capability.as_str(),
                CAPABILITY_ISSUE_RECEIPT | CAPABILITY_ISSUE_GRANT | CAPABILITY_UPLOAD_BUILD
            )
        })
    {
        return Err(AdpPublishError::InvalidFulfillmentAuthorization);
    }
    let mut tags = vec![
        Tag::custom(
            TagKind::Custom("d".into()),
            [terms.authorization_id.clone()],
        ),
        Tag::custom(TagKind::Custom("a".into()), [terms.coordinate.clone()]),
        Tag::custom(TagKind::p(), [terms.operator_pubkey.to_hex()]),
        Tag::custom(
            TagKind::Custom("fulfillment_pubkey".into()),
            [terms.fulfillment_pubkey.to_hex()],
        ),
    ];
    for capability in &terms.capabilities {
        tags.push(Tag::custom(
            TagKind::Custom("capability".into()),
            [capability.clone()],
        ));
    }
    tags.extend([
        Tag::custom(
            TagKind::Custom("valid_from".into()),
            [terms.valid_from.to_string()],
        ),
        Tag::custom(TagKind::Custom("status".into()), ["active"]),
    ]);
    Ok(
        EventBuilder::new(Kind::Custom(FULFILLMENT_AUTHORIZATION_KIND), "")
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from_secs(terms.valid_from)),
    )
}

fn launch_type_tag_value(launch_type: &LaunchType) -> &'static str {
    match launch_type {
        LaunchType::Game => "game",
        LaunchType::Config => "config",
        LaunchType::Server => "server",
        LaunchType::Editor => "editor",
        LaunchType::Tool => "tool",
    }
}

/// Normalizes one typed target to its canonical vocabulary.
fn canonical_typed_target(target: &PlatformTarget) -> Result<PlatformTarget, AdpPublishError> {
    let os = crate::distribution::normalize_os(&target.os).ok_or_else(|| {
        AdpPublishError::UnsupportedPlatformOs {
            os: target.os.clone(),
        }
    })?;
    let arch = crate::distribution::normalize_arch(&target.arch).ok_or_else(|| {
        AdpPublishError::UnsupportedPlatformArch {
            arch: target.arch.clone(),
        }
    })?;
    Ok(PlatformTarget { os, arch })
}

/// Validated artifact set ready for tag emission.
struct BuiltArtifacts {
    /// Canonical targets in first-declaration order.
    declared: Vec<PlatformTarget>,
    /// Canonical targets of each artifact.
    artifact_targets: Vec<(ArtifactId, Vec<PlatformTarget>)>,
    tags: Vec<Tag>,
}

fn build_artifact_tags(
    artifacts: &[AdpArtifactInput],
    informational_platforms: &[String],
) -> Result<BuiltArtifacts, AdpPublishError> {
    if artifacts.is_empty() {
        return Err(AdpPublishError::MissingArtifact);
    }
    let mut seen_ids = HashSet::new();
    let mut seen_digests = HashSet::new();
    let mut declared = Vec::<PlatformTarget>::new();
    let mut artifact_targets = Vec::with_capacity(artifacts.len());
    let mut artifact_tags = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        if !seen_ids.insert(artifact.id.as_str()) {
            return Err(AdpPublishError::DuplicateArtifactId {
                artifact_id: artifact.id.clone(),
            });
        }
        crate::distribution::Sha256Digest::parse(&artifact.digest).map_err(|source| {
            AdpPublishError::MalformedArtifact {
                artifact_id: artifact.id.as_str().to_owned(),
                rejection: crate::distribution::ArtifactRejection::Digest(source),
            }
        })?;
        if !seen_digests.insert(artifact.digest.as_str()) {
            return Err(AdpPublishError::DuplicateArtifactDigest {
                digest: artifact.digest.clone(),
            });
        }
        if artifact.targets.is_empty() {
            return Err(AdpPublishError::EmptyArtifactTargets {
                artifact_id: artifact.id.clone(),
            });
        }
        let mut targets = Vec::with_capacity(artifact.targets.len());
        for target in &artifact.targets {
            let target = canonical_typed_target(target)?;
            if targets.contains(&target) || declared.contains(&target) {
                return Err(AdpPublishError::OverlappingArtifactTarget { target });
            }
            targets.push(target.clone());
            declared.push(target);
        }
        let mut values = vec![
            artifact.id.as_str().to_owned(),
            artifact.digest.clone(),
            package_format_token(&artifact.format).to_owned(),
        ];
        values.extend(targets.iter().map(canonical_target));
        artifact_tags.push(Tag::custom(TagKind::Custom("artifact".into()), values));
        artifact_targets.push((artifact.id.clone(), targets));
    }

    if !informational_platforms.is_empty() {
        let mut requested = Vec::with_capacity(informational_platforms.len());
        for raw in informational_platforms {
            let target =
                parse_platform_tag(raw).ok_or_else(|| AdpPublishError::InvalidPlatform {
                    platform: raw.clone(),
                })?;
            if requested.contains(&target) {
                return Err(AdpPublishError::InvalidPlatform {
                    platform: raw.clone(),
                });
            }
            requested.push(target);
        }
        if let Some(target) = requested.iter().find(|target| !declared.contains(target)) {
            return Err(AdpPublishError::UncoveredPlatformTarget {
                target: target.clone(),
            });
        }
        if let Some(target) = declared.iter().find(|target| !requested.contains(target)) {
            return Err(AdpPublishError::UndeclaredArtifactTarget {
                target: target.clone(),
            });
        }
    }

    let mut tags = declared
        .iter()
        .map(|target| {
            Tag::custom(
                TagKind::Custom("platform".into()),
                [canonical_target(target)],
            )
        })
        .collect::<Vec<_>>();
    tags.extend(artifact_tags);
    Ok(BuiltArtifacts {
        declared,
        artifact_targets,
        tags,
    })
}

fn build_launch_tier_tags(
    launch_tier: &AdpLaunchTierInput,
    artifacts: &BuiltArtifacts,
) -> Result<Vec<Tag>, AdpPublishError> {
    let artifact_targets = |id: &ArtifactId| {
        artifacts
            .artifact_targets
            .iter()
            .find(|(artifact_id, _)| artifact_id == id)
            .map(|(_, targets)| targets)
    };
    let mut tags = Vec::with_capacity(
        launch_tier.launch_profiles.len() + launch_tier.publisher_defaults.len(),
    );

    let mut launch_profile_ids = HashSet::new();
    for entry in &launch_tier.launch_profiles {
        let profile = &entry.profile;
        if !launch_profile_ids.insert(profile.id.as_str()) {
            return Err(AdpPublishError::DuplicateLaunchProfileId {
                profile_id: profile.id.clone(),
            });
        }
        if artifact_targets(&entry.artifact_id).is_none() {
            return Err(AdpPublishError::UnknownLaunchArtifact {
                profile_id: profile.id.clone(),
                artifact_id: entry.artifact_id.as_str().to_owned(),
            });
        }
        crate::distribution::validation::validate_display_name(&profile.display_name).map_err(
            |source| AdpPublishError::InvalidLaunchDisplayName {
                profile_id: profile.id.as_str().to_owned(),
                source,
            },
        )?;
        crate::distribution::validation::validate_arguments(&profile.arguments).map_err(
            |source| AdpPublishError::InvalidLaunchArguments {
                profile_id: profile.id.as_str().to_owned(),
                source,
            },
        )?;
        let arguments = serde_json::to_string(&profile.arguments).map_err(|_| {
            AdpPublishError::LaunchArgumentsSerialization {
                profile_id: profile.id.as_str().to_owned(),
            }
        })?;
        tags.push(Tag::custom(
            TagKind::Custom("launch".into()),
            [
                profile.id.as_str().to_owned(),
                profile.executable.as_str().to_owned(),
                profile.working_dir.as_str().to_owned(),
                arguments,
                launch_type_tag_value(&profile.launch_type).to_owned(),
                profile.display_name.clone(),
                entry.artifact_id.as_str().to_owned(),
            ],
        ));
    }
    for (artifact_id, _) in &artifacts.artifact_targets {
        if !launch_tier.launch_profiles.iter().any(|entry| {
            &entry.artifact_id == artifact_id && entry.profile.launch_type == LaunchType::Game
        }) {
            return Err(AdpPublishError::ArtifactWithoutGameProfile {
                artifact_id: artifact_id.clone(),
            });
        }
    }

    if launch_tier.publisher_defaults.is_empty() {
        return Err(AdpPublishError::MissingLaunchDefault);
    }
    let mut seen_profiles = HashSet::new();
    let mut covered_targets = Vec::new();
    for default in &launch_tier.publisher_defaults {
        if !seen_profiles.insert(default.profile_id.as_str()) {
            return Err(AdpPublishError::DuplicateLaunchDefaultProfile {
                profile_id: default.profile_id.clone(),
            });
        }
        if default.targets.is_empty() {
            return Err(AdpPublishError::EmptyLaunchDefaultTargets {
                profile_id: default.profile_id.clone(),
            });
        }
        let entry = launch_tier
            .launch_profiles
            .iter()
            .find(|entry| entry.profile.id == default.profile_id)
            .ok_or_else(|| AdpPublishError::DanglingLaunchDefault {
                profile_id: default.profile_id.clone(),
            })?;
        if entry.profile.launch_type != LaunchType::Game {
            return Err(AdpPublishError::NonGameLaunchDefault {
                profile_id: default.profile_id.clone(),
            });
        }
        let profile_targets = artifact_targets(&entry.artifact_id)
            .cloned()
            .unwrap_or_default();

        let mut scoped_targets = Vec::with_capacity(default.targets.len());
        for target in &default.targets {
            let raw = canonical_target(target);
            let parsed = parse_platform_tag(&raw).ok_or_else(|| {
                AdpPublishError::InvalidLaunchDefaultTarget {
                    target: raw.clone(),
                }
            })?;
            let canonical = canonical_target(&parsed);
            if raw != canonical {
                return Err(AdpPublishError::NonCanonicalLaunchDefaultTarget {
                    target: raw,
                    canonical,
                });
            }
            if !artifacts.declared.contains(&parsed) {
                return Err(AdpPublishError::UndeclaredLaunchDefaultTarget { target: parsed });
            }
            if covered_targets.contains(&parsed) {
                return Err(AdpPublishError::OverlappingLaunchDefaultTarget { target: parsed });
            }
            if !profile_targets.contains(&parsed) {
                return Err(AdpPublishError::LaunchDefaultOutsideArtifact {
                    profile_id: default.profile_id.clone(),
                    target: parsed,
                });
            }
            covered_targets.push(parsed);
            scoped_targets.push(canonical);
        }
        let mut values = Vec::with_capacity(1 + scoped_targets.len());
        values.push(default.profile_id.as_str().to_owned());
        values.extend(scoped_targets);
        tags.push(Tag::custom(
            TagKind::Custom("launch_default".into()),
            values,
        ));
    }
    if let Some(target) = artifacts
        .declared
        .iter()
        .find(|target| !covered_targets.contains(target))
    {
        return Err(AdpPublishError::UncoveredLaunchDefaultTarget {
            target: target.clone(),
        });
    }

    Ok(tags)
}

/// Replaces only managed `adp_terms` tags after explicit publisher acceptance.
/// Unrelated extension tags are retained across authoritative replacements/retries.
pub fn apply_managed_adp_terms(
    input: &mut AdpListingInput,
    servers: &[crate::adp_settlement::ServerOperator],
    accepted: &[crate::adp_settlement::AcceptedTermsRef],
) -> Result<(), crate::adp_settlement::SettlementError> {
    let accepted = crate::adp_settlement::validate_terms_coverage(servers, accepted)?;
    for reference in &accepted {
        if crate::canonical_hex::canonical_public_key(&reference.operator_pubkey).is_none()
            || crate::canonical_hex::canonical_event_id(&reference.terms_event_id).is_none()
        {
            return Err(crate::adp_settlement::SettlementError::TermsCoverage(
                reference.operator_pubkey.clone(),
            ));
        }
    }
    input
        .preserved_tags
        .retain(|tag| !tag.first().is_some_and(|name| name == "adp_terms"));
    input
        .preserved_tags
        .extend(accepted.into_iter().map(|reference| {
            vec![
                "adp_terms".to_string(),
                reference.operator_pubkey,
                reference.terms_event_id,
            ]
        }));
    Ok(())
}

/// Builds the developer-signed `kind:30402` listing event.
///
/// # Errors
/// Returns [`AdpPublishError::MissingLud16`] when `price_sats > 0` and no LUD-16 is provided.
/// Returns [`AdpPublishError::IncompleteFulfillmentTier`] when only part of the fulfillment tier is present.
/// Returns artifact and launch-tier errors when those invariants are violated.
pub fn build_adp_listing_event_builder<'a>(
    input: impl Into<AdpListingPublishInput<'a>>,
) -> Result<EventBuilder, AdpPublishError> {
    let input = input.into();
    let launch_tier = input.launch_tier;
    let input = input.listing;

    if input.price_sats > 0 && input.lud16.as_deref().unwrap_or_default().is_empty() {
        return Err(AdpPublishError::MissingLud16);
    }

    let fulfillment_fields = [
        ("server", !input.servers.is_empty()),
        ("artifact", !input.artifacts.is_empty()),
        (
            "version",
            input
                .version
                .as_deref()
                .is_some_and(|value| !value.is_empty()),
        ),
    ];
    let has_any_fulfillment = fulfillment_fields.iter().any(|(_, present)| *present)
        || !input.fulfillment_authorizations.is_empty()
        || launch_tier.is_some();
    let missing_fulfillment = fulfillment_fields
        .iter()
        .filter_map(|(name, present)| (!present).then_some(*name))
        .collect::<Vec<_>>();
    if has_any_fulfillment && !missing_fulfillment.is_empty() {
        return Err(AdpPublishError::IncompleteFulfillmentTier {
            missing: missing_fulfillment.join(", "),
        });
    }

    for server in &input.servers {
        if !is_http_url(server) {
            return Err(AdpPublishError::MalformedServerUrl {
                url: server.clone(),
            });
        }
    }

    if matches!(
        input.acquisition,
        AcquisitionPolicy::TimedAccess { starts_at, ends_at } if starts_at >= ends_at
    ) {
        return Err(AdpPublishError::InvalidTimedAccess);
    }

    for image in &input.images {
        if !image.is_empty() && !is_http_url(image) {
            return Err(AdpPublishError::MalformedImageUrl { url: image.clone() });
        }
    }

    let built_artifacts = if has_any_fulfillment {
        Some(build_artifact_tags(&input.artifacts, &input.platforms)?)
    } else {
        let mut platforms = HashSet::new();
        for platform in &input.platforms {
            if !is_platform_tag(platform) || !platforms.insert(platform) {
                return Err(AdpPublishError::InvalidPlatform {
                    platform: platform.clone(),
                });
            }
        }
        None
    };
    let launch_tier_tags = match (launch_tier, &built_artifacts) {
        (Some(launch_tier), Some(artifacts)) => {
            Some(build_launch_tier_tags(launch_tier, artifacts)?)
        }
        _ => None,
    };

    for (root_event_id, relay_hint) in &input.campaigns {
        if crate::canonical_hex::canonical_event_id(root_event_id).is_none()
            || relay_hint
                .as_deref()
                .is_some_and(|relay| nostr::RelayUrl::parse(relay).is_err())
        {
            return Err(AdpPublishError::InvalidCampaignPointer);
        }
    }

    for authorization in &input.fulfillment_authorizations {
        if crate::canonical_hex::canonical_event_id(&authorization.root_event_id).is_none()
            || crate::canonical_hex::canonical_public_key(&authorization.fulfillment_pubkey)
                .is_none()
            || authorization
                .relay_hint
                .as_deref()
                .is_some_and(|relay| nostr::RelayUrl::parse(relay).is_err())
        {
            return Err(AdpPublishError::InvalidFulfillmentAuthorization);
        }
    }

    if input
        .nip94_event_id
        .as_deref()
        .is_some_and(|event_id| nostr::EventId::from_hex(event_id).is_err())
    {
        return Err(AdpPublishError::InvalidNip94EventId);
    }

    let mut tags = vec![
        Tag::custom(TagKind::Custom("d".into()), [input.d_tag.clone()]),
        Tag::custom(TagKind::Custom("title".into()), [input.title.clone()]),
        Tag::custom(
            TagKind::Custom("price".into()),
            [input.price_sats.to_string(), "sat".to_string()],
        ),
        Tag::custom(TagKind::Custom("t".into()), ["game".to_string()]),
    ];

    let mut seen_fulfillment_authorizations = HashSet::new();
    for values in &input.preserved_tags {
        // Artifact and launch metadata is never carried forward from a prior
        // revision: stale entries would sit beside the newly managed set.
        if values
            .first()
            .is_some_and(|name| ARTIFACT_LAUNCH_TAG_NAMES.contains(&name.as_str()))
        {
            continue;
        }
        if values
            .first()
            .is_some_and(|name| name == "fulfillment_authorization")
            && !seen_fulfillment_authorizations.insert(values.clone())
        {
            continue;
        }
        tags.push(Tag::parse(values.clone()).map_err(|_| AdpPublishError::MalformedPreservedTag)?);
    }

    // ADP-01 §Acquisition policy: a gated listing has no `acquisition` tag.
    match &input.acquisition {
        AcquisitionPolicy::Gated => {}
        AcquisitionPolicy::Public => tags.push(Tag::custom(
            TagKind::Custom("acquisition".into()),
            ["public"],
        )),
        AcquisitionPolicy::TimedAccess { starts_at, ends_at } => tags.push(Tag::custom(
            TagKind::Custom("acquisition".into()),
            [
                "timed-access".to_string(),
                starts_at.to_string(),
                ends_at.to_string(),
            ],
        )),
    }

    for image in &input.images {
        if !image.is_empty() {
            tags.push(Tag::custom(
                TagKind::Custom("image".into()),
                [image.clone()],
            ));
        }
    }

    let mut topic_tags = HashSet::from(["game".to_string()]);
    for tag in &input.tags {
        let tag = tag.trim();
        if !tag.is_empty() && topic_tags.insert(tag.to_ascii_lowercase()) {
            tags.push(Tag::custom(TagKind::Custom("t".into()), [tag.to_string()]));
        }
    }

    if let Some(artifacts) = built_artifacts {
        for server in &input.servers {
            tags.push(Tag::custom(
                TagKind::Custom("server".into()),
                [server.clone()],
            ));
        }
        if let Some(version) = input.version.as_ref() {
            tags.push(Tag::custom(
                TagKind::Custom("version".into()),
                [version.clone()],
            ));
        }
        for authorization in &input.fulfillment_authorizations {
            let mut values = vec![
                authorization.root_event_id.clone(),
                authorization.fulfillment_pubkey.clone(),
            ];
            if let Some(relay_hint) = authorization.relay_hint.as_ref() {
                values.push(relay_hint.clone());
            }
            let mut raw_values = vec!["fulfillment_authorization".to_string()];
            raw_values.extend(values.clone());
            if seen_fulfillment_authorizations.insert(raw_values) {
                tags.push(Tag::custom(
                    TagKind::Custom("fulfillment_authorization".into()),
                    values,
                ));
            }
        }
        tags.extend(artifacts.tags);
    } else {
        for platform in &input.platforms {
            tags.push(Tag::custom(
                TagKind::Custom("platform".into()),
                [platform.clone()],
            ));
        }
    }

    if let Some(lud16) = &input.lud16 {
        if !lud16.is_empty() {
            tags.push(Tag::custom(
                TagKind::Custom("lud16".into()),
                [lud16.clone()],
            ));
        }
    }

    if let Some(launch_tier_tags) = launch_tier_tags {
        tags.extend(launch_tier_tags);
    }

    for (root_event_id, relay_hint) in &input.campaigns {
        if root_event_id.is_empty() {
            continue;
        }
        let mut values = vec![root_event_id.clone()];
        if let Some(relay_hint) = relay_hint.as_ref().filter(|value| !value.is_empty()) {
            values.push(relay_hint.clone());
        }
        tags.push(Tag::custom(TagKind::Custom("campaign".into()), values));
    }

    if let Some(nip94_event_id) = input
        .nip94_event_id
        .as_ref()
        .filter(|value| !value.is_empty())
    {
        tags.push(Tag::custom(
            TagKind::Custom("nip94".into()),
            [nip94_event_id.clone()],
        ));
    }

    Ok(EventBuilder::new(Kind::Custom(30402), input.description.clone()).tags(tags))
}

// ---------------------------------------------------------------------------
// Exact final-tag validation
// ---------------------------------------------------------------------------

/// Validates artifact and launch-tier invariants over an unsigned event's exact final tags.
///
/// A listing with no `artifact`, `launch`, or `launch_default` tag claims no
/// fulfillment tier and passes. Otherwise every artifact, platform, launch, and
/// launch-default tag must be strictly valid and mutually consistent.
///
/// # Errors
///
/// Returns a deterministic [`AdpPublishError`] for the first violated invariant.
pub fn validate_adp_listing_unsigned_event(
    event: &nostr::UnsignedEvent,
) -> Result<(), AdpPublishError> {
    let tags = event.tags.iter().map(Tag::as_slice).collect::<Vec<_>>();
    let artifact_tags = named_final_tags(&tags, "artifact");
    let launch_tags = named_final_tags(&tags, "launch");
    let launch_default_tags = named_final_tags(&tags, "launch_default");
    if artifact_tags.is_empty() && launch_tags.is_empty() && launch_default_tags.is_empty() {
        return Ok(());
    }
    if artifact_tags.is_empty() {
        return Err(AdpPublishError::MissingArtifact);
    }

    // Platforms.
    let platform_tags = named_final_tags(&tags, "platform");
    if platform_tags.is_empty() {
        return Err(AdpPublishError::MissingLaunchPlatform);
    }
    let mut platforms = Vec::with_capacity(platform_tags.len());
    for tag in platform_tags {
        let target = validate_final_platform_tag(tag)?;
        if platforms.contains(&target) {
            return Err(AdpPublishError::InvalidLaunchPlatform {
                platform: canonical_target(&target),
            });
        }
        platforms.push(target);
    }

    // Artifacts.
    let mut artifacts = Vec::<(ArtifactId, Vec<PlatformTarget>)>::new();
    let mut digests = HashSet::new();
    let mut covered = Vec::<PlatformTarget>::new();
    for tag in artifact_tags {
        let parsed = parse_artifact_tag(tag);
        let raw_id = parsed.raw_artifact_id.clone().unwrap_or_default();
        let artifact = parsed
            .artifact
            .map_err(|rejection| AdpPublishError::MalformedArtifact {
                artifact_id: raw_id.clone(),
                rejection,
            })?;
        if artifacts.iter().any(|(id, _)| id == &artifact.id) {
            return Err(AdpPublishError::DuplicateArtifactId {
                artifact_id: artifact.id,
            });
        }
        if !digests.insert(artifact.digest.as_str().to_owned()) {
            return Err(AdpPublishError::DuplicateArtifactDigest {
                digest: artifact.digest.as_str().to_owned(),
            });
        }
        if artifact.format.is_none() {
            return Err(AdpPublishError::UnsupportedArtifactFormat {
                artifact_id: raw_id,
                format: artifact.raw_format,
            });
        }
        let mut targets = Vec::with_capacity(artifact.raw_targets.len());
        for raw_target in &artifact.raw_targets {
            let target = parse_platform_tag(raw_target).ok_or_else(|| {
                AdpPublishError::InvalidArtifactTarget {
                    artifact_id: raw_id.clone(),
                    target: raw_target.clone(),
                }
            })?;
            let canonical = canonical_target(&target);
            if raw_target != &canonical {
                return Err(AdpPublishError::NonCanonicalArtifactTarget {
                    artifact_id: raw_id.clone(),
                    target: raw_target.clone(),
                    canonical,
                });
            }
            if covered.contains(&target) {
                return Err(AdpPublishError::OverlappingArtifactTarget { target });
            }
            if !platforms.contains(&target) {
                return Err(AdpPublishError::UndeclaredArtifactTarget { target });
            }
            covered.push(target.clone());
            targets.push(target);
        }
        artifacts.push((artifact.id, targets));
    }
    if let Some(target) = platforms.iter().find(|target| !covered.contains(target)) {
        return Err(AdpPublishError::UncoveredPlatformTarget {
            target: target.clone(),
        });
    }

    if launch_tags.is_empty() {
        if launch_default_tags.is_empty() {
            return Ok(());
        }
        return Err(AdpPublishError::MissingGameLaunchProfile);
    }

    // Launch profiles.
    let parsed_launch_tags = launch_tags
        .iter()
        .map(|tag| parse_launch_tag(tag))
        .collect::<Vec<_>>();
    let mut profile_ids = HashSet::new();
    for tag in &parsed_launch_tags {
        if let Some(profile_id) = tag.valid_profile_id.as_ref() {
            if !profile_ids.insert(profile_id.as_str()) {
                return Err(AdpPublishError::DuplicateLaunchProfileId {
                    profile_id: profile_id.clone(),
                });
            }
        }
    }
    let mut profiles = Vec::<(ProfileId, LaunchType, ArtifactId)>::new();
    for (tag, parsed) in launch_tags.into_iter().zip(&parsed_launch_tags) {
        let (profile_id, launch_type, artifact_id) = validate_final_launch_tag(tag, parsed)?;
        if !artifacts.iter().any(|(id, _)| id == &artifact_id) {
            return Err(AdpPublishError::UnknownLaunchArtifact {
                profile_id,
                artifact_id: artifact_id.as_str().to_owned(),
            });
        }
        profiles.push((profile_id, launch_type, artifact_id));
    }
    for (artifact_id, _) in &artifacts {
        if !profiles
            .iter()
            .any(|(_, launch_type, id)| id == artifact_id && launch_type == &LaunchType::Game)
        {
            return Err(AdpPublishError::ArtifactWithoutGameProfile {
                artifact_id: artifact_id.clone(),
            });
        }
    }

    validate_final_launch_defaults(&launch_default_tags, &profiles, &artifacts, &platforms)
}

fn validate_final_launch_defaults(
    tags: &[&[String]],
    profiles: &[(ProfileId, LaunchType, ArtifactId)],
    artifacts: &[(ArtifactId, Vec<PlatformTarget>)],
    platforms: &[PlatformTarget],
) -> Result<(), AdpPublishError> {
    if tags.is_empty() {
        return Err(AdpPublishError::MissingLaunchDefault);
    }
    let mut seen_profiles = HashSet::new();
    let mut covered_targets = Vec::new();
    for tag in tags {
        if tag.len() < 3 {
            return Err(AdpPublishError::MalformedLaunchDefault);
        }
        let profile_id =
            ProfileId::parse(&tag[1]).map_err(|_| AdpPublishError::MalformedLaunchDefault)?;
        if !seen_profiles.insert(profile_id.as_str().to_owned()) {
            return Err(AdpPublishError::DuplicateLaunchDefaultProfile { profile_id });
        }
        let (_, launch_type, artifact_id) = profiles
            .iter()
            .find(|(id, _, _)| id == &profile_id)
            .ok_or_else(|| AdpPublishError::DanglingLaunchDefault {
                profile_id: profile_id.clone(),
            })?;
        if launch_type != &LaunchType::Game {
            return Err(AdpPublishError::NonGameLaunchDefault { profile_id });
        }
        let artifact_targets = artifacts
            .iter()
            .find(|(id, _)| id == artifact_id)
            .map(|(_, targets)| targets.as_slice())
            .unwrap_or_default();
        for raw_target in tag.iter().skip(2) {
            let target = parse_platform_tag(raw_target).ok_or_else(|| {
                AdpPublishError::InvalidLaunchDefaultTarget {
                    target: raw_target.clone(),
                }
            })?;
            let canonical = canonical_target(&target);
            if raw_target != &canonical {
                return Err(AdpPublishError::NonCanonicalLaunchDefaultTarget {
                    target: raw_target.clone(),
                    canonical,
                });
            }
            if !platforms.contains(&target) {
                return Err(AdpPublishError::UndeclaredLaunchDefaultTarget { target });
            }
            if covered_targets.contains(&target) {
                return Err(AdpPublishError::OverlappingLaunchDefaultTarget { target });
            }
            if !artifact_targets.contains(&target) {
                return Err(AdpPublishError::LaunchDefaultOutsideArtifact {
                    profile_id: profile_id.clone(),
                    target,
                });
            }
            covered_targets.push(target);
        }
    }
    if let Some(target) = platforms
        .iter()
        .find(|target| !covered_targets.contains(target))
    {
        return Err(AdpPublishError::UncoveredLaunchDefaultTarget {
            target: target.clone(),
        });
    }
    Ok(())
}

fn named_final_tags<'a>(tags: &'a [&'a [String]], name: &str) -> Vec<&'a [String]> {
    tags.iter()
        .copied()
        .filter(|tag| tag.first().is_some_and(|value| value == name))
        .collect()
}

fn validate_final_launch_tag(
    tag: &[String],
    parsed: &crate::distribution::ParsedLaunchTag,
) -> Result<(ProfileId, LaunchType, ArtifactId), AdpPublishError> {
    let raw_profile_id = parsed.raw_profile_id.clone().unwrap_or_default();
    let [_, profile_id, _, _, _, launch_type, _, _] = tag else {
        return Err(AdpPublishError::InvalidLaunchTagLength {
            profile_id: raw_profile_id,
            actual: tag.len(),
        });
    };
    let known_type = matches!(
        launch_type.as_str(),
        "game" | "config" | "server" | "editor" | "tool"
    );

    let profile = match &parsed.profile {
        Ok(profile) => profile,
        Err(rejection) => {
            if matches!(
                rejection,
                crate::distribution::ProfileRejection::DisplayName(_)
            ) && !known_type
            {
                return Err(AdpPublishError::UnsupportedLaunchType {
                    profile_id: profile_id.clone(),
                    launch_type: launch_type.clone(),
                });
            }
            return Err(AdpPublishError::MalformedLaunchProfile {
                profile_id: profile_id.clone(),
                rejection: rejection.clone(),
            });
        }
    };
    if !known_type {
        return Err(AdpPublishError::UnsupportedLaunchType {
            profile_id: profile_id.clone(),
            launch_type: launch_type.clone(),
        });
    }
    let artifact_id = parsed.valid_artifact_id.clone().ok_or_else(|| {
        AdpPublishError::MalformedLaunchProfile {
            profile_id: profile_id.clone(),
            rejection: crate::distribution::ProfileRejection::ArtifactId(
                crate::distribution::ProfileIdError::InvalidGrammar,
            ),
        }
    })?;
    Ok((profile.id.clone(), profile.launch_type.clone(), artifact_id))
}

fn validate_final_platform_tag(tag: &[String]) -> Result<PlatformTarget, AdpPublishError> {
    let [_, platform] = tag else {
        return Err(AdpPublishError::InvalidLaunchPlatform {
            platform: tag.get(1).cloned().unwrap_or_default(),
        });
    };
    let target =
        parse_platform_tag(platform).ok_or_else(|| AdpPublishError::InvalidLaunchPlatform {
            platform: platform.clone(),
        })?;
    let canonical = canonical_target(&target);
    if platform != &canonical {
        return Err(AdpPublishError::NonCanonicalLaunchPlatform {
            platform: platform.clone(),
            canonical,
        });
    }
    Ok(target)
}

#[cfg(test)]
#[path = "adp_publish_tests.rs"]
mod tests;
