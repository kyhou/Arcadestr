#![cfg(feature = "native")]

use arcadestr_core::adp_protocol::EXPERIMENTAL_STORE_PAGE_KIND;
use arcadestr_core::adp_publish::{
    build_adp_listing_event_builder, AdpListingInput, FulfillmentAuthorizationInput,
};
use arcadestr_core::marketplace::AcquisitionPolicy;
use nostr::{EventId, Keys};

#[test]
fn replacement_preserves_unknown_and_authorization_siblings_with_byte_deduplication() {
    let developer = Keys::generate();
    let fulfillment = Keys::generate();
    let first = EventId::from_hex(&"11".repeat(32)).expect("first").to_hex();
    let second = EventId::from_hex(&"22".repeat(32))
        .expect("second")
        .to_hex();
    let first_raw = vec![
        "fulfillment_authorization".into(),
        first.clone(),
        fulfillment.public_key().to_hex(),
    ];
    let malformed = vec!["fulfillment_authorization".into(), "bad".into()];
    let builder = build_adp_listing_event_builder(&AdpListingInput {
        d_tag: "game".into(),
        title: "Game".into(),
        description: "Description".into(),
        price_sats: 0,
        lud16: None,
        tags: Vec::new(),
        images: Vec::new(),
        servers: vec!["https://dist.example.com".into()],
        artifacts: vec![arcadestr_core::adp_publish::AdpArtifactInput {
            id: arcadestr_core::distribution::ArtifactId::parse("linux").expect("artifact ID"),
            digest: "11".repeat(32),
            format: arcadestr_core::distribution::PackageFormat::Zip,
            targets: vec![arcadestr_core::distribution::PlatformTarget {
                os: "linux".into(),
                arch: "x86_64".into(),
            }],
        }],
        version: Some("1.0.0".into()),
        fulfillment_authorizations: vec![
            FulfillmentAuthorizationInput {
                root_event_id: first.clone(),
                fulfillment_pubkey: fulfillment.public_key().to_hex(),
                relay_hint: None,
            },
            FulfillmentAuthorizationInput {
                root_event_id: second,
                fulfillment_pubkey: fulfillment.public_key().to_hex(),
                relay_hint: None,
            },
        ],
        acquisition: AcquisitionPolicy::Gated,
        platforms: Vec::new(),
        campaigns: Vec::new(),
        nip94_event_id: None,
        preserved_tags: vec![
            vec!["custom-client-tag".into(), "keep".into()],
            first_raw.clone(),
            first_raw,
            malformed,
        ],
    })
    .expect("listing builder");
    let event = builder.sign_with_keys(&developer).expect("listing");
    let tags = event
        .tags
        .iter()
        .map(|tag| tag.clone().to_vec())
        .collect::<Vec<_>>();
    assert!(tags.contains(&vec!["custom-client-tag".into(), "keep".into()]));
    assert_eq!(
        tags.iter()
            .filter(|tag| tag
                .first()
                .is_some_and(|name| name == "fulfillment_authorization")
                && tag.get(1) == Some(&first))
            .count(),
        1
    );
    assert_eq!(
        tags.iter()
            .filter(|tag| tag
                .first()
                .is_some_and(|name| name == "fulfillment_authorization"))
            .count(),
        3
    );
}

#[test]
fn replacement_preserves_store_page_tags_without_managing_them() {
    let developer = Keys::generate();
    let valid = vec![
        "store_page".into(),
        format!(
            "{}:{}:page",
            EXPERIMENTAL_STORE_PAGE_KIND,
            developer.public_key().to_hex()
        ),
        "wss://relay.example.com".into(),
    ];
    let malformed = vec!["store_page".into(), "malformed".into()];
    let event = build_adp_listing_event_builder(&AdpListingInput {
        d_tag: "game".into(),
        title: "Game".into(),
        description: "Description".into(),
        price_sats: 0,
        lud16: None,
        tags: Vec::new(),
        images: Vec::new(),
        servers: Vec::new(),
        artifacts: Vec::new(),
        version: None,
        fulfillment_authorizations: Vec::new(),
        acquisition: AcquisitionPolicy::Gated,
        platforms: Vec::new(),
        campaigns: Vec::new(),
        nip94_event_id: None,
        preserved_tags: vec![valid.clone(), malformed.clone()],
    })
    .expect("listing builder")
    .sign_with_keys(&developer)
    .expect("signed listing");
    let tags = event
        .tags
        .iter()
        .map(|tag| tag.clone().to_vec())
        .collect::<Vec<_>>();
    assert!(tags.contains(&valid));
    assert!(tags.contains(&malformed));
}
