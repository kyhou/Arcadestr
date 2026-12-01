// Adapter from signed ADP listing events into protocol-neutral install plans.

use std::collections::HashSet;

use nostr::JsonUtil;

use super::artifact::{ArtifactId, ListingArtifact, ListingArtifacts};
use super::domain::{
    ArtifactSource, DiscardedProfile, GameCoordinate, LaunchProfile, LaunchType, PlatformTarget,
    ProfileId, RelativePath, ResolveOutcome, ResolvedArtifact, ResolvedInstallPlan, WorkingDir,
};
use super::errors::{NoLaunchTierReason, ProfileIdError, ProfileRejection, ResolveError};
use super::platform::parse_platform_tag;
use super::validation::{parse_arguments_json, validate_display_name};

/// Resolves the install plan for `host` from a signed listing.
///
/// Selects exactly one artifact for the host target, then resolves only the
/// launch profiles and publisher default that belong to that artifact.
pub fn resolve_install_plan(
    event: &nostr::Event,
    host: &PlatformTarget,
) -> Result<ResolveOutcome, ResolveError> {
    let game_coordinate = resolve_coordinate(event)?;
    let artifacts = ListingArtifacts::parse(event.tags.iter().map(nostr::Tag::as_slice))
        .map_err(|reason| ResolveError::NoFulfillment { reason })?;
    let selected = select_artifact(&artifacts, host)?;
    let package_format =
        selected
            .format
            .clone()
            .ok_or_else(|| ResolveError::UnsupportedPackageFormat {
                declared: selected.raw_format.clone(),
            })?;
    let (launch_profiles, discarded_profiles) =
        resolve_launch_profiles(event, &artifacts, &selected.id)?;
    let publisher_default_profile_id =
        resolve_publisher_default_profile_id(event, host, &launch_profiles);
    let sources = resolve_sources(event)?;

    Ok(ResolveOutcome {
        plan: ResolvedInstallPlan {
            game_coordinate,
            artifact: ResolvedArtifact {
                id: selected.id.clone(),
                digest: selected.digest.clone(),
                package_format,
                sources,
            },
            launch_profiles,
            publisher_default_profile_id,
            source_event_json: event.as_json(),
        },
        discarded_profiles,
    })
}

fn select_artifact<'a>(
    artifacts: &'a ListingArtifacts,
    host: &PlatformTarget,
) -> Result<&'a ListingArtifact, ResolveError> {
    artifacts.select(host).map_err(|error| match error {
        super::artifact::ArtifactSelectionError::Unsupported { declared, host } => {
            ResolveError::UnsupportedPlatform { declared, host }
        }
        super::artifact::ArtifactSelectionError::Ambiguous { host, artifact_ids } => {
            ResolveError::AmbiguousArtifact { host, artifact_ids }
        }
    })
}

fn resolve_publisher_default_profile_id(
    event: &nostr::Event,
    target: &PlatformTarget,
    launch_profiles: &[LaunchProfile],
) -> Option<ProfileId> {
    let target = PlatformTarget {
        os: super::platform::normalize_os(&target.os)?,
        arch: super::platform::normalize_arch(&target.arch)?,
    };
    let mut claims = Vec::new();
    for tag in matching_tags(event, "launch_default") {
        if tag.len() < 3 {
            // A target-less claim is malformed. It cannot be attributed to a
            // target, so it does not suppress this target's preference.
            continue;
        }
        let target_claim_count = tag
            .iter()
            .skip(2)
            .filter_map(|value| parse_platform_tag(value))
            .filter(|candidate| candidate == &target)
            .count();
        if target_claim_count == 0 {
            continue;
        }
        if target_claim_count > 1 {
            claims.push(None);
            continue;
        }
        // Only game profiles of the selected artifact are eligible here, so a
        // claim naming another artifact's profile is invalid for this target.
        let valid = tag
            .get(1)
            .and_then(|raw_profile_id| ProfileId::parse(raw_profile_id).ok())
            .filter(|profile_id| {
                launch_profiles.iter().any(|profile| {
                    &profile.id == profile_id && profile.launch_type == LaunchType::Game
                })
            });
        claims.push(valid);
    }
    let [claim] = claims.as_slice() else {
        return None;
    };
    claim.clone()
}

fn resolve_coordinate(event: &nostr::Event) -> Result<GameCoordinate, ResolveError> {
    if event.kind.as_u16() != 30_402 {
        return Err(ResolveError::MalformedCoordinate);
    }

    let d_tag = event
        .tags
        .identifier()
        .filter(|value| !value.is_empty())
        .ok_or(ResolveError::MalformedCoordinate)?;

    Ok(GameCoordinate {
        kind: event.kind.as_u16(),
        publisher_pubkey_hex: event.pubkey.to_hex(),
        d_tag: d_tag.to_owned(),
    })
}

fn resolve_launch_profiles(
    event: &nostr::Event,
    artifacts: &ListingArtifacts,
    selected: &ArtifactId,
) -> Result<(Vec<LaunchProfile>, Vec<DiscardedProfile>), ResolveError> {
    let launch_tags = matching_tags(event, "launch");
    if launch_tags.is_empty() {
        return Err(ResolveError::NoLaunchTier {
            reason: NoLaunchTierReason::DownloadOnly,
        });
    }
    let parsed = launch_tags
        .into_iter()
        .map(parse_launch_tag)
        .collect::<Vec<_>>();

    reject_duplicate_profile_ids(&parsed)?;

    let mut profiles = Vec::new();
    let mut discarded = Vec::new();
    let mut has_selected_profile = false;
    for parsed_profile in parsed {
        let belongs_to_selected = parsed_profile.valid_artifact_id.as_ref() == Some(selected);
        let known_artifact = parsed_profile
            .valid_artifact_id
            .as_ref()
            .is_some_and(|id| artifacts.by_id(id).is_some());
        if parsed_profile.valid_artifact_id.is_some() && known_artifact && !belongs_to_selected {
            // Another target's profile: neither eligible nor a local defect.
            continue;
        }
        let result = match parsed_profile.profile {
            Ok(_) if !known_artifact => Err(ProfileRejection::UnknownArtifact {
                artifact_id: parsed_profile.raw_artifact_id.clone().unwrap_or_default(),
            }),
            other => other,
        };
        if belongs_to_selected {
            has_selected_profile = true;
        }
        match result {
            Ok(profile) => profiles.push(profile),
            Err(reason) => discarded.push(DiscardedProfile {
                raw_profile_id: parsed_profile.raw_profile_id,
                reason,
            }),
        }
    }

    if !has_selected_profile {
        return Err(ResolveError::NoLaunchTier {
            reason: NoLaunchTierReason::MissingLaunchProfiles,
        });
    }
    if !profiles
        .iter()
        .any(|profile| profile.launch_type == LaunchType::Game)
    {
        return Err(ResolveError::NoLaunchTier {
            reason: NoLaunchTierReason::NoGameProfile,
        });
    }

    Ok((profiles, discarded))
}

/// Policy-neutral parse result for one raw positional `launch` tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedLaunchTag {
    /// The claimed ID exactly as supplied, including an invalid spelling.
    pub raw_profile_id: Option<String>,
    /// The validated ID used by callers for duplicate policy.
    pub valid_profile_id: Option<ProfileId>,
    /// The claimed artifact ID exactly as supplied.
    pub raw_artifact_id: Option<String>,
    /// The artifact ID when it is grammatically valid. Existence is checked by callers.
    pub valid_artifact_id: Option<ArtifactId>,
    /// The validated profile or its individual rejection reason.
    pub profile: Result<LaunchProfile, ProfileRejection>,
}

/// Parses one raw positional `launch` tag without applying discard or tier policy.
pub fn parse_launch_tag(tag: &[String]) -> ParsedLaunchTag {
    let raw_profile_id = tag.get(1).cloned();
    let valid_profile_id = raw_profile_id
        .as_deref()
        .and_then(|value| ProfileId::parse(value).ok());
    let raw_artifact_id = tag.get(7).cloned();
    let valid_artifact_id = raw_artifact_id
        .as_deref()
        .and_then(|value| ArtifactId::parse(value).ok());
    let profile = parse_launch_profile(tag, valid_profile_id.clone());

    ParsedLaunchTag {
        raw_profile_id,
        valid_profile_id,
        raw_artifact_id,
        valid_artifact_id,
        profile,
    }
}

/// Parses a launch profile after independently validating its claimed ID.
///
/// The eighth element (artifact ID) is required and grammar-checked here; whether
/// it names an artifact of the listing is a set-level check made by callers.
pub fn parse_launch_profile(
    tag: &[String],
    valid_profile_id: Option<ProfileId>,
) -> Result<LaunchProfile, ProfileRejection> {
    if tag.len() < 8 {
        return Err(ProfileRejection::MissingRequiredElement);
    }

    let id = valid_profile_id.ok_or(ProfileRejection::ProfileId(ProfileIdError::InvalidGrammar))?;
    let executable = RelativePath::parse(&tag[2]).map_err(ProfileRejection::Executable)?;
    let working_dir = WorkingDir::parse(&tag[3]).map_err(ProfileRejection::WorkingDir)?;
    let arguments = parse_arguments_json(&tag[4]).map_err(ProfileRejection::Arguments)?;
    let launch_type = parse_launch_type(&tag[5]);
    validate_display_name(&tag[6]).map_err(ProfileRejection::DisplayName)?;
    ArtifactId::parse(&tag[7]).map_err(ProfileRejection::ArtifactId)?;

    Ok(LaunchProfile {
        id,
        display_name: tag[6].clone(),
        executable,
        working_dir,
        arguments,
        launch_type,
    })
}

fn reject_duplicate_profile_ids(parsed: &[ParsedLaunchTag]) -> Result<(), ResolveError> {
    let mut seen = HashSet::new();
    for id in parsed
        .iter()
        .filter_map(|profile| profile.valid_profile_id.as_ref())
    {
        if !seen.insert(id.as_str()) {
            return Err(ResolveError::NoLaunchTier {
                reason: NoLaunchTierReason::DuplicateProfileId {
                    profile_id: id.as_str().to_owned(),
                },
            });
        }
    }

    Ok(())
}

/// Maps a declared launch type, treating unknown values as [`LaunchType::Tool`].
pub fn parse_launch_type(value: &str) -> LaunchType {
    match value {
        "game" => LaunchType::Game,
        "config" => LaunchType::Config,
        "server" => LaunchType::Server,
        "editor" => LaunchType::Editor,
        "tool" => LaunchType::Tool,
        _ => LaunchType::Tool,
    }
}

fn resolve_sources(event: &nostr::Event) -> Result<Vec<ArtifactSource>, ResolveError> {
    let sources = matching_tags(event, "server")
        .into_iter()
        .filter_map(|tag| tag.get(1))
        .map(|base_url| ArtifactSource::Adp {
            base_url: base_url.clone(),
        })
        .collect::<Vec<_>>();

    if sources.is_empty() {
        return Err(ResolveError::NoSource);
    }

    Ok(sources)
}

fn matching_tags<'a>(event: &'a nostr::Event, name: &str) -> Vec<&'a [String]> {
    event
        .tags
        .iter()
        .map(nostr::Tag::as_slice)
        .filter(move |tag| tag.first().is_some_and(|value| value == name))
        .collect()
}

#[cfg(test)]
mod tests {
    use nostr::{Event, EventBuilder, JsonUtil, Keys, Kind, Tag};

    use super::resolve_install_plan;
    use crate::distribution::{
        ArtifactSetError, LaunchType, NoLaunchTierReason, PackageFormat, PathError, PlatformTarget,
        ProfileId, ProfileRejection, ResolveError,
    };

    type RawTag = Vec<String>;

    fn linux_digest() -> String {
        "a".repeat(64)
    }

    fn windows_digest() -> String {
        "b".repeat(64)
    }

    #[test]
    fn case_01_three_valid_profiles_with_one_game_are_all_resolved() {
        let mut tags = base_tags();
        tags.push(launch_tag(
            "config",
            "Config.exe",
            ".",
            "[]",
            "config",
            "Configure",
        ));
        tags.push(launch_tag(
            "server",
            "Server.exe",
            ".",
            "[]",
            "server",
            "Host",
        ));

        let event = signed_event(tags);
        let outcome = resolve_install_plan(&event, &linux_host()).expect("listing resolves");

        assert_eq!(outcome.plan.artifact.id.as_str(), "linux");
        assert_eq!(outcome.plan.artifact.digest.as_str(), linux_digest());
        assert_eq!(outcome.plan.launch_profiles.len(), 3);
        assert_eq!(outcome.plan.publisher_default_profile_id, None);
        assert!(outcome.discarded_profiles.is_empty());
        assert_eq!(
            outcome
                .plan
                .launch_profiles
                .iter()
                .filter(|profile| profile.launch_type == LaunchType::Game)
                .count(),
            1
        );

        let decoded = Event::from_json(&outcome.plan.source_event_json).expect("event JSON parses");
        assert_eq!(decoded, event);
        assert!(decoded.verify().is_ok());
    }

    #[test]
    fn each_host_resolves_its_own_artifact_profiles_and_default() {
        let tags = two_artifact_tags();
        let linux = resolve_install_plan(&signed_event(tags.clone()), &linux_host())
            .expect("linux resolves");
        let windows =
            resolve_install_plan(&signed_event(tags), &windows_host()).expect("windows resolves");

        assert_eq!(linux.plan.artifact.id.as_str(), "linux");
        assert_eq!(linux.plan.artifact.package_format, PackageFormat::TarZstd);
        assert_eq!(
            linux
                .plan
                .launch_profiles
                .iter()
                .map(|profile| profile.id.as_str())
                .collect::<Vec<_>>(),
            vec!["play-linux"]
        );
        assert_eq!(
            linux
                .plan
                .publisher_default_profile_id
                .as_ref()
                .map(ProfileId::as_str),
            Some("play-linux")
        );

        assert_eq!(windows.plan.artifact.id.as_str(), "win");
        assert_eq!(windows.plan.artifact.digest.as_str(), windows_digest());
        assert_eq!(windows.plan.artifact.package_format, PackageFormat::Zip);
        assert_eq!(
            windows
                .plan
                .launch_profiles
                .iter()
                .map(|profile| profile.id.as_str())
                .collect::<Vec<_>>(),
            vec!["play-win", "config-win"]
        );
        assert_eq!(
            windows
                .plan
                .publisher_default_profile_id
                .as_ref()
                .map(ProfileId::as_str),
            Some("play-win")
        );
        assert!(windows.discarded_profiles.is_empty());
    }

    #[test]
    fn default_naming_another_artifacts_profile_is_ignored_for_this_target() {
        let mut tags = two_artifact_tags();
        remove_tags(&mut tags, "launch_default");
        tags.push(raw_tag(&["launch_default", "play-win", "linux-x86_64"]));

        let outcome =
            resolve_install_plan(&signed_event(tags), &linux_host()).expect("launch tier survives");
        assert_eq!(outcome.plan.publisher_default_profile_id, None);
    }

    #[test]
    fn invalid_profiles_of_another_artifact_are_not_local_defects() {
        let mut tags = two_artifact_tags();
        tags.push(launch_tag_for(
            "broken-win",
            "../x",
            ".",
            "[]",
            "tool",
            "Broken",
            "win",
        ));

        let linux = resolve_install_plan(&signed_event(tags.clone()), &linux_host())
            .expect("linux resolves");
        assert!(linux.discarded_profiles.is_empty());

        let windows =
            resolve_install_plan(&signed_event(tags), &windows_host()).expect("windows resolves");
        assert_eq!(windows.discarded_profiles.len(), 1);
    }

    #[test]
    fn profile_naming_an_unknown_artifact_is_discarded() {
        let mut tags = base_tags();
        tags.push(launch_tag_for(
            "ghost", "Ghost", ".", "[]", "game", "Ghost", "mac",
        ));

        let outcome =
            resolve_install_plan(&signed_event(tags), &linux_host()).expect("tier survives");
        assert_eq!(outcome.plan.launch_profiles.len(), 1);
        assert_eq!(
            outcome.discarded_profiles[0].reason,
            ProfileRejection::UnknownArtifact {
                artifact_id: "mac".to_owned()
            }
        );
    }

    #[test]
    fn launch_tags_only_for_other_artifacts_are_missing_launch_profiles() {
        let mut tags = two_artifact_tags();
        tags.retain(|tag| !(tag[0] == "launch" && tag[7] == "linux"));

        assert_eq!(
            resolve_install_plan(&signed_event(tags), &linux_host()).unwrap_err(),
            ResolveError::NoLaunchTier {
                reason: NoLaunchTierReason::MissingLaunchProfiles,
            }
        );
    }

    #[test]
    fn overlapping_artifacts_are_ambiguous_for_the_shared_target() {
        let mut tags = base_tags();
        tags.push(raw_tag(&[
            "artifact",
            "linux2",
            &"c".repeat(64),
            "zip",
            "linux-x86_64",
        ]));

        assert_eq!(
            resolve_install_plan(&signed_event(tags), &linux_host()).unwrap_err(),
            ResolveError::AmbiguousArtifact {
                host: linux_host(),
                artifact_ids: vec!["linux".to_owned(), "linux2".to_owned()],
            }
        );
    }

    #[test]
    fn artifact_set_defects_remove_fulfillment() {
        let mut duplicate_id = base_tags();
        duplicate_id.push(raw_tag(&[
            "artifact",
            "linux",
            "bad",
            "zip",
            "linux-aarch64",
        ]));
        assert_eq!(
            resolve_install_plan(&signed_event(duplicate_id), &linux_host()).unwrap_err(),
            ResolveError::NoFulfillment {
                reason: ArtifactSetError::DuplicateArtifactId {
                    artifact_id: "linux".to_owned()
                },
            }
        );

        let mut duplicate_digest = base_tags();
        duplicate_digest.push(raw_tag(&[
            "artifact",
            "arm",
            &linux_digest(),
            "zip",
            "linux-aarch64",
        ]));
        assert_eq!(
            resolve_install_plan(&signed_event(duplicate_digest), &linux_host()).unwrap_err(),
            ResolveError::NoFulfillment {
                reason: ArtifactSetError::DuplicateDigest {
                    digest: linux_digest()
                },
            }
        );

        let mut none = base_tags();
        remove_tags(&mut none, "artifact");
        assert_eq!(
            resolve_install_plan(&signed_event(none), &linux_host()).unwrap_err(),
            ResolveError::NoFulfillment {
                reason: ArtifactSetError::NoArtifact,
            }
        );
    }

    #[test]
    fn legacy_file_hash_and_package_tags_are_not_an_artifact() {
        let tags = vec![
            raw_tag(&["d", "game"]),
            vec!["file_hash".to_owned(), linux_digest()],
            raw_tag(&["package", "zip"]),
            raw_tag(&["platform", "linux-x86_64"]),
            raw_tag(&["launch", "default", "Game", ".", "[]", "game", "Play"]),
            raw_tag(&["server", "https://dist.example.com"]),
        ];
        assert_eq!(
            resolve_install_plan(&signed_event(tags), &linux_host()).unwrap_err(),
            ResolveError::NoFulfillment {
                reason: ArtifactSetError::NoArtifact,
            }
        );
    }

    #[test]
    fn unknown_artifact_format_is_unsupported_package() {
        let mut tags = base_tags();
        find_tag_mut(&mut tags, "artifact")[3] = "rar".to_owned();
        assert_eq!(
            resolve_install_plan(&signed_event(tags), &linux_host()).unwrap_err(),
            ResolveError::UnsupportedPackageFormat {
                declared: "rar".to_owned()
            }
        );
    }

    #[test]
    fn case_02_invalid_profile_path_is_discarded_without_failing_tier() {
        let mut tags = base_tags();
        tags.push(launch_tag(
            "broken",
            "../escape",
            ".",
            "[]",
            "config",
            "Broken",
        ));

        let outcome =
            resolve_install_plan(&signed_event(tags), &linux_host()).expect("tier survives");

        assert_eq!(outcome.plan.launch_profiles.len(), 1);
        assert_eq!(outcome.discarded_profiles.len(), 1);
        assert_eq!(
            outcome.discarded_profiles[0].raw_profile_id.as_deref(),
            Some("broken")
        );
        assert_eq!(
            outcome.discarded_profiles[0].reason,
            ProfileRejection::Executable(PathError::Rule2ParentSegment)
        );
    }

    #[test]
    fn case_03_duplicate_valid_profile_ids_fail_the_launch_tier() {
        let mut tags = base_tags();
        tags.push(launch_tag(
            "default",
            "Config.exe",
            ".",
            "[]",
            "config",
            "Configure",
        ));

        assert_duplicate_default(resolve_install_plan(&signed_event(tags), &linux_host()));
    }

    #[test]
    fn case_04_duplicate_valid_id_fails_even_when_one_profile_is_otherwise_invalid() {
        let mut tags = base_tags();
        tags.push(launch_tag(
            "default",
            "../escape",
            ".",
            "[]",
            "config",
            "Broken",
        ));

        assert_duplicate_default(resolve_install_plan(&signed_event(tags), &linux_host()));
    }

    #[test]
    fn duplicate_profile_ids_across_artifacts_fail_the_launch_tier() {
        let mut tags = two_artifact_tags();
        tags.push(launch_tag_for(
            "default", "Game.exe", ".", "[]", "game", "Play", "win",
        ));
        tags.push(launch_tag_for(
            "default", "Game", ".", "[]", "game", "Play", "linux",
        ));

        assert_duplicate_default(resolve_install_plan(&signed_event(tags), &linux_host()));
    }

    #[test]
    fn case_05_config_only_listing_has_no_launch_tier() {
        let mut tags = base_tags();
        find_tag_mut(&mut tags, "launch")[5] = "config".to_owned();

        assert_eq!(
            resolve_install_plan(&signed_event(tags), &linux_host()).unwrap_err(),
            ResolveError::NoLaunchTier {
                reason: NoLaunchTierReason::NoGameProfile,
            }
        );
    }

    #[test]
    fn artifact_without_launch_tags_is_download_only() {
        let mut tags = base_tags();
        remove_tags(&mut tags, "launch");

        assert_eq!(
            resolve_install_plan(&signed_event(tags), &linux_host()).unwrap_err(),
            ResolveError::NoLaunchTier {
                reason: NoLaunchTierReason::DownloadOnly,
            }
        );
    }

    #[test]
    fn case_06_unknown_launch_type_becomes_tool_without_discard() {
        let mut tags = base_tags();
        tags.push(launch_tag(
            "mystery",
            "Tool.exe",
            ".",
            "[]",
            "future-type",
            "Mystery",
        ));

        let outcome =
            resolve_install_plan(&signed_event(tags), &linux_host()).expect("listing resolves");
        let mystery = outcome
            .plan
            .launch_profiles
            .iter()
            .find(|profile| profile.id.as_str() == "mystery")
            .expect("unknown profile retained");

        assert_eq!(mystery.launch_type, LaunchType::Tool);
        assert!(outcome.discarded_profiles.is_empty());
    }

    #[test]
    fn case_07_ninth_tag_element_is_ignored() {
        let mut tags = base_tags();
        find_tag_mut(&mut tags, "launch").push("future-extension".to_owned());

        let outcome =
            resolve_install_plan(&signed_event(tags), &linux_host()).expect("listing resolves");

        assert_eq!(outcome.plan.launch_profiles.len(), 1);
        assert!(outcome.discarded_profiles.is_empty());
    }

    #[test]
    fn case_08_seven_element_launch_tag_without_artifact_is_discarded() {
        let mut tags = base_tags();
        tags.push(raw_tag(&[
            "launch", "short", "Tool.exe", ".", "[]", "config", "Short",
        ]));

        let outcome =
            resolve_install_plan(&signed_event(tags), &linux_host()).expect("tier survives");

        assert_eq!(outcome.discarded_profiles.len(), 1);
        assert_eq!(
            outcome.discarded_profiles[0].raw_profile_id.as_deref(),
            Some("short")
        );
        assert_eq!(
            outcome.discarded_profiles[0].reason,
            ProfileRejection::MissingRequiredElement
        );
    }

    #[test]
    fn case_10_missing_platform_tag_is_unsupported() {
        let mut tags = base_tags();
        remove_tags(&mut tags, "platform");
        let host = linux_host();

        assert_eq!(
            resolve_install_plan(&signed_event(tags), &host).unwrap_err(),
            ResolveError::UnsupportedPlatform {
                declared: Vec::new(),
                host,
            }
        );
    }

    #[test]
    fn case_11_declared_platform_without_host_match_is_unsupported() {
        let mut tags = base_tags();
        find_tag_mut(&mut tags, "platform")[1] = "macos-aarch64".to_owned();
        find_tag_mut(&mut tags, "artifact")[4] = "macos-aarch64".to_owned();
        let host = linux_host();

        assert_eq!(
            resolve_install_plan(&signed_event(tags), &host).unwrap_err(),
            ResolveError::UnsupportedPlatform {
                declared: vec!["macos-aarch64".to_owned()],
                host,
            }
        );
    }

    #[test]
    fn case_12_windows_x64_alias_matches_x86_64_host() {
        let mut tags = base_tags();
        find_tag_mut(&mut tags, "platform")[1] = "windows-x64".to_owned();
        find_tag_mut(&mut tags, "artifact")[4] = "WIN64-amd64".to_owned();

        assert!(resolve_install_plan(&signed_event(tags), &windows_host()).is_ok());
    }

    #[test]
    fn case_13_unknown_platform_is_unsupported_not_a_parse_error() {
        let mut tags = base_tags();
        find_tag_mut(&mut tags, "platform")[1] = "freebsd-riscv64".to_owned();
        find_tag_mut(&mut tags, "artifact")[4] = "freebsd-riscv64".to_owned();
        let host = linux_host();

        assert_eq!(
            resolve_install_plan(&signed_event(tags), &host).unwrap_err(),
            ResolveError::UnsupportedPlatform {
                declared: vec!["freebsd-riscv64".to_owned()],
                host,
            }
        );
    }

    #[test]
    fn case_14_dot_executable_is_discarded_while_another_game_keeps_tier_alive() {
        let mut tags = base_tags();
        tags.push(launch_tag("broken", ".", ".", "[]", "game", "Broken"));

        let outcome =
            resolve_install_plan(&signed_event(tags), &linux_host()).expect("tier survives");

        assert_eq!(outcome.plan.launch_profiles.len(), 1);
        assert_eq!(outcome.discarded_profiles.len(), 1);
        assert_eq!(
            outcome.discarded_profiles[0].reason,
            ProfileRejection::Executable(PathError::Rule6EmptyOrDotSegment)
        );
    }

    #[test]
    fn case_15_dot_working_directory_is_a_valid_root() {
        let outcome = resolve_install_plan(&signed_event(base_tags()), &linux_host())
            .expect("listing resolves");

        assert_eq!(outcome.plan.launch_profiles.len(), 1);
        assert!(outcome.plan.launch_profiles[0].working_dir.is_root());
    }

    #[test]
    fn publisher_default_resolves_only_for_one_well_formed_game_reference() {
        let mut valid = base_tags();
        valid.push(raw_tag(&["launch_default", "default", "linux-x86_64"]));
        let outcome = resolve_install_plan(&signed_event(valid), &linux_host())
            .expect("valid publisher default resolves");
        assert_eq!(
            outcome
                .plan
                .publisher_default_profile_id
                .as_ref()
                .map(ProfileId::as_str),
            Some("default")
        );

        let malformed_defaults = [
            vec![raw_tag(&["launch_default"])],
            vec![raw_tag(&["launch_default", "default"])],
            vec![raw_tag(&["launch_default", "Bad", "linux-x86_64"])],
            vec![
                raw_tag(&["launch_default", "default", "linux-x86_64"]),
                raw_tag(&["launch_default", "default", "linux-x86_64"]),
            ],
            vec![raw_tag(&["launch_default", "missing", "linux-x86_64"])],
        ];
        for launch_defaults in malformed_defaults {
            let mut tags = base_tags();
            tags.extend(launch_defaults);
            let outcome = resolve_install_plan(&signed_event(tags), &linux_host())
                .expect("invalid preference does not suppress launch tier");
            assert_eq!(outcome.plan.publisher_default_profile_id, None);
            assert_eq!(outcome.plan.launch_profiles.len(), 1);
        }

        let mut non_game = base_tags();
        non_game.push(launch_tag(
            "configure",
            "Config.exe",
            ".",
            "[]",
            "config",
            "Configure",
        ));
        non_game.push(raw_tag(&["launch_default", "configure", "linux-x86_64"]));
        let outcome = resolve_install_plan(&signed_event(non_game), &linux_host())
            .expect("non-game preference does not suppress launch tier");
        assert_eq!(outcome.plan.publisher_default_profile_id, None);
        assert_eq!(outcome.plan.launch_profiles.len(), 2);
    }

    #[test]
    fn scoped_publisher_defaults_match_the_full_normalized_target() {
        let mut tags = base_tags();
        tags.push(raw_tag(&["platform", "linux-aarch64"]));
        find_tag_mut(&mut tags, "artifact").push("linux-aarch64".to_owned());
        tags.push(launch_tag(
            "arm-play",
            "bin/arm-game",
            ".",
            "[]",
            "game",
            "Play ARM",
        ));
        tags.extend([
            raw_tag(&["launch_default", "default", "LINUX-amd64"]),
            raw_tag(&["launch_default", "arm-play", "linux-arm64"]),
        ]);

        let x86 = resolve_install_plan(&signed_event(tags.clone()), &linux_host())
            .expect("x86 target resolves");
        assert_eq!(
            x86.plan
                .publisher_default_profile_id
                .as_ref()
                .map(ProfileId::as_str),
            Some("default")
        );
        let arm = resolve_install_plan(
            &signed_event(tags),
            &PlatformTarget {
                os: "linux".to_owned(),
                arch: "aarch64".to_owned(),
            },
        )
        .expect("ARM target resolves");
        assert_eq!(
            arm.plan
                .publisher_default_profile_id
                .as_ref()
                .map(ProfileId::as_str),
            Some("arm-play")
        );
    }

    #[test]
    fn defects_for_other_targets_do_not_suppress_current_target_default() {
        let mut tags = base_tags();
        tags.extend([
            raw_tag(&["launch_default", "default", "linux-x86_64"]),
            raw_tag(&["launch_default", "missing", "linux-aarch64"]),
            raw_tag(&["launch_default", "Bad", "unknown-target"]),
            raw_tag(&["launch_default", "default"]),
        ]);

        let outcome = resolve_install_plan(&signed_event(tags), &linux_host())
            .expect("launch tier survives unrelated defects");
        assert_eq!(
            outcome
                .plan
                .publisher_default_profile_id
                .as_ref()
                .map(ProfileId::as_str),
            Some("default")
        );
    }

    #[test]
    fn duplicate_or_malformed_current_target_claim_resolves_to_none() {
        for extra in [
            raw_tag(&["launch_default", "default", "linux-x86_64"]),
            raw_tag(&["launch_default", "missing", "linux-x86_64"]),
            raw_tag(&["launch_default", "default", "linux-x86_64", "linux-amd64"]),
        ] {
            let mut tags = base_tags();
            tags.push(raw_tag(&["launch_default", "default", "linux-x86_64"]));
            tags.push(extra);
            let outcome = resolve_install_plan(&signed_event(tags), &linux_host())
                .expect("default defects do not suppress the launch tier");
            assert_eq!(outcome.plan.publisher_default_profile_id, None);
        }
    }

    fn assert_duplicate_default(result: Result<crate::distribution::ResolveOutcome, ResolveError>) {
        assert_eq!(
            result.unwrap_err(),
            ResolveError::NoLaunchTier {
                reason: NoLaunchTierReason::DuplicateProfileId {
                    profile_id: "default".to_owned(),
                },
            }
        );
    }

    fn base_tags() -> Vec<RawTag> {
        vec![
            raw_tag(&["d", "game"]),
            raw_tag(&["platform", "linux-x86_64"]),
            raw_tag(&["artifact", "linux", &linux_digest(), "zip", "linux-x86_64"]),
            launch_tag("default", "bin/Game.exe", ".", "[]", "game", "Play"),
            raw_tag(&["server", "https://dist.example.com"]),
        ]
    }

    fn two_artifact_tags() -> Vec<RawTag> {
        vec![
            raw_tag(&["d", "game"]),
            raw_tag(&["platform", "windows-x86_64"]),
            raw_tag(&["platform", "linux-x86_64"]),
            raw_tag(&[
                "artifact",
                "win",
                &windows_digest(),
                "zip",
                "windows-x86_64",
            ]),
            raw_tag(&[
                "artifact",
                "linux",
                &linux_digest(),
                "tar.zst",
                "linux-x86_64",
            ]),
            launch_tag_for("play-win", "Game.exe", ".", "[]", "game", "Play", "win"),
            launch_tag_for(
                "config-win",
                "Config.exe",
                ".",
                "[]",
                "config",
                "Configure",
                "win",
            ),
            launch_tag_for(
                "play-linux",
                "Game.x86_64",
                ".",
                "[]",
                "game",
                "Play",
                "linux",
            ),
            raw_tag(&["launch_default", "play-win", "windows-x86_64"]),
            raw_tag(&["launch_default", "play-linux", "linux-x86_64"]),
            raw_tag(&["server", "https://dist.example.com"]),
        ]
    }

    fn launch_tag(
        id: &str,
        executable: &str,
        working_dir: &str,
        arguments: &str,
        launch_type: &str,
        display_name: &str,
    ) -> RawTag {
        launch_tag_for(
            id,
            executable,
            working_dir,
            arguments,
            launch_type,
            display_name,
            "linux",
        )
    }

    fn launch_tag_for(
        id: &str,
        executable: &str,
        working_dir: &str,
        arguments: &str,
        launch_type: &str,
        display_name: &str,
        artifact_id: &str,
    ) -> RawTag {
        raw_tag(&[
            "launch",
            id,
            executable,
            working_dir,
            arguments,
            launch_type,
            display_name,
            artifact_id,
        ])
    }

    fn raw_tag(values: &[&str]) -> RawTag {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn signed_event(tags: Vec<RawTag>) -> Event {
        let parsed_tags = tags
            .into_iter()
            .map(|values| Tag::parse(values).expect("fixture tag parses"));

        EventBuilder::new(Kind::Custom(30_402), "listing")
            .tags(parsed_tags)
            .sign_with_keys(&Keys::generate())
            .expect("fixture event signs")
    }

    fn linux_host() -> PlatformTarget {
        PlatformTarget {
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
        }
    }

    fn windows_host() -> PlatformTarget {
        PlatformTarget {
            os: "windows".to_owned(),
            arch: "x86_64".to_owned(),
        }
    }

    fn find_tag_mut<'a>(tags: &'a mut [RawTag], name: &str) -> &'a mut RawTag {
        tags.iter_mut()
            .find(|tag| tag.first().is_some_and(|value| value == name))
            .expect("fixture tag exists")
    }

    fn remove_tags(tags: &mut Vec<RawTag>, name: &str) {
        tags.retain(|tag| !tag.first().is_some_and(|value| value == name));
    }
}
