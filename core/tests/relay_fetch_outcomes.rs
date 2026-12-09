#![cfg(feature = "native")]

#[path = "support/local_relay.rs"]
mod local_relay;

use arcadestr_core::marketplace::fetch_nip99_listings_streaming_since;
use arcadestr_core::relay_manager::{RelayManager, RelayManagerConfig, RelayManagerError};
use local_relay::{LocalRelay, Reply};
use nostr_sdk::{EventBuilder, Filter, Keys, Kind, Tag};
use std::sync::{Arc, Mutex};

async fn manager(relays: &[&LocalRelay]) -> RelayManager {
    let manager = RelayManager::new(
        "fetch-outcome-test".into(),
        RelayManagerConfig {
            debug_relays: Some(relays.iter().map(|relay| relay.url.clone()).collect()),
            block_discovery: true,
            ..Default::default()
        },
        None,
    )
    .await
    .expect("local relay manager");
    for relay in manager.get_client().relays().await.into_values() {
        relay
            .wait_for_connection(std::time::Duration::from_secs(3))
            .await;
        assert!(relay.is_connected());
    }
    manager
}

#[tokio::test]
async fn eose_is_successful_empty_not_failure() {
    let relay = LocalRelay::start(Reply::Events(vec![])).await;
    let manager = manager(&[&relay]).await;
    let result = manager
        .fetch_events_streaming(Filter::new(), 2, 2, |_, events| assert!(events.is_empty()))
        .await;
    assert_eq!(result.expect("EOSE success"), 0);
    let manager = Arc::new(tokio::sync::Mutex::new(manager));
    assert_eq!(
        fetch_nip99_listings_streaming_since(&manager, 10, None, None, |_| {})
            .await
            .expect("empty marketplace success"),
        0
    );
}

#[tokio::test]
async fn no_connected_relays_is_failure_not_empty() {
    let manager = manager(&[]).await;
    let result = manager
        .fetch_events_streaming(Filter::new(), 1, 1, |_, _| panic!("no relay responded"))
        .await;
    assert!(matches!(result, Err(RelayManagerError::Connection(_))));
}

#[tokio::test]
async fn closed_is_failure_not_pool_successful_empty() {
    let relay = LocalRelay::start(Reply::Closed).await;
    let manager = manager(&[&relay]).await;
    let result = manager
        .fetch_events_streaming(Filter::new(), 2, 2, |_, _| panic!("failure is not EOSE"))
        .await;
    assert!(matches!(
        result,
        Err(RelayManagerError::FetchIncomplete {
            failed: 1,
            timed_out: 0,
            succeeded: 0,
            events: 0
        })
    ));
    let manager = Arc::new(tokio::sync::Mutex::new(manager));
    let error = fetch_nip99_listings_streaming_since(&manager, 10, None, None, |_| {})
        .await
        .expect_err("marketplace must propagate failure");
    assert_eq!(
        error,
        arcadestr_core::marketplace_fetch::MarketplaceFetchError::Unreachable {
            failed: 1,
            timed_out: 0
        }
    );
}

#[tokio::test]
async fn silent_relay_is_timeout_not_empty() {
    let relay = LocalRelay::start(Reply::Silent).await;
    let manager = manager(&[&relay]).await;
    let result = manager
        .fetch_events_streaming(Filter::new(), 1, 2, |_, _| panic!("timeout is not EOSE"))
        .await;
    assert!(matches!(
        result,
        Err(RelayManagerError::FetchIncomplete {
            failed: 0,
            timed_out: 1,
            succeeded: 0,
            events: 0
        })
    ));
}

#[tokio::test]
async fn disconnected_relay_is_failure_not_empty() {
    let relay = LocalRelay::start(Reply::Disconnect).await;
    let manager = manager(&[&relay]).await;
    let result = manager
        .fetch_events_streaming(Filter::new(), 2, 2, |_, _| panic!("disconnect is not EOSE"))
        .await;
    assert!(matches!(
        result,
        Err(RelayManagerError::FetchIncomplete {
            failed: 1,
            timed_out: 0,
            succeeded: 0,
            events: 0
        })
    ));
}

#[tokio::test]
async fn events_before_timeout_are_retained_without_claiming_eose() {
    let event = EventBuilder::new(Kind::TextNote, "received before timeout")
        .sign_with_keys(&Keys::generate())
        .expect("signed event");
    let relay = LocalRelay::start(Reply::EventsThenSilent(vec![event.clone()])).await;
    let manager = manager(&[&relay]).await;
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    let result = manager
        .fetch_events_streaming(Filter::new(), 5, 1, move |_, events| {
            sink.lock().expect("sink").extend(events)
        })
        .await;
    assert!(matches!(
        result,
        Err(RelayManagerError::FetchIncomplete {
            succeeded: 0,
            timed_out: 1,
            failed: 0,
            events: 1
        })
    ));
    assert_eq!(*received.lock().expect("received"), vec![event]);
}

#[tokio::test]
async fn malformed_event_is_not_delivered_or_persistable() {
    let mut event = EventBuilder::new(Kind::TextNote, "signed")
        .sign_with_keys(&Keys::generate())
        .expect("signed event");
    event.content = "tampered after signing".into();
    let relay = LocalRelay::start(Reply::Events(vec![event])).await;
    let manager = manager(&[&relay]).await;
    let result = manager
        .fetch_events_streaming(Filter::new(), 2, 2, |_, events| assert!(events.is_empty()))
        .await;
    assert_eq!(result.expect("EOSE with no valid events"), 0);
}

#[tokio::test]
async fn inactivity_timeout_retains_completed_relay_results() {
    let event = EventBuilder::new(Kind::TextNote, "partial result")
        .sign_with_keys(&Keys::generate())
        .expect("signed event");
    let good = LocalRelay::start(Reply::Events(vec![event.clone()])).await;
    let silent = LocalRelay::start(Reply::Silent).await;
    let manager = manager(&[&good, &silent]).await;
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    let result = manager
        .fetch_events_streaming(Filter::new(), 5, 1, move |_, events| {
            sink.lock().expect("sink").extend(events)
        })
        .await;
    assert!(matches!(
        result,
        Err(RelayManagerError::FetchIncomplete {
            succeeded: 1,
            timed_out: 1,
            failed: 0,
            events: 1
        })
    ));
    assert_eq!(*received.lock().expect("received"), vec![event]);
}

// A budgeted fetch must end on its own when the budget runs out and return
// what the fast relays sent, rather than be cancelled from outside and lose it.
#[tokio::test]
async fn budgeted_fetch_keeps_fast_relay_events_when_a_relay_never_finishes() {
    let event = EventBuilder::new(Kind::TextNote, "fast relay")
        .sign_with_keys(&Keys::generate())
        .expect("signed event");
    let good = LocalRelay::start(Reply::Events(vec![event.clone()])).await;
    let silent = LocalRelay::start(Reply::Silent).await;
    let manager = manager(&[&good, &silent]).await;
    let budget = std::time::Duration::from_secs(2);
    let started = std::time::Instant::now();
    let events = tokio::time::timeout(
        arcadestr_core::relay_manager::fetch_hang_guard(budget),
        manager.fetch_events_best_effort_within(Filter::new(), budget),
    )
    .await
    .expect("fetch ends within its budget, before the hang guard")
    .expect("partial coverage is a result");
    assert_eq!(events, vec![event]);
    assert!(started.elapsed() < budget + std::time::Duration::from_millis(500));
}

#[tokio::test]
async fn budgeted_fetch_keeps_events_from_a_relay_that_then_went_silent() {
    let event = EventBuilder::new(Kind::TextNote, "then silent")
        .sign_with_keys(&Keys::generate())
        .expect("signed event");
    let slow = LocalRelay::start(Reply::EventsThenSilent(vec![event.clone()])).await;
    let manager = manager(&[&slow]).await;
    let events = manager
        .fetch_events_best_effort_within(Filter::new(), std::time::Duration::from_secs(1))
        .await
        .expect("delivered events are a result");
    assert_eq!(events, vec![event]);
}

#[tokio::test]
async fn budgeted_fetch_with_no_relay_answering_is_failure_not_empty() {
    let silent = LocalRelay::start(Reply::Silent).await;
    let manager = manager(&[&silent]).await;
    let result = manager
        .fetch_events_best_effort_within(Filter::new(), std::time::Duration::from_secs(1))
        .await;
    assert!(matches!(
        result,
        Err(RelayManagerError::FetchIncomplete {
            succeeded: 0,
            timed_out: 1,
            failed: 0,
            events: 0
        })
    ));
}

fn listing_event(d: &str) -> nostr_sdk::Event {
    EventBuilder::new(Kind::Custom(30402), "A game")
        .tags([
            Tag::parse(["d", d]).expect("d tag"),
            Tag::parse(["title", "Partial Game"]).expect("title tag"),
            Tag::parse(["price", "0", "sats"]).expect("price tag"),
            Tag::parse(["t", "game"]).expect("game tag"),
        ])
        .sign_with_keys(&Keys::generate())
        .expect("signed listing")
}

async fn marketplace_fetch(
    relays: &[&LocalRelay],
) -> (
    Result<u32, arcadestr_core::marketplace_fetch::MarketplaceFetchError>,
    usize,
) {
    let manager = Arc::new(tokio::sync::Mutex::new(manager(relays).await));
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    let result = fetch_nip99_listings_streaming_since(&manager, 10, None, None, move |listing| {
        sink.lock().expect("sink").push(listing)
    })
    .await;
    let count = received.lock().expect("received").len();
    (result, count)
}

// On Nostr some relay is always down, slow or refusing: partial coverage is
// the normal outcome of a refresh, not a failure.
#[tokio::test]
async fn marketplace_partial_coverage_is_a_successful_refresh() {
    let good = LocalRelay::start(Reply::Events(vec![listing_event("partial-game")])).await;
    let bad = LocalRelay::start(Reply::Closed).await;
    let (result, delivered) = marketplace_fetch(&[&good, &bad]).await;
    assert_eq!(result.expect("partial coverage succeeds"), 1);
    assert_eq!(delivered, 1);
}

#[tokio::test]
async fn marketplace_answered_empty_is_successful_despite_failed_relays() {
    let empty = LocalRelay::start(Reply::Events(Vec::new())).await;
    let bad = LocalRelay::start(Reply::Closed).await;
    let (result, delivered) = marketplace_fetch(&[&empty, &bad]).await;
    assert_eq!(result.expect("an EOSE answer is a real empty result"), 0);
    assert_eq!(delivered, 0);
}

#[tokio::test]
async fn marketplace_listings_from_a_relay_that_then_timed_out_count_as_an_answer() {
    let slow = LocalRelay::start(Reply::EventsThenSilent(vec![listing_event("slow-game")])).await;
    let (result, delivered) = marketplace_fetch(&[&slow]).await;
    assert_eq!(result.expect("received listings are an answer"), 1);
    assert_eq!(delivered, 1);
}

#[tokio::test]
async fn marketplace_with_no_relay_answering_is_unreachable() {
    let silent = LocalRelay::start(Reply::Silent).await;
    let closed = LocalRelay::start(Reply::Closed).await;
    let (result, delivered) = marketplace_fetch(&[&silent, &closed]).await;
    assert_eq!(
        result.expect_err("nothing answered"),
        arcadestr_core::marketplace_fetch::MarketplaceFetchError::Unreachable {
            failed: 1,
            timed_out: 1
        }
    );
    assert_eq!(delivered, 0);
}

// Confirming a published listing applies the buyers' checkout policy to a
// fresh read-back. A relay that is down or slow is the normal case on Nostr
// and must not fail a listing that enough independent relays already hold.
#[tokio::test]
async fn publication_is_confirmed_by_replicas_despite_silent_ones() {
    use arcadestr_core::checkout_freshness::FreshnessPolicy;
    use arcadestr_core::marketplace::confirm_listing_publication;
    let listing = listing_event("propagated-game");
    let first = LocalRelay::start(Reply::Events(vec![listing.clone()])).await;
    let second = LocalRelay::start(Reply::Events(vec![listing.clone()])).await;
    let silent = LocalRelay::start(Reply::Silent).await;
    let refusing = LocalRelay::start(Reply::Closed).await;
    let relays = Arc::new(tokio::sync::Mutex::new(
        manager(&[&first, &second, &silent, &refusing]).await,
    ));
    let acks = vec![
        (first.url.clone(), true, None),
        (second.url.clone(), true, None),
        (
            refusing.url.clone(),
            false,
            Some("blocked: kind not allowed".to_string()),
        ),
    ];
    let report =
        confirm_listing_publication(&relays, &listing, &acks, None, FreshnessPolicy::standard())
            .await
            .expect("report");
    assert!(report.replicated, "{report:?}");
    assert!(
        report.summary().contains("rejected: "),
        "{}",
        report.summary()
    );
    // A stricter policy is not met by the same two replicas.
    let report = confirm_listing_publication(
        &relays,
        &listing,
        &acks,
        None,
        FreshnessPolicy::standard().tightened(3),
    )
    .await
    .expect("report");
    assert!(!report.replicated);

    // One relay holding it is not two, whatever the others did.
    let only = LocalRelay::start(Reply::Events(vec![listing.clone()])).await;
    let silent = LocalRelay::start(Reply::Silent).await;
    let relays = Arc::new(tokio::sync::Mutex::new(manager(&[&only, &silent]).await));
    let report =
        confirm_listing_publication(&relays, &listing, &[], None, FreshnessPolicy::standard())
            .await
            .expect("report");
    assert!(!report.replicated);
    assert!(report.shortfall.is_some());

    // With nothing connected there is no evidence at all.
    let relays = Arc::new(tokio::sync::Mutex::new(manager(&[]).await));
    let report =
        confirm_listing_publication(&relays, &listing, &[], None, FreshnessPolicy::standard())
            .await
            .expect("report");
    assert!(!report.replicated);
}
