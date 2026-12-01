// ADP `artifact` tag parsing, artifact-set invariants, and host selection.
//
// Every consumer of listing artifacts (install resolution, publish-time final
// tag validation, authoritative edit decoding, marketplace projection) goes
// through this module so that one definition of a valid artifact set exists.

use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use super::domain::{PackageFormat, PlatformTarget, Sha256Digest};
use super::errors::{DigestError, ProfileIdError};
use super::platform::parse_platform_tag;

/// Stable publisher-assigned identifier of one build slot in a listing.
///
/// Uses the same grammar as launch profile IDs: `[a-z0-9][a-z0-9_-]{0,63}`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct ArtifactId(String);

impl ArtifactId {
    pub fn parse(value: &str) -> Result<Self, ProfileIdError> {
        super::validation::validate_profile_id(value)?;
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ArtifactId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// Canonical wire token for a package format.
pub fn package_format_token(format: &PackageFormat) -> &'static str {
    match format {
        PackageFormat::Zip => "zip",
        PackageFormat::TarZstd => "tar.zst",
        PackageFormat::TarGz => "tar.gz",
    }
}

/// Parses a canonical package format token. Format tokens are case-sensitive.
pub fn parse_package_format(value: &str) -> Option<PackageFormat> {
    match value {
        "zip" => Some(PackageFormat::Zip),
        "tar.zst" => Some(PackageFormat::TarZstd),
        "tar.gz" => Some(PackageFormat::TarGz),
        _ => None,
    }
}

/// Canonical `<os>-<arch>` spelling of a normalized target.
pub fn canonical_target(target: &PlatformTarget) -> String {
    format!("{}-{}", target.os, target.arch)
}

/// One valid `artifact` tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListingArtifact {
    pub id: ArtifactId,
    pub digest: Sha256Digest,
    /// Declared format token exactly as signed.
    pub raw_format: String,
    /// Recognized format; `None` is an unsupported-package state, not an invalid tag.
    pub format: Option<PackageFormat>,
    /// Declared target values exactly as signed.
    pub raw_targets: Vec<String>,
    /// Recognized targets, normalized and deduplicated, in signed order.
    pub targets: Vec<PlatformTarget>,
}

/// Why one `artifact` tag is invalid on its own.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ArtifactRejection {
    #[error("artifact tag is missing a required positional element")]
    MissingRequiredElement,
    #[error("invalid artifact ID: {0}")]
    ArtifactId(ProfileIdError),
    #[error("invalid artifact digest: {0}")]
    Digest(DigestError),
}

/// Policy-neutral parse result for one raw positional `artifact` tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedArtifactTag {
    pub raw_artifact_id: Option<String>,
    pub valid_artifact_id: Option<ArtifactId>,
    pub artifact: Result<ListingArtifact, ArtifactRejection>,
}

/// Parses one raw `["artifact", id, digest, format, target...]` tag.
pub fn parse_artifact_tag(tag: &[String]) -> ParsedArtifactTag {
    let raw_artifact_id = tag.get(1).cloned();
    let valid_artifact_id = raw_artifact_id
        .as_deref()
        .and_then(|value| ArtifactId::parse(value).ok());
    let artifact = parse_listing_artifact(tag, valid_artifact_id.clone());
    ParsedArtifactTag {
        raw_artifact_id,
        valid_artifact_id,
        artifact,
    }
}

fn parse_listing_artifact(
    tag: &[String],
    valid_artifact_id: Option<ArtifactId>,
) -> Result<ListingArtifact, ArtifactRejection> {
    if tag.len() < 5 {
        return Err(ArtifactRejection::MissingRequiredElement);
    }
    let id = valid_artifact_id.ok_or(ArtifactRejection::ArtifactId(
        ProfileIdError::InvalidGrammar,
    ))?;
    let digest = Sha256Digest::parse(&tag[2]).map_err(ArtifactRejection::Digest)?;
    let raw_format = tag[3].clone();
    let format = parse_package_format(&raw_format);
    let raw_targets = tag[4..].to_vec();
    let mut targets = Vec::new();
    for target in raw_targets
        .iter()
        .filter_map(|value| parse_platform_tag(value))
    {
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    Ok(ListingArtifact {
        id,
        digest,
        raw_format,
        format,
        raw_targets,
        targets,
    })
}

/// An individually invalid artifact tag, ignored for selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscardedArtifact {
    pub raw_artifact_id: Option<String>,
    pub reason: ArtifactRejection,
}

/// Listing-level artifact failures that remove the fulfillment tier.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ArtifactSetError {
    #[error("listing declares no valid artifact")]
    NoArtifact,
    #[error("duplicate syntactically valid artifact ID: {artifact_id}")]
    DuplicateArtifactId { artifact_id: String },
    #[error("two artifacts declare the same digest: {digest}")]
    DuplicateDigest { digest: String },
}

/// Why no artifact can be selected for a host target.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ArtifactSelectionError {
    #[error("no artifact is published for this platform")]
    Unsupported {
        declared: Vec<String>,
        host: PlatformTarget,
    },
    #[error("more than one artifact claims this platform")]
    Ambiguous {
        host: PlatformTarget,
        artifact_ids: Vec<String>,
    },
}

/// The valid artifacts and declared platforms of one listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListingArtifacts {
    pub artifacts: Vec<ListingArtifact>,
    pub discarded: Vec<DiscardedArtifact>,
    /// `platform` tag values exactly as signed.
    pub raw_platforms: Vec<String>,
    /// Recognized `platform` targets, normalized and deduplicated.
    pub declared_targets: Vec<PlatformTarget>,
}

impl ListingArtifacts {
    /// Parses every `artifact` and `platform` tag and enforces set invariants.
    ///
    /// Duplicate valid IDs (even when one occurrence is otherwise invalid) and
    /// duplicate digests are ambiguous and fail the whole set: ambiguity is never
    /// resolved by tag order.
    pub fn parse<'a>(
        tags: impl IntoIterator<Item = &'a [String]>,
    ) -> Result<Self, ArtifactSetError> {
        let mut parsed = Vec::new();
        let mut raw_platforms = Vec::new();
        let mut declared_targets = Vec::new();
        for tag in tags {
            match tag.first().map(String::as_str) {
                Some("artifact") => parsed.push(parse_artifact_tag(tag)),
                Some("platform") => {
                    if let Some(raw) = tag.get(1) {
                        raw_platforms.push(raw.clone());
                        if let Some(target) = parse_platform_tag(raw) {
                            if !declared_targets.contains(&target) {
                                declared_targets.push(target);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let mut seen_ids = Vec::<&ArtifactId>::new();
        for id in parsed
            .iter()
            .filter_map(|tag| tag.valid_artifact_id.as_ref())
        {
            if seen_ids.contains(&id) {
                return Err(ArtifactSetError::DuplicateArtifactId {
                    artifact_id: id.as_str().to_owned(),
                });
            }
            seen_ids.push(id);
        }

        let mut artifacts = Vec::new();
        let mut discarded = Vec::new();
        for tag in parsed {
            match tag.artifact {
                Ok(artifact) => {
                    if artifacts
                        .iter()
                        .any(|existing: &ListingArtifact| existing.digest == artifact.digest)
                    {
                        return Err(ArtifactSetError::DuplicateDigest {
                            digest: artifact.digest.as_str().to_owned(),
                        });
                    }
                    artifacts.push(artifact);
                }
                Err(reason) => discarded.push(DiscardedArtifact {
                    raw_artifact_id: tag.raw_artifact_id,
                    reason,
                }),
            }
        }
        if artifacts.is_empty() {
            return Err(ArtifactSetError::NoArtifact);
        }

        Ok(Self {
            artifacts,
            discarded,
            raw_platforms,
            declared_targets,
        })
    }

    /// Selects exactly one artifact for a host target.
    ///
    /// The host must be declared by a `platform` tag and claimed by exactly one
    /// valid artifact. Defects concerning other targets do not affect selection.
    pub fn select(
        &self,
        host: &PlatformTarget,
    ) -> Result<&ListingArtifact, ArtifactSelectionError> {
        let unsupported = || ArtifactSelectionError::Unsupported {
            declared: self.raw_platforms.clone(),
            host: host.clone(),
        };
        let host = match (
            super::platform::normalize_os(&host.os),
            super::platform::normalize_arch(&host.arch),
        ) {
            (Some(os), Some(arch)) => PlatformTarget { os, arch },
            _ => return Err(unsupported()),
        };
        if !self.declared_targets.contains(&host) {
            return Err(unsupported());
        }
        let candidates = self
            .artifacts
            .iter()
            .filter(|artifact| artifact.targets.contains(&host))
            .collect::<Vec<_>>();
        match candidates.as_slice() {
            [artifact] => Ok(artifact),
            [] => Err(unsupported()),
            _ => Err(ArtifactSelectionError::Ambiguous {
                host,
                artifact_ids: candidates
                    .iter()
                    .map(|artifact| artifact.id.as_str().to_owned())
                    .collect(),
            }),
        }
    }

    /// Looks up a valid artifact by ID.
    pub fn by_id(&self, id: &ArtifactId) -> Option<&ListingArtifact> {
        self.artifacts.iter().find(|artifact| &artifact.id == id)
    }

    /// Looks up a valid artifact by digest.
    pub fn by_digest(&self, digest: &str) -> Option<&ListingArtifact> {
        self.artifacts
            .iter()
            .find(|artifact| artifact.digest.as_str() == digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn digest(fill: char) -> String {
        fill.to_string().repeat(64)
    }

    fn target(os: &str, arch: &str) -> PlatformTarget {
        PlatformTarget {
            os: os.to_owned(),
            arch: arch.to_owned(),
        }
    }

    fn parse(tags: &[Vec<String>]) -> Result<ListingArtifacts, ArtifactSetError> {
        ListingArtifacts::parse(tags.iter().map(Vec::as_slice))
    }

    fn two_artifact_tags() -> Vec<Vec<String>> {
        vec![
            tag(&["platform", "windows-x86_64"]),
            tag(&["platform", "linux-x86_64"]),
            tag(&["artifact", "win", &digest('a'), "zip", "windows-x86_64"]),
            tag(&["artifact", "linux", &digest('b'), "tar.zst", "linux-x86_64"]),
        ]
    }

    #[test]
    fn selects_the_artifact_covering_each_host() {
        let artifacts = parse(&two_artifact_tags()).expect("valid set");
        let windows = artifacts
            .select(&target("windows", "x86_64"))
            .expect("windows");
        let linux = artifacts.select(&target("linux", "x86_64")).expect("linux");

        assert_eq!(windows.id.as_str(), "win");
        assert_eq!(windows.format, Some(PackageFormat::Zip));
        assert_eq!(linux.id.as_str(), "linux");
        assert_eq!(linux.digest.as_str(), digest('b'));
    }

    #[test]
    fn undeclared_or_uncovered_host_is_unsupported() {
        let mut tags = two_artifact_tags();
        tags.push(tag(&["platform", "macos-aarch64"]));
        let artifacts = parse(&tags).expect("valid set");

        assert!(matches!(
            artifacts.select(&target("macos", "aarch64")),
            Err(ArtifactSelectionError::Unsupported { .. })
        ));
        assert!(matches!(
            artifacts.select(&target("linux", "aarch64")),
            Err(ArtifactSelectionError::Unsupported { .. })
        ));
    }

    #[test]
    fn artifact_target_not_declared_by_platform_is_not_selectable() {
        let tags = vec![
            tag(&["platform", "windows-x86_64"]),
            tag(&["artifact", "linux", &digest('b'), "zip", "linux-x86_64"]),
        ];
        let artifacts = parse(&tags).expect("valid set");
        assert!(matches!(
            artifacts.select(&target("linux", "x86_64")),
            Err(ArtifactSelectionError::Unsupported { .. })
        ));
    }

    #[test]
    fn overlapping_targets_are_ambiguous_only_for_the_overlapping_host() {
        let mut tags = two_artifact_tags();
        tags.push(tag(&[
            "artifact",
            "linux2",
            &digest('c'),
            "zip",
            "linux-x86_64",
        ]));
        let artifacts = parse(&tags).expect("set parses");

        assert!(matches!(
            artifacts.select(&target("linux", "x86_64")),
            Err(ArtifactSelectionError::Ambiguous { .. })
        ));
        assert_eq!(
            artifacts
                .select(&target("windows", "x86_64"))
                .expect("windows unaffected")
                .id
                .as_str(),
            "win"
        );
    }

    #[test]
    fn duplicate_valid_ids_fail_even_when_one_occurrence_is_invalid() {
        let mut tags = two_artifact_tags();
        tags.push(tag(&[
            "artifact",
            "win",
            "NOT-A-DIGEST",
            "zip",
            "windows-x86_64",
        ]));
        assert_eq!(
            parse(&tags),
            Err(ArtifactSetError::DuplicateArtifactId {
                artifact_id: "win".to_owned()
            })
        );
    }

    #[test]
    fn duplicate_digests_fail_the_set() {
        let tags = vec![
            tag(&["platform", "windows-x86_64"]),
            tag(&["platform", "linux-x86_64"]),
            tag(&["artifact", "win", &digest('a'), "zip", "windows-x86_64"]),
            tag(&["artifact", "linux", &digest('a'), "zip", "linux-x86_64"]),
        ];
        assert_eq!(
            parse(&tags),
            Err(ArtifactSetError::DuplicateDigest {
                digest: digest('a')
            })
        );
    }

    #[test]
    fn malformed_artifacts_are_discarded_with_reasons() {
        let mut tags = two_artifact_tags();
        tags.push(tag(&["artifact", "short", &digest('c'), "zip"]));
        tags.push(tag(&[
            "artifact",
            "Upper",
            &digest('d'),
            "zip",
            "linux-aarch64",
        ]));
        tags.push(tag(&[
            "artifact",
            "upper-hash",
            &"A".repeat(64),
            "zip",
            "linux-aarch64",
        ]));
        let artifacts = parse(&tags).expect("valid set remains");

        assert_eq!(artifacts.artifacts.len(), 2);
        assert_eq!(
            artifacts
                .discarded
                .iter()
                .map(|discarded| discarded.reason.clone())
                .collect::<Vec<_>>(),
            vec![
                ArtifactRejection::MissingRequiredElement,
                ArtifactRejection::ArtifactId(ProfileIdError::InvalidGrammar),
                ArtifactRejection::Digest(DigestError::InvalidSha256),
            ]
        );
    }

    #[test]
    fn unknown_format_is_selected_as_unsupported_package() {
        let tags = vec![
            tag(&["platform", "linux-x86_64"]),
            tag(&["artifact", "linux", &digest('a'), "rar", "linux-x86_64"]),
        ];
        let artifacts = parse(&tags).expect("valid set");
        let selected = artifacts
            .select(&target("linux", "x86_64"))
            .expect("selected");
        assert_eq!(selected.format, None);
        assert_eq!(selected.raw_format, "rar");
    }

    #[test]
    fn aliases_normalize_and_unknown_targets_match_nothing() {
        let tags = vec![
            tag(&["platform", "LINUX-amd64"]),
            tag(&[
                "artifact",
                "linux",
                &digest('a'),
                "zip",
                "linux-x64",
                "freebsd-riscv64",
            ]),
        ];
        let artifacts = parse(&tags).expect("valid set");
        assert_eq!(
            artifacts.artifacts[0].targets,
            vec![target("linux", "x86_64")]
        );
        assert_eq!(
            artifacts.artifacts[0].raw_targets,
            vec!["linux-x64".to_owned(), "freebsd-riscv64".to_owned()]
        );
        assert!(artifacts.select(&target("linux", "x86_64")).is_ok());
    }

    #[test]
    fn listing_without_valid_artifacts_has_no_fulfillment_tier() {
        assert_eq!(
            parse(&[tag(&["platform", "linux-x86_64"])]),
            Err(ArtifactSetError::NoArtifact)
        );
        assert_eq!(
            parse(&[
                tag(&["platform", "linux-x86_64"]),
                tag(&["artifact", "linux", "bad", "zip", "linux-x86_64"]),
            ]),
            Err(ArtifactSetError::NoArtifact)
        );
    }

    #[test]
    fn artifact_id_deserialization_revalidates_grammar() {
        assert!(serde_json::from_str::<ArtifactId>("\"win\"").is_ok());
        assert!(serde_json::from_str::<ArtifactId>("\"Win\"").is_err());
        assert!(serde_json::from_str::<ArtifactId>("\"\"").is_err());
    }
}
