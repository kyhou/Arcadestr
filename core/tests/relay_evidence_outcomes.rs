#![cfg(feature = "native")]
//! Per-relay evidence outcomes over real loopback WebSockets. No public relays.

#[path = "support/local_relay.rs"]
mod local_relay;

use arcadestr_core::checkout_freshness::{
    evaluate_checkout_listing, EvidenceShortfall, FreshnessPolicy, ListingFreshness,
};
use arcadestr_core::relay_evidence::RelayOutcome;
use arcadestr_core::relay_manager::{RelayManager, RelayManagerConfig};
use local_relay::{LocalRelay, Reply};
use nostr_sdk::{Event, EventBuilder, Filter, Keys, Kind, Tag};
use std::time::Duration;

async fn manager(urls: Vec<String>) -> RelayManager {
    RelayManager::new(
        format!("evidence-test-{}", uuid::Uuid::new_v4()),
        RelayManagerConfig {
            debug_relays: Some(urls),
            block_discovery: true,
            ..Default::default()
        },
        None,
    )
    .await
    .expect("local relay manager")
}

fn listing(keys: &Keys) -> Event {
    EventBuilder::new(Kind::Custom(30402), "")
        .tags([Tag::parse(["d", "game"]).expect("d")])
        .sign_with_keys(keys)
        .expect("listing")
}

fn filter(keys: &Keys) -> Filter {
    Filter::new()
        .kind(Kind::Custom(30402))
        .author(keys.public_key())
        .identifier("game")
}

async fn closed_port() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("ws://{}", listener.local_addr().expect("addr"));
    drop(listener);
    url
}

fn outcome_of<'a>(
    evidence: &'a arcadestr_core::relay_evidence::RelayEvidence,
    url: &str,
) -> &'a RelayOutcome {
    &evidence
        .observations
        .iter()
        .find(|o| o.url.trim_end_matches('/') == url.trim_end_matches('/'))
        .unwrap_or_else(|| panic!("{url} was not recorded: {evidence:?}"))
        .outcome
}

#[tokio::test]
async fn every_relay_asked_is_recorded_with_its_outcome() {
    let keys = Keys::generate();
    let event = listing(&keys);
    let holds = LocalRelay::start(Reply::Events(vec![event.clone()])).await;
    let auth = LocalRelay::start(Reply::ClosedWith("auth-required: sign in first".into())).await;
    let restricted = LocalRelay::start(Reply::ClosedWith("restricted: members only".into())).await;
    let silent = LocalRelay::start(Reply::Silent).await;
    let partial = LocalRelay::start(Reply::EventsThenSilent(vec![event.clone()])).await;
    let dropped = LocalRelay::start(Reply::Disconnect).await;
    let unreachable = closed_port().await;
    let urls = vec![
        holds.url.clone(),
        auth.url.clone(),
        restricted.url.clone(),
        silent.url.clone(),
        partial.url.clone(),
        dropped.url.clone(),
        unreachable.clone(),
    ];
    let manager = manager(urls.clone()).await;
    let evidence = manager
        .fetch_relay_evidence(filter(&keys), Duration::from_secs(2), None)
        .await;

    assert_eq!(evidence.observations.len(), urls.len(), "{evidence:?}");
    assert!(evidence.observations.iter().all(|o| o.roles.trusted));
    assert_eq!(outcome_of(&evidence, &holds.url), &RelayOutcome::Completed);
    assert!(matches!(
        outcome_of(&evidence, &auth.url),
        RelayOutcome::AuthRequired(_)
    ));
    assert!(matches!(
        outcome_of(&evidence, &restricted.url),
        RelayOutcome::Rejected(_)
    ));
    assert_eq!(outcome_of(&evidence, &silent.url), &RelayOutcome::TimedOut);
    assert_eq!(outcome_of(&evidence, &partial.url), &RelayOutcome::TimedOut);
    assert!(matches!(
        outcome_of(&evidence, &dropped.url),
        RelayOutcome::Disconnected | RelayOutcome::Unreachable
    ));
    assert_eq!(
        outcome_of(&evidence, &unreachable),
        &RelayOutcome::Unreachable
    );
    // The partial relay's event is kept as a candidate without counting.
    let partial_events = &evidence
        .observations
        .iter()
        .find(|o| o.url.trim_end_matches('/') == partial.url)
        .expect("partial")
        .events;
    assert_eq!(partial_events, &vec![event.clone()]);

    // Only one relay completed with the listing: one replica, never two.
    let coordinate = format!("30402:{}:game", keys.public_key());
    assert!(matches!(
        evaluate_checkout_listing(
            &coordinate,
            None,
            &evidence,
            &[],
            FreshnessPolicy::standard()
        ),
        ListingFreshness::Unavailable(EvidenceShortfall::TooFewReplicas { operators: 1, .. })
    ));
    assert!(evaluate_checkout_listing(
        &coordinate,
        None,
        &evidence,
        &[],
        FreshnessPolicy::development_single_operator()
    )
    .current()
    .is_some());
}

/// Regression: a configured relay that is still connecting must get the
/// deadline to connect, not be counted as a failure immediately.
#[tokio::test]
async fn a_relay_still_connecting_is_waited_for() {
    let keys = Keys::generate();
    let event = listing(&keys);
    let relay = LocalRelay::start(Reply::Events(vec![event.clone()])).await;
    let manager = manager(vec![relay.url.clone()]).await;
    // No wait_for_connection here: query right after startup.
    let evidence = manager
        .fetch_relay_evidence(filter(&keys), Duration::from_secs(3), None)
        .await;
    assert_eq!(outcome_of(&evidence, &relay.url), &RelayOutcome::Completed);
    assert_eq!(evidence.observations[0].events, vec![event]);
}
