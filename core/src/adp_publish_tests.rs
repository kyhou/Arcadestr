use nostr::{EventBuilder, Keys, Kind, PublicKey, Tag};

use super::*;

/// A named mutation of the complete final tag set and the error it must produce.
type FinalTagCase = (Box<dyn Fn(&mut Vec<Vec<String>>)>, AdpPublishError);
use crate::adp_publish_contract::{AuthoritativeAdpEditDefect as Defect, AuthoritativeAdpEditTag};
use crate::distribution::{LaunchProfile, RelativePath, WorkingDir};

const LINUX_DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WINDOWS_DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn target(os: &str, arch: &str) -> PlatformTarget {
    PlatformTarget {
        os: os.to_owned(),
        arch: arch.to_owned(),
    }
}

fn linux() -> PlatformTarget {
    target("linux", "x86_64")
}

fn windows() -> PlatformTarget {
    target("windows", "x86_64")
}

fn artifact_id(value: &str) -> ArtifactId {
    ArtifactId::parse(value).expect("valid artifact ID")
}

fn profile_id(value: &str) -> ProfileId {
    ProfileId::parse(value).expect("valid profile ID")
}

fn artifact(
    id: &str,
    digest: &str,
    format: PackageFormat,
    targets: Vec<PlatformTarget>,
) -> AdpArtifactInput {
    AdpArtifactInput {
        id: artifact_id(id),
        digest: digest.to_owned(),
        format,
        targets,
    }
}

fn two_artifacts() -> Vec<AdpArtifactInput> {
    vec![
        artifact("win", WINDOWS_DIGEST, PackageFormat::Zip, vec![windows()]),
        artifact("linux", LINUX_DIGEST, PackageFormat::TarZstd, vec![linux()]),
    ]
}

fn profile(id: &str, executable: &str, launch_type: LaunchType) -> LaunchProfile {
    LaunchProfile {
        id: profile_id(id),
        display_name: "Play".to_owned(),
        executable: RelativePath::parse(executable).expect("valid executable"),
        working_dir: WorkingDir::parse(".").expect("valid working directory"),
        arguments: Vec::new(),
        launch_type,
    }
}

fn entry(artifact: &str, profile: LaunchProfile) -> PublisherLaunchProfile {
    PublisherLaunchProfile {
        artifact_id: artifact_id(artifact),
        profile,
    }
}

fn default(profile: &str, targets: Vec<PlatformTarget>) -> PublisherLaunchDefault {
    PublisherLaunchDefault {
        profile_id: profile_id(profile),
        targets,
    }
}

fn two_artifact_tier() -> AdpLaunchTierInput {
    AdpLaunchTierInput {
        launch_profiles: vec![
            entry("win", profile("play-win", "Game.exe", LaunchType::Game)),
            entry(
                "win",
                profile("config-win", "Config.exe", LaunchType::Config),
            ),
            entry(
                "linux",
                profile("play-linux", "Game.x86_64", LaunchType::Game),
            ),
        ],
        publisher_defaults: vec![
            default("play-win", vec![windows()]),
            default("play-linux", vec![linux()]),
        ],
    }
}

fn listing_input() -> AdpListingInput {
    AdpListingInput {
        d_tag: "game".to_owned(),
        title: "Game".to_owned(),
        description: "Description".to_owned(),
        price_sats: 0,
        lud16: None,
        tags: Vec::new(),
        images: Vec::new(),
        servers: vec!["https://dist.example.com".to_owned()],
        artifacts: two_artifacts(),
        version: Some("1.0.0".to_owned()),
        fulfillment_authorizations: Vec::new(),
        acquisition: AcquisitionPolicy::Gated,
        platforms: Vec::new(),
        campaigns: Vec::new(),
        nip94_event_id: None,
        preserved_tags: Vec::new(),
    }
}

fn buy_only_input() -> AdpListingInput {
    AdpListingInput {
        servers: Vec::new(),
        artifacts: Vec::new(),
        version: None,
        ..listing_input()
    }
}

fn build(
    input: &AdpListingInput,
    launch_tier: Option<&AdpLaunchTierInput>,
) -> Result<nostr::Event, AdpPublishError> {
    build_adp_listing_event_builder(AdpListingPublishInput {
        listing: input,
        launch_tier,
    })
    .map(|builder| {
        builder
            .sign_with_keys(&Keys::generate())
            .expect("listing signs")
    })
}

fn named(event: &nostr::Event, name: &str) -> Vec<Vec<String>> {
    event
        .tags
        .iter()
        .map(|tag| tag.as_slice().to_vec())
        .filter(|values| values.first().is_some_and(|value| value == name))
        .collect()
}

fn raw(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn unsigned(tags: Vec<Vec<String>>) -> nostr::UnsignedEvent {
    let pubkey =
        PublicKey::from_hex("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            .expect("valid pubkey");
    EventBuilder::new(Kind::Custom(30402), "listing")
        .tags(
            tags.into_iter()
                .map(|values| Tag::parse(values).expect("tag parses")),
        )
        .build(pubkey)
}

fn signed(tags: Vec<Vec<String>>) -> nostr::Event {
    EventBuilder::new(Kind::Custom(30402), "listing")
        .tags(
            tags.into_iter()
                .map(|values| Tag::parse(values).expect("tag parses")),
        )
        .sign_with_keys(&Keys::generate())
        .expect("event signs")
}

fn complete_final_tags() -> Vec<Vec<String>> {
    vec![
        raw(&["d", "game"]),
        raw(&["platform", "windows-x86_64"]),
        raw(&["platform", "linux-x86_64"]),
        raw(&["artifact", "win", WINDOWS_DIGEST, "zip", "windows-x86_64"]),
        raw(&["artifact", "linux", LINUX_DIGEST, "tar.zst", "linux-x86_64"]),
        raw(&[
            "launch", "play-win", "Game.exe", ".", "[]", "game", "Play", "win",
        ]),
        raw(&[
            "launch",
            "play-linux",
            "Game.x86_64",
            ".",
            "[]",
            "game",
            "Play",
            "linux",
        ]),
        raw(&["launch_default", "play-win", "windows-x86_64"]),
        raw(&["launch_default", "play-linux", "linux-x86_64"]),
    ]
}

fn replace_tag(tags: &mut [Vec<String>], index: usize, values: &[&str]) {
    tags[index] = raw(values);
}

// --- Builder ---------------------------------------------------------------

#[test]
fn two_artifact_listing_emits_platforms_artifacts_scoped_launches_and_defaults() {
    let event = build(&listing_input(), Some(&two_artifact_tier())).expect("listing builds");

    assert_eq!(
        named(&event, "platform"),
        vec![
            raw(&["platform", "windows-x86_64"]),
            raw(&["platform", "linux-x86_64"])
        ]
    );
    assert_eq!(
        named(&event, "artifact"),
        vec![
            raw(&["artifact", "win", WINDOWS_DIGEST, "zip", "windows-x86_64"]),
            raw(&["artifact", "linux", LINUX_DIGEST, "tar.zst", "linux-x86_64"]),
        ]
    );
    assert_eq!(
        named(&event, "launch")
            .iter()
            .map(|tag| (tag[1].clone(), tag[7].clone()))
            .collect::<Vec<_>>(),
        vec![
            ("play-win".to_owned(), "win".to_owned()),
            ("config-win".to_owned(), "win".to_owned()),
            ("play-linux".to_owned(), "linux".to_owned()),
        ]
    );
    assert_eq!(
        named(&event, "launch_default"),
        vec![
            raw(&["launch_default", "play-win", "windows-x86_64"]),
            raw(&["launch_default", "play-linux", "linux-x86_64"]),
        ]
    );
    assert!(named(&event, "file_hash").is_empty());
    assert!(named(&event, "package").is_empty());

    let unsigned_event = unsigned(
        event
            .tags
            .iter()
            .map(|tag| tag.as_slice().to_vec())
            .collect(),
    );
    validate_adp_listing_unsigned_event(&unsigned_event)
        .expect("builder output passes final validation");
}

#[test]
fn single_artifact_listing_uses_scoped_default() {
    let mut input = listing_input();
    input.artifacts = vec![artifact(
        "linux",
        LINUX_DIGEST,
        PackageFormat::Zip,
        vec![linux()],
    )];
    let tier = AdpLaunchTierInput {
        launch_profiles: vec![entry("linux", profile("play", "Game", LaunchType::Game))],
        publisher_defaults: vec![default("play", vec![linux()])],
    };
    let event = build(&input, Some(&tier)).expect("single artifact builds");
    assert_eq!(
        named(&event, "launch_default"),
        vec![raw(&["launch_default", "play", "linux-x86_64"])]
    );
}

#[test]
fn download_only_listing_has_artifacts_without_launch_tags() {
    let event = build(&listing_input(), None).expect("download-only builds");
    assert_eq!(named(&event, "artifact").len(), 2);
    assert!(named(&event, "launch").is_empty());
    let unsigned_event = unsigned(
        event
            .tags
            .iter()
            .map(|tag| tag.as_slice().to_vec())
            .collect(),
    );
    validate_adp_listing_unsigned_event(&unsigned_event).expect("download-only passes");
}

#[test]
fn buy_only_listing_emits_no_fulfillment_tags() {
    let mut input = buy_only_input();
    input.price_sats = 2100;
    input.lud16 = Some("studio@example.com".to_owned());
    input.platforms = vec!["linux-x86_64".to_owned()];
    let event = build(&input, None).expect("buy-only builds");
    assert!(named(&event, "server").is_empty());
    assert!(named(&event, "artifact").is_empty());
    assert!(named(&event, "version").is_empty());
    assert_eq!(
        named(&event, "platform"),
        vec![raw(&["platform", "linux-x86_64"])]
    );
}

#[test]
fn artifact_set_invariants_are_enforced_by_the_builder() {
    let mut input = listing_input();
    input.artifacts[1].id = artifact_id("win");
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::DuplicateArtifactId {
            artifact_id: artifact_id("win")
        }
    );

    let mut input = listing_input();
    input.artifacts[1].digest = WINDOWS_DIGEST.to_owned();
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::DuplicateArtifactDigest {
            digest: WINDOWS_DIGEST.to_owned()
        }
    );

    let mut input = listing_input();
    input.artifacts[1].targets = vec![windows()];
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::OverlappingArtifactTarget { target: windows() }
    );

    let mut input = listing_input();
    input.artifacts[0].targets.clear();
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::EmptyArtifactTargets {
            artifact_id: artifact_id("win")
        }
    );

    let mut input = listing_input();
    input.artifacts[0].digest = WINDOWS_DIGEST.to_uppercase();
    assert!(matches!(
        build(&input, None).unwrap_err(),
        AdpPublishError::MalformedArtifact { .. }
    ));

    let mut input = listing_input();
    input.artifacts[0].targets = vec![target("freebsd", "x86_64")];
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::UnsupportedPlatformOs {
            os: "freebsd".to_owned()
        }
    );
}

#[test]
fn informational_platforms_must_match_artifact_targets() {
    let mut input = listing_input();
    input.platforms = vec!["windows-x86_64".to_owned(), "linux-x86_64".to_owned()];
    assert!(build(&input, None).is_ok());

    input.platforms = vec!["windows-x86_64".to_owned()];
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::UndeclaredArtifactTarget { target: linux() }
    );

    input.platforms = vec![
        "windows-x86_64".to_owned(),
        "linux-x86_64".to_owned(),
        "macos-aarch64".to_owned(),
    ];
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::UncoveredPlatformTarget {
            target: target("macos", "aarch64")
        }
    );
}

#[test]
fn launch_tier_requires_artifacts_and_fulfillment() {
    let input = buy_only_input();
    assert_eq!(
        build(&input, Some(&two_artifact_tier())).unwrap_err(),
        AdpPublishError::IncompleteFulfillmentTier {
            missing: "server, artifact, version".to_owned()
        }
    );

    let mut input = listing_input();
    input.version = None;
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::IncompleteFulfillmentTier {
            missing: "version".to_owned()
        }
    );
}

#[test]
fn launch_tier_invariants_are_enforced_by_the_builder() {
    let input = listing_input();

    let mut tier = two_artifact_tier();
    tier.launch_profiles[2].artifact_id = artifact_id("mac");
    assert_eq!(
        build(&input, Some(&tier)).unwrap_err(),
        AdpPublishError::UnknownLaunchArtifact {
            profile_id: profile_id("play-linux"),
            artifact_id: "mac".to_owned()
        }
    );

    let mut tier = two_artifact_tier();
    tier.launch_profiles[2].profile.launch_type = LaunchType::Tool;
    assert_eq!(
        build(&input, Some(&tier)).unwrap_err(),
        AdpPublishError::ArtifactWithoutGameProfile {
            artifact_id: artifact_id("linux")
        }
    );

    let mut tier = two_artifact_tier();
    tier.launch_profiles[2].profile.id = profile_id("play-win");
    assert_eq!(
        build(&input, Some(&tier)).unwrap_err(),
        AdpPublishError::DuplicateLaunchProfileId {
            profile_id: profile_id("play-win")
        }
    );

    let mut tier = two_artifact_tier();
    tier.publisher_defaults = vec![default("play-win", vec![windows(), linux()])];
    assert_eq!(
        build(&input, Some(&tier)).unwrap_err(),
        AdpPublishError::LaunchDefaultOutsideArtifact {
            profile_id: profile_id("play-win"),
            target: linux()
        }
    );

    let mut tier = two_artifact_tier();
    tier.publisher_defaults.pop();
    assert_eq!(
        build(&input, Some(&tier)).unwrap_err(),
        AdpPublishError::UncoveredLaunchDefaultTarget { target: linux() }
    );

    let mut tier = two_artifact_tier();
    tier.publisher_defaults[1] = default("config-win", vec![linux()]);
    assert_eq!(
        build(&input, Some(&tier)).unwrap_err(),
        AdpPublishError::NonGameLaunchDefault {
            profile_id: profile_id("config-win")
        }
    );

    let mut tier = two_artifact_tier();
    tier.publisher_defaults.clear();
    assert_eq!(
        build(&input, Some(&tier)).unwrap_err(),
        AdpPublishError::MissingLaunchDefault
    );
}

#[test]
fn stale_artifact_and_launch_tags_are_never_preserved() {
    let mut input = listing_input();
    input.preserved_tags = vec![
        raw(&["artifact", "old", &"c".repeat(64), "zip", "linux-x86_64"]),
        raw(&["launch", "old", "Old", ".", "[]", "game", "Old", "old"]),
        raw(&["launch_default", "old", "linux-x86_64"]),
        raw(&["platform", "macos-aarch64"]),
        raw(&["file_hash", &"d".repeat(64)]),
        raw(&["summary", "kept"]),
    ];
    let event = build(&input, Some(&two_artifact_tier())).expect("listing builds");
    assert_eq!(named(&event, "artifact").len(), 2);
    assert_eq!(named(&event, "launch").len(), 3);
    assert_eq!(named(&event, "platform").len(), 2);
    assert_eq!(named(&event, "summary"), vec![raw(&["summary", "kept"])]);
    // A stale legacy tag in preserved input is carried as an unmanaged extension,
    // but the final validator ignores it because it is not part of ADP 0.4.0.
    assert_eq!(named(&event, "file_hash").len(), 1);
}

#[test]
fn general_listing_metadata_is_validated() {
    let mut input = listing_input();
    input.images = vec!["file:///tmp/cover.png".to_owned()];
    assert!(matches!(
        build(&input, None),
        Err(AdpPublishError::MalformedImageUrl { .. })
    ));

    let mut input = listing_input();
    input.campaigns = vec![("not-an-event-id".to_owned(), None)];
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::InvalidCampaignPointer
    );

    let mut input = listing_input();
    input.nip94_event_id = Some("not-an-event-id".to_owned());
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::InvalidNip94EventId
    );

    let mut input = listing_input();
    input.servers = vec!["dist.example.com".to_owned()];
    assert!(matches!(
        build(&input, None),
        Err(AdpPublishError::MalformedServerUrl { .. })
    ));

    let mut input = buy_only_input();
    input.price_sats = 1;
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::MissingLud16
    );

    let mut input = buy_only_input();
    input.acquisition = AcquisitionPolicy::TimedAccess {
        starts_at: 200,
        ends_at: 100,
    };
    assert_eq!(
        build(&input, None).unwrap_err(),
        AdpPublishError::InvalidTimedAccess
    );
}

#[test]
fn acquisition_policy_tags_are_emitted() {
    let mut input = buy_only_input();
    assert!(named(&build(&input, None).expect("gated"), "acquisition").is_empty());

    input.acquisition = AcquisitionPolicy::Public;
    assert_eq!(
        named(&build(&input, None).expect("public"), "acquisition"),
        vec![raw(&["acquisition", "public"])]
    );

    input.acquisition = AcquisitionPolicy::TimedAccess {
        starts_at: 100,
        ends_at: 200,
    };
    assert_eq!(
        named(&build(&input, None).expect("timed"), "acquisition"),
        vec![raw(&["acquisition", "timed-access", "100", "200"])]
    );
}

#[test]
fn publish_error_maps_to_structured_violation() {
    let error = PublishAdpListingError::from(AdpPublishError::LaunchDefaultOutsideArtifact {
        profile_id: profile_id("play-win"),
        target: linux(),
    });
    let value = serde_json::to_value(&error).expect("serializes");
    assert_eq!(
        value["details"]["violation"]["code"],
        "launch_default_outside_artifact"
    );
    assert_eq!(
        value["details"]["violation"]["details"]["profile_id"],
        "play-win"
    );
}

// --- Final-tag validation ---------------------------------------------------

#[test]
fn complete_final_tags_pass() {
    validate_adp_listing_unsigned_event(&unsigned(complete_final_tags()))
        .expect("complete tags pass");
}

#[test]
fn listing_without_artifact_launch_or_default_tags_passes_as_buy_only() {
    validate_adp_listing_unsigned_event(&unsigned(vec![
        raw(&["d", "game"]),
        raw(&["platform", "linux-x86_64"]),
        raw(&["file_hash", LINUX_DIGEST]),
        raw(&["package", "zip"]),
    ]))
    .expect("legacy-looking tags claim no ADP 0.4.0 tier");
}

#[test]
fn final_artifact_defects_are_rejected() {
    let cases: Vec<FinalTagCase> = vec![
        (
            Box::new(|tags| tags.retain(|tag| tag[0] != "artifact")),
            AdpPublishError::MissingArtifact,
        ),
        (
            Box::new(|tags| tags.retain(|tag| tag[0] != "platform")),
            AdpPublishError::MissingLaunchPlatform,
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    4,
                    &["artifact", "win", LINUX_DIGEST, "zip", "linux-x86_64"],
                )
            }),
            AdpPublishError::DuplicateArtifactId {
                artifact_id: artifact_id("win"),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    4,
                    &["artifact", "linux", WINDOWS_DIGEST, "zip", "linux-x86_64"],
                )
            }),
            AdpPublishError::DuplicateArtifactDigest {
                digest: WINDOWS_DIGEST.to_owned(),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    4,
                    &["artifact", "linux", LINUX_DIGEST, "rar", "linux-x86_64"],
                )
            }),
            AdpPublishError::UnsupportedArtifactFormat {
                artifact_id: "linux".to_owned(),
                format: "rar".to_owned(),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    4,
                    &["artifact", "linux", LINUX_DIGEST, "zip", "linux-x64"],
                )
            }),
            AdpPublishError::NonCanonicalArtifactTarget {
                artifact_id: "linux".to_owned(),
                target: "linux-x64".to_owned(),
                canonical: "linux-x86_64".to_owned(),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    4,
                    &["artifact", "linux", LINUX_DIGEST, "zip", "plan9-x86_64"],
                )
            }),
            AdpPublishError::InvalidArtifactTarget {
                artifact_id: "linux".to_owned(),
                target: "plan9-x86_64".to_owned(),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    4,
                    &[
                        "artifact",
                        "linux",
                        LINUX_DIGEST,
                        "zip",
                        "linux-x86_64",
                        "windows-x86_64",
                    ],
                )
            }),
            AdpPublishError::OverlappingArtifactTarget { target: windows() },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    4,
                    &[
                        "artifact",
                        "linux",
                        LINUX_DIGEST,
                        "zip",
                        "linux-x86_64",
                        "linux-aarch64",
                    ],
                )
            }),
            AdpPublishError::UndeclaredArtifactTarget {
                target: target("linux", "aarch64"),
            },
        ),
        (
            Box::new(|tags| tags.push(raw(&["platform", "macos-aarch64"]))),
            AdpPublishError::UncoveredPlatformTarget {
                target: target("macos", "aarch64"),
            },
        ),
        (
            Box::new(|tags| replace_tag(tags, 4, &["artifact", "linux", LINUX_DIGEST, "zip"])),
            AdpPublishError::MalformedArtifact {
                artifact_id: "linux".to_owned(),
                rejection: crate::distribution::ArtifactRejection::MissingRequiredElement,
            },
        ),
    ];
    for (mutate, expected) in cases {
        let mut tags = complete_final_tags();
        mutate(&mut tags);
        assert_eq!(
            validate_adp_listing_unsigned_event(&unsigned(tags)),
            Err(expected)
        );
    }
}

#[test]
fn final_launch_defects_are_rejected() {
    let cases: Vec<FinalTagCase> = vec![
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    6,
                    &["launch", "play-linux", "Game", ".", "[]", "game", "Play"],
                )
            }),
            AdpPublishError::InvalidLaunchTagLength {
                profile_id: "play-linux".to_owned(),
                actual: 7,
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    6,
                    &[
                        "launch",
                        "play-linux",
                        "Game",
                        ".",
                        "[]",
                        "game",
                        "Play",
                        "mac",
                    ],
                )
            }),
            AdpPublishError::UnknownLaunchArtifact {
                profile_id: profile_id("play-linux"),
                artifact_id: "mac".to_owned(),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    6,
                    &[
                        "launch", "play-win", "Game", ".", "[]", "game", "Play", "linux",
                    ],
                )
            }),
            AdpPublishError::DuplicateLaunchProfileId {
                profile_id: profile_id("play-win"),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    6,
                    &[
                        "launch",
                        "play-linux",
                        "Game",
                        ".",
                        "[]",
                        "tool",
                        "Play",
                        "linux",
                    ],
                )
            }),
            AdpPublishError::ArtifactWithoutGameProfile {
                artifact_id: artifact_id("linux"),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    6,
                    &[
                        "launch",
                        "play-linux",
                        "Game",
                        ".",
                        "[]",
                        "future",
                        "Play",
                        "linux",
                    ],
                )
            }),
            AdpPublishError::UnsupportedLaunchType {
                profile_id: "play-linux".to_owned(),
                launch_type: "future".to_owned(),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    6,
                    &[
                        "launch",
                        "play-linux",
                        "../x",
                        ".",
                        "[]",
                        "game",
                        "Play",
                        "linux",
                    ],
                )
            }),
            AdpPublishError::MalformedLaunchProfile {
                profile_id: "play-linux".to_owned(),
                rejection: crate::distribution::ProfileRejection::Executable(
                    crate::distribution::PathError::Rule2ParentSegment,
                ),
            },
        ),
        (
            Box::new(|tags| replace_tag(tags, 8, &["launch_default", "play-linux"])),
            AdpPublishError::MalformedLaunchDefault,
        ),
        (
            Box::new(|tags| replace_tag(tags, 8, &["launch_default", "play-win", "linux-x86_64"])),
            AdpPublishError::DuplicateLaunchDefaultProfile {
                profile_id: profile_id("play-win"),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(
                    tags,
                    7,
                    &[
                        "launch_default",
                        "play-win",
                        "windows-x86_64",
                        "linux-x86_64",
                    ],
                );
                tags.remove(8);
            }),
            AdpPublishError::LaunchDefaultOutsideArtifact {
                profile_id: profile_id("play-win"),
                target: linux(),
            },
        ),
        (
            Box::new(|tags| {
                tags.remove(8);
            }),
            AdpPublishError::UncoveredLaunchDefaultTarget { target: linux() },
        ),
        (
            Box::new(|tags| replace_tag(tags, 8, &["launch_default", "missing", "linux-x86_64"])),
            AdpPublishError::DanglingLaunchDefault {
                profile_id: profile_id("missing"),
            },
        ),
        (
            Box::new(|tags| {
                replace_tag(tags, 8, &["launch_default", "play-linux", "LINUX-x86_64"])
            }),
            AdpPublishError::NonCanonicalLaunchDefaultTarget {
                target: "LINUX-x86_64".to_owned(),
                canonical: "linux-x86_64".to_owned(),
            },
        ),
        (
            Box::new(|tags| {
                tags.retain(|tag| tag[0] != "launch_default");
            }),
            AdpPublishError::MissingLaunchDefault,
        ),
        (
            Box::new(|tags| {
                tags.retain(|tag| tag[0] != "launch");
            }),
            AdpPublishError::MissingGameLaunchProfile,
        ),
    ];
    for (mutate, expected) in cases {
        let mut tags = complete_final_tags();
        mutate(&mut tags);
        assert_eq!(
            validate_adp_listing_unsigned_event(&unsigned(tags)),
            Err(expected)
        );
    }
}

// --- Authoritative decoding -------------------------------------------------

fn present(event: &nostr::Event) -> AuthoritativeAdpEditMetadataPresent {
    match decode_authoritative_launch_tier(event) {
        AuthoritativeAdpEditMetadata::Present(metadata) => metadata,
        AuthoritativeAdpEditMetadata::Absent => panic!("metadata should be present"),
    }
}

#[test]
fn buy_only_and_platform_only_events_are_absent() {
    assert_eq!(
        decode_authoritative_launch_tier(&signed(vec![raw(&["d", "game"])])),
        AuthoritativeAdpEditMetadata::Absent
    );
    assert_eq!(
        decode_authoritative_launch_tier(&signed(vec![
            raw(&["d", "game"]),
            raw(&["platform", "linux-x86_64"]),
        ])),
        AuthoritativeAdpEditMetadata::Absent
    );
}

#[test]
fn complete_event_decodes_without_defects_and_recovers_defaults() {
    let metadata = present(&signed(complete_final_tags()));
    assert!(metadata.defects.is_empty(), "{:?}", metadata.defects);
    assert_eq!(metadata.tags.len(), 8);
    assert_eq!(
        metadata.publisher_defaults,
        vec![
            default("play-win", vec![windows()]),
            default("play-linux", vec![linux()]),
        ]
    );
    let artifacts = metadata
        .tags
        .iter()
        .filter_map(|tag| match tag {
            AuthoritativeAdpEditTag::Artifact {
                artifact: Some(artifact),
                ..
            } => Some((
                artifact.id.as_str().to_owned(),
                artifact.digest.clone(),
                artifact.format.clone(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        artifacts,
        vec![
            (
                "win".to_owned(),
                WINDOWS_DIGEST.to_owned(),
                Some(PackageFormat::Zip)
            ),
            (
                "linux".to_owned(),
                LINUX_DIGEST.to_owned(),
                Some(PackageFormat::TarZstd)
            ),
        ]
    );
    let launch_artifacts = metadata
        .tags
        .iter()
        .filter_map(|tag| match tag {
            AuthoritativeAdpEditTag::Launch {
                valid_artifact_id: Some(id),
                ..
            } => Some(id.as_str().to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(launch_artifacts, vec!["win", "linux"]);
    assert_eq!(metadata.tags[0].event_tag_index(), 1);
}

#[test]
fn builder_output_round_trips_through_the_decoder() {
    let event = build(&listing_input(), Some(&two_artifact_tier())).expect("listing builds");
    let metadata = present(&event);
    assert!(metadata.defects.is_empty(), "{:?}", metadata.defects);
    assert_eq!(
        metadata.publisher_defaults,
        two_artifact_tier().publisher_defaults
    );
}

#[test]
fn hostile_event_retains_every_tag_and_reports_exact_defects() {
    let tags = vec![
        raw(&["d", "game"]),
        raw(&["platform", "linux-x64"]),
        raw(&["platform", "macos-aarch64"]),
        raw(&[
            "artifact",
            "linux",
            LINUX_DIGEST,
            "rar",
            "linux-x86_64",
            "windows-x86_64",
        ]),
        raw(&["artifact", "linux", WINDOWS_DIGEST, "zip", "windows-x86_64"]),
        raw(&["artifact", "bad", "NOTHEX", "zip", "linux-x86_64"]),
        raw(&["launch", "play", "Game", ".", "[]", "game", "Play", "ghost"]),
        raw(&["launch", "tool", "Tool", ".", "[]", "tool", "Tool", "linux"]),
        raw(&["launch_default", "tool", "linux-x86_64"]),
        raw(&["launch_default", "play"]),
    ];
    let metadata = present(&signed(tags));
    assert_eq!(metadata.tags.len(), 9);
    let defects = &metadata.defects;
    let expect = |defect: Defect| {
        assert!(
            defects.contains(&defect),
            "missing {defect:?} in {defects:?}"
        );
    };
    expect(Defect::NonCanonicalPlatform {
        event_tag_index: 1,
        raw_platform: "linux-x64".to_owned(),
        canonical: "linux-x86_64".to_owned(),
    });
    expect(Defect::UnsupportedArtifactFormat {
        event_tag_index: 3,
        raw_format: "rar".to_owned(),
    });
    expect(Defect::MalformedArtifact {
        event_tag_index: 5,
        rejection: AuthoritativeArtifactRejection::Digest,
    });
    expect(Defect::DuplicateArtifactId {
        artifact_id: artifact_id("linux"),
        event_tag_indices: vec![3, 4],
    });
    expect(Defect::OverlappingArtifactTarget {
        target: windows(),
        event_tag_indices: vec![3, 4],
    });
    expect(Defect::UndeclaredArtifactTarget {
        event_tag_index: 3,
        target: windows(),
    });
    expect(Defect::UncoveredPlatformTarget {
        target: target("macos", "aarch64"),
    });
    expect(Defect::UnknownLaunchArtifact {
        event_tag_index: 6,
        artifact_id: "ghost".to_owned(),
    });
    expect(Defect::ArtifactWithoutGameProfile {
        artifact_id: artifact_id("linux"),
    });
    expect(Defect::NonGameLaunchDefault {
        event_tag_index: 8,
        profile_id: profile_id("tool"),
    });
    expect(Defect::MalformedLaunchDefault {
        event_tag_index: 9,
        raw_profile_id: Some("play".to_owned()),
    });
    expect(Defect::UncoveredLaunchDefaultTarget {
        target: target("macos", "aarch64"),
    });
    assert!(metadata.publisher_defaults.is_empty());
}

#[test]
fn default_outside_its_artifact_is_diagnosed_and_not_recovered() {
    let mut tags = complete_final_tags();
    replace_tag(
        &mut tags,
        7,
        &[
            "launch_default",
            "play-win",
            "windows-x86_64",
            "linux-x86_64",
        ],
    );
    tags.remove(8);
    let metadata = present(&signed(tags));
    assert!(metadata
        .defects
        .contains(&Defect::LaunchDefaultOutsideArtifact {
            event_tag_index: 7,
            profile_id: profile_id("play-win"),
            target: linux(),
        }));
    assert_eq!(
        metadata.publisher_defaults,
        vec![default("play-win", vec![windows()])]
    );
}

#[test]
fn metadata_wire_shape_round_trips() {
    let metadata = decode_authoritative_launch_tier(&signed(complete_final_tags()));
    let value = serde_json::to_value(&metadata).expect("serializes");
    assert_eq!(value["state"], "present");
    assert_eq!(value["metadata"]["tags"][2]["kind"], "artifact");
    assert_eq!(value["metadata"]["tags"][2]["artifact"]["id"], "win");
    assert_eq!(value["metadata"]["tags"][4]["valid_artifact_id"], "win");
    assert_eq!(
        serde_json::from_value::<AuthoritativeAdpEditMetadata>(value).expect("round-trips"),
        metadata
    );
}
