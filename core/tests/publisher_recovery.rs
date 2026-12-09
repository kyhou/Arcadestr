#![cfg(feature = "native")]
//! Isolated SQLite/signed fixtures; no automatic recovery executor or live service.
use arcadestr_core::{
    publisher_recovery::{repository::PublisherRepository, *},
    storage::Database,
};
use serde_json::json;

fn operation(id: &str) -> PublisherOperation {
    PublisherOperation {
        operation_id: id.into(),
        kind: "listing".into(),
        coordinate: "30402:publisher:game".into(),
        intent: json!({"title":"Game","terms":["exact-root"],"authority":["historical-root"]}),
        artifact_hash: Some("ab".repeat(32)),
        state: "incomplete".into(),
        result: None,
    }
}
fn checkpoint(id: &str, kind: &str) -> PublisherCheckpoint {
    PublisherCheckpoint {
        step_id: id.into(),
        kind: kind.into(),
        target: "https://operator.test".into(),
        intent: json!({"coordinate":"30402:publisher:game","file_hash":"ab".repeat(32)}),
        state: "prepared".into(),
        outcome: None,
        last_error: None,
    }
}

#[tokio::test]
async fn drafts_survive_restart_are_account_scoped_and_reject_stale_writers() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let path = temp.path().join("publisher.db");
    let db = Database::new(&path).await.expect("database");
    let repo = PublisherRepository::new(db.pool().clone());
    let mut draft = PublisherDraft {
        draft_id: "listing:new".into(),
        kind: "listing".into(),
        payload: json!({"title":"Draft","store_page":{"markdown":"# Exact content"},"operators":["one","two"],"terms":["unchanged-root"],"hash":"ab".repeat(32)}),
        revision: 0,
    };
    assert_eq!(
        repo.save_draft("alice", &draft, None).await.expect("save"),
        1
    );
    assert!(repo.save_draft("alice", &draft, None).await.is_err());
    draft.payload["title"] = json!("Updated draft");
    assert_eq!(
        repo.save_draft("alice", &draft, Some(1))
            .await
            .expect("update"),
        2
    );
    assert!(repo.save_draft("alice", &draft, Some(1)).await.is_err());
    assert!(repo.drafts("bob").await.expect("bob").is_empty());
    db.pool().close().await;
    let db = Database::new(&path).await.expect("restart");
    let repo = PublisherRepository::new(db.pool().clone());
    let restored = repo.drafts("alice").await.expect("restore");
    assert_eq!(restored[0].payload, draft.payload);
    assert_eq!(restored[0].revision, 2);
    assert!(repo.drafts("bob").await.expect("isolation").is_empty());
}

#[tokio::test]
async fn deleting_a_draft_requires_owner_kind_and_current_revision() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let db = Database::new(&temp.path().join("publisher.db"))
        .await
        .expect("database");
    let repo = PublisherRepository::new(db.pool().clone());
    let draft = PublisherDraft {
        draft_id: "local:game".into(),
        kind: "listing".into(),
        payload: json!({"title":"Draft"}),
        revision: 0,
    };
    repo.save_draft("alice", &draft, None).await.expect("save");
    repo.save_draft("alice", &draft, Some(1))
        .await
        .expect("update");

    assert!(repo
        .delete_draft("bob", "local:game", "listing", 2)
        .await
        .is_err());
    assert!(repo
        .delete_draft("alice", "local:game", "store_page", 2)
        .await
        .is_err());
    assert!(repo
        .delete_draft("alice", "local:game", "listing", 1)
        .await
        .is_err());
    assert!(repo
        .delete_draft("alice", "unknown", "listing", 2)
        .await
        .is_err());
    assert_eq!(repo.drafts("alice").await.expect("kept").len(), 1);

    repo.delete_draft("alice", "local:game", "listing", 2)
        .await
        .expect("delete");
    assert!(repo.drafts("alice").await.expect("deleted").is_empty());
    assert!(repo
        .delete_draft("alice", "local:game", "listing", 2)
        .await
        .is_err());
}

#[tokio::test]
async fn interruption_before_and_after_each_side_effect_retains_uncertainty_without_execution() {
    let temp = tempfile::tempdir().expect("temporary directory");
    for (index, kind) in [
        "signing",
        "signed_event",
        "provision",
        "relay",
        "upload",
        "pointer_update",
    ]
    .into_iter()
    .enumerate()
    {
        let path = temp.path().join(format!("checkpoint-{index}.db"));
        let db = Database::new(&path).await.expect("database");
        let repo = PublisherRepository::new(db.pool().clone());
        repo.begin("alice", &operation("original"))
            .await
            .expect("begin");
        let step = checkpoint("original-step", kind);
        repo.checkpoint("alice", "original", &step)
            .await
            .expect("before external action");
        // Simulate both a crash before dispatch and a crash after dispatch but
        // before acknowledgement. The same prepared state must remain unknown.
        db.pool().close().await;
        let db = Database::new(&path)
            .await
            .expect("restart before acknowledgement");
        let repo = PublisherRepository::new(db.pool().clone());
        let restored = repo.steps("alice", "original").await.expect("restore");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].state, "prepared");
        assert!(restored[0].outcome.is_none());
        assert_eq!(
            repo.operation("alice", "original")
                .await
                .expect("operation")
                .state,
            "incomplete"
        );
        repo.acknowledge(
            "alice",
            "original",
            "original-step",
            &json!({"acknowledged":true}),
        )
        .await
        .expect("after response");
        db.pool().close().await;
        let db = Database::new(&path).await.expect("restart after response");
        let repo = PublisherRepository::new(db.pool().clone());
        let restored = repo
            .steps("alice", "original")
            .await
            .expect("restore acknowledgement");
        assert_eq!(restored[0].state, "acknowledged");
        assert_eq!(restored[0].outcome, Some(json!({"acknowledged":true})));
    }
}

#[tokio::test]
async fn partial_multi_server_results_and_exact_signed_events_are_immutable() {
    use nostr::{EventBuilder, Keys, Kind, Tag};
    let temp = tempfile::tempdir().expect("temporary directory");
    let db = Database::new(&temp.path().join("publisher.db"))
        .await
        .expect("database");
    let repo = PublisherRepository::new(db.pool().clone());
    repo.begin("alice", &operation("original"))
        .await
        .expect("begin");
    let event = EventBuilder::new(Kind::Custom(30402), "Pinned content")
        .tag(Tag::parse(["d", "game"]).expect("tag"))
        .sign_with_keys(&Keys::generate())
        .expect("signed");
    let mut signed = checkpoint("signed-listing", "signed_event");
    signed.intent = serde_json::to_value(&event).expect("event JSON");
    repo.checkpoint("alice", "original", &signed)
        .await
        .expect("retain exact event");
    repo.checkpoint("alice", "original", &signed)
        .await
        .expect("duplicate is identical");
    let mut mutated = signed.clone();
    mutated.intent["created_at"] = json!(0);
    assert!(repo
        .checkpoint("alice", "original", &mutated)
        .await
        .is_err());
    repo.checkpoint("alice", "original", &checkpoint("upload:one", "upload"))
        .await
        .expect("one");
    repo.acknowledge(
        "alice",
        "original",
        "upload:one",
        &json!({"file_hash":"ab".repeat(32)}),
    )
    .await
    .expect("one acknowledged");
    repo.checkpoint("alice", "original", &checkpoint("upload:two", "upload"))
        .await
        .expect("two uncertain");
    repo.record_failure(
        "alice",
        "original",
        "upload:two",
        "Unacknowledged upload response",
    )
    .await
    .expect("retain safe diagnostic");
    assert!(repo
        .record_failure("bob", "original", "upload:two", "foreign overwrite")
        .await
        .is_err());
    let steps = repo.steps("alice", "original").await.expect("read");
    assert_eq!(
        steps
            .iter()
            .find(|s| s.step_id == "upload:one")
            .expect("one")
            .state,
        "acknowledged"
    );
    assert_eq!(
        steps
            .iter()
            .find(|s| s.step_id == "upload:two")
            .expect("two")
            .state,
        "prepared"
    );
    assert_eq!(
        steps
            .iter()
            .find(|step| step.step_id == "upload:two")
            .expect("two")
            .last_error
            .as_deref(),
        Some("Unacknowledged upload response")
    );
    assert_eq!(
        steps
            .iter()
            .find(|s| s.step_id == "signed-listing")
            .expect("event")
            .intent,
        signed.intent
    );
    assert!(repo.operation("bob", "original").await.is_err());
    assert!(repo
        .steps("bob", "original")
        .await
        .expect("isolation")
        .is_empty());
    assert!(repo
        .acknowledge("bob", "original", "upload:two", &json!({}))
        .await
        .is_err());
}

#[tokio::test]
async fn checkpoints_and_results_are_atomic_conflicting_retries_cannot_replace_evidence() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let db = Database::new(&temp.path().join("publisher.db"))
        .await
        .expect("database");
    let repo = PublisherRepository::new(db.pool().clone());
    repo.begin("alice", &operation("original"))
        .await
        .expect("begin");
    assert!(repo.begin("alice", &operation("original")).await.is_err());
    let step = checkpoint("upload", "upload");
    repo.checkpoint("alice", "original", &step)
        .await
        .expect("prepared");
    repo.acknowledge("alice", "original", "upload", &json!({"hash":"original"}))
        .await
        .expect("ack");
    repo.acknowledge("alice", "original", "upload", &json!({"hash":"original"}))
        .await
        .expect("idempotent acknowledgement");
    assert!(repo
        .acknowledge("alice", "original", "upload", &json!({"hash":"different"}))
        .await
        .is_err());
    let mut different = step;
    different.target = "https://substitution.test".into();
    assert!(repo
        .checkpoint("alice", "original", &different)
        .await
        .is_err());
    assert_eq!(
        repo.steps("alice", "original").await.expect("unchanged")[0].target,
        "https://operator.test"
    );
    repo.complete("alice", "original", &json!({"event":"original"}))
        .await
        .expect("complete");
    assert!(repo
        .complete("alice", "original", &json!({"event":"substitute"}))
        .await
        .is_err());
    assert!(repo
        .checkpoint("alice", "original", &checkpoint("later", "relay"))
        .await
        .is_err());
    assert!(repo
        .checkpoint("bob", "original", &checkpoint("later", "relay"))
        .await
        .is_err());
    assert_eq!(
        repo.operation("alice", "original")
            .await
            .expect("original result")
            .result,
        Some(json!({"event":"original"}))
    );
}

#[test]
fn durable_payload_never_restores_credentials_or_native_capabilities() {
    for payload in [
        json!({"selected_build":null}),
        json!({"nested":[{"selection_id":"expired"}]}),
        json!({"private_key":"never"}),
        json!({"file_path":"/private/game.zip"}),
        json!({"server":"https://publisher:secret@operator.test"}),
        json!({"markdown":"x".repeat(2 * 1024 * 1024)}),
    ] {
        assert!(validate_durable_payload(&payload).is_err());
    }
    assert!(validate_durable_payload(&json!({"artifact_hash":"ab".repeat(32),"profiles":[{"executable":"bin/game","arguments":["--safe"]}],"accepted_terms":["immutable"]})).is_ok());
}

#[test]
fn drafts_may_name_picked_build_files_but_nothing_more() {
    let picked = json!({"selections":[[1,{"selection_id":"2f9a1c34-5b6d-4e7f-8a9b-0c1d2e3f4a5b","safe_filename":"game.zip"}]]});
    assert!(validate_draft_payload(&picked).is_ok());
    // An operation intent still never carries one.
    assert!(validate_durable_payload(&picked).is_err());
    for payload in [
        json!({"selected_build":{"selection_id":"x","sha256":"ab"}}),
        json!({"file_path":"/private/game.zip"}),
        json!({"private_key":"never"}),
        json!({"server":"https://publisher:secret@operator.test"}),
    ] {
        assert!(validate_draft_payload(&payload).is_err());
    }
}

#[test]
fn reselected_archive_must_match_exact_canonical_pinned_digest() {
    let hash = "ab".repeat(32);
    assert!(verify_reselected_artifact(&hash, &hash).is_ok());
    assert!(verify_reselected_artifact(&hash, &"cd".repeat(32)).is_err());
    assert!(verify_reselected_artifact(&hash.to_uppercase(), &hash.to_uppercase()).is_err());
    assert!(verify_reselected_artifact("expired-handle", "expired-handle").is_err());
}

#[tokio::test]
async fn concurrent_draft_saves_admit_only_one_revision() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let db = Database::new(&temp.path().join("publisher.db"))
        .await
        .expect("database");
    let repo = PublisherRepository::new(db.pool().clone());
    let draft = PublisherDraft {
        draft_id: "store_page:game".into(),
        kind: "store_page".into(),
        payload: json!({"markdown":"original"}),
        revision: 0,
    };
    repo.save_draft("alice", &draft, None).await.expect("first");
    let (first, second) = tokio::join!(
        repo.save_draft("alice", &draft, Some(1)),
        repo.save_draft("alice", &draft, Some(1))
    );
    assert_ne!(first.is_ok(), second.is_ok());
    assert_eq!(repo.drafts("alice").await.expect("read")[0].revision, 2);
}

fn step(id: &str, kind: &str, intent: serde_json::Value) -> PublisherCheckpoint {
    PublisherCheckpoint {
        step_id: id.into(),
        kind: kind.into(),
        target: "https://operator.test".into(),
        intent,
        state: "prepared".into(),
        outcome: None,
        last_error: None,
    }
}

fn authorization(publisher: &str, d_tag: &str) -> serde_json::Value {
    json!({"kind":arcadestr_core::adp_protocol::FULFILLMENT_AUTHORIZATION_KIND,"tags":[["d","auth"],["a",format!("30402:{publisher}:{d_tag}")],["p","operator"],["status","active"]]})
}

#[test]
fn retained_identity_is_the_game_the_external_steps_named() {
    let alice = "a".repeat(64);
    assert_eq!(retained_game_identity(&alice, &[]), Ok(None));
    // A declaration names no game.
    let declared = step("distribution:x", "distribution", json!({"operator":"op"}));
    assert_eq!(
        retained_game_identity(&alice, &[declared.clone()]),
        Ok(None)
    );

    let steps = vec![
        declared,
        step("provision:x:new", "provision", json!({"scope":"new"})),
        step("signed:1035", "signed_event", authorization(&alice, "new")),
        step(
            "signed:30402:new",
            "signed_event",
            json!({"kind":30402,"tags":[["d","new"]]}),
        ),
        step(
            "upload:x",
            "upload",
            json!({"coordinate":format!("30402:{alice}:new")}),
        ),
    ];
    assert_eq!(
        retained_game_identity(&alice, &steps),
        Ok(Some("new".into()))
    );
}

#[test]
fn retained_identity_refuses_disagreeing_or_foreign_evidence() {
    let alice = "a".repeat(64);
    let bob = "b".repeat(64);
    let provisioned = step("provision:x:new", "provision", json!({"scope":"new"}));

    // Authorization for another game than the provisioned one.
    let forked = vec![
        provisioned.clone(),
        step(
            "signed:1035",
            "signed_event",
            authorization(&alice, "other"),
        ),
    ];
    assert!(retained_game_identity(&alice, &forked).is_err());
    // Authorization naming another publisher's listing.
    let foreign = vec![step(
        "signed:1035",
        "signed_event",
        authorization(&bob, "new"),
    )];
    assert!(retained_game_identity(&alice, &foreign).is_err());
    // Malformed evidence is refused, not skipped.
    for malformed in [
        step("provision:x", "provision", json!({})),
        step("provision:x", "provision", json!({"scope":""})),
        step("signed:30402", "signing", json!({"kind":30402,"tags":[]})),
        step(
            "signed:1035",
            "signing",
            json!({"kind":arcadestr_core::adp_protocol::FULFILLMENT_AUTHORIZATION_KIND,"tags":[["a","30402"]]}),
        ),
        step("upload:x", "upload", json!({"coordinate":"malformed"})),
    ] {
        assert!(
            retained_game_identity(&alice, &[malformed.clone()]).is_err(),
            "{malformed:?}"
        );
    }
}

#[tokio::test]
async fn settling_the_coordinate_follows_the_game_the_steps_set_up() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let path = temp.path().join("publisher.db");
    let db = Database::new(&path).await.expect("database");
    let repo = PublisherRepository::new(db.pool().clone());
    let alice = "a".repeat(64);
    let coordinate = |d_tag: &str| format!("30402:{alice}:{d_tag}");
    let mut op = operation("first-publish");
    op.coordinate = coordinate("provisional");
    repo.begin(&alice, &op).await.expect("begin");

    // Before any external step the publish may settle on a fresh identity.
    repo.settle_coordinate(&alice, "first-publish", &coordinate("minted"))
        .await
        .expect("settle before external steps");
    repo.checkpoint(
        &alice,
        "first-publish",
        &step("provision:x:minted", "provision", json!({"scope":"minted"})),
    )
    .await
    .expect("provision");

    // Afterwards only the provisioned game is accepted.
    assert!(repo
        .settle_coordinate(&alice, "first-publish", &coordinate("another"))
        .await
        .is_err());
    repo.settle_coordinate(&alice, "first-publish", &coordinate("minted"))
        .await
        .expect("same identity");
    // Malformed, foreign and other-account coordinates are refused.
    for bad in [
        "minted".to_string(),
        format!("30402:{}:minted", "b".repeat(64)),
        format!("30402:{alice}:"),
    ] {
        assert!(repo
            .settle_coordinate(&alice, "first-publish", &bad)
            .await
            .is_err());
    }
    assert!(repo
        .settle_coordinate(
            &"b".repeat(64),
            "first-publish",
            &format!("30402:{}:minted", "b".repeat(64))
        )
        .await
        .is_err());

    // The settled coordinate survives a restart.
    db.pool().close().await;
    let db = Database::new(&path).await.expect("restart");
    let repo = PublisherRepository::new(db.pool().clone());
    assert_eq!(
        repo.operation(&alice, "first-publish")
            .await
            .expect("operation")
            .coordinate,
        coordinate("minted")
    );

    // A completed operation is never rewritten.
    repo.complete(&alice, "first-publish", &json!({"done":true}))
        .await
        .expect("complete");
    assert!(repo
        .settle_coordinate(&alice, "first-publish", &coordinate("minted"))
        .await
        .is_err());
}

#[tokio::test]
async fn only_a_publish_that_never_signed_its_game_page_can_be_discarded() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let db = Database::new(&temp.path().join("publisher.db"))
        .await
        .expect("database");
    let repo = PublisherRepository::new(db.pool().clone());
    let alice = "a".repeat(64);

    // Set up a key and published an authorization, but no game page.
    repo.begin(&alice, &operation("stalled"))
        .await
        .expect("begin");
    repo.checkpoint(
        &alice,
        "stalled",
        &step("provision:x:game", "provision", json!({"scope":"game"})),
    )
    .await
    .expect("provision");
    repo.checkpoint(
        &alice,
        "stalled",
        &step(
            "signed:1035:x",
            "signed_event",
            authorization(&alice, "game"),
        ),
    )
    .await
    .expect("authorization");
    assert!(
        repo.discard("bob", "stalled").await.is_err(),
        "other account"
    );
    repo.discard(&alice, "stalled").await.expect("discard");
    let discarded = repo.operation(&alice, "stalled").await.expect("kept");
    assert_eq!(discarded.state, "discarded");
    // A discarded publish can't be continued or completed, or discarded twice.
    assert!(repo
        .checkpoint(
            &alice,
            "stalled",
            &step(
                "upload:x",
                "upload",
                json!({"coordinate":format!("30402:{alice}:game")})
            )
        )
        .await
        .is_err());
    assert!(repo.complete(&alice, "stalled", &json!({})).await.is_err());
    assert!(repo.discard(&alice, "stalled").await.is_err());

    // Once the game page was signed it may be live: finish, don't discard.
    repo.begin(&alice, &operation("signed"))
        .await
        .expect("begin");
    repo.checkpoint(
        &alice,
        "signed",
        &step(
            "signed:30402:game",
            "signed_event",
            json!({"kind":30402,"tags":[["d","game"]]}),
        ),
    )
    .await
    .expect("signed page");
    assert!(repo.discard(&alice, "signed").await.is_err());
    assert_eq!(
        repo.operation(&alice, "signed").await.expect("kept").state,
        "incomplete"
    );

    // Completed operations and other kinds are never discarded.
    repo.begin(&alice, &operation("done")).await.expect("begin");
    repo.complete(&alice, "done", &json!({}))
        .await
        .expect("complete");
    assert!(repo.discard(&alice, "done").await.is_err());
    let mut page = operation("page");
    page.kind = "store_page".into();
    repo.begin(&alice, &page).await.expect("begin");
    assert!(repo.discard(&alice, "page").await.is_err());
}

#[tokio::test]
async fn why_a_publish_stopped_is_kept_until_it_finishes() {
    use arcadestr_core::adp_publish_contract::PublishAdpListingError as Error;
    let temp = tempfile::tempdir().expect("temporary directory");
    let path = temp.path().join("publisher.db");
    let db = Database::new(&path).await.expect("database");
    let repo = PublisherRepository::new(db.pool().clone());
    let alice = "a".repeat(64);
    let timeout = Error::Relay {
        message: "relay query timed out".into(),
    };
    repo.begin(&alice, &operation("stalled"))
        .await
        .expect("begin");
    repo.record_stop(&alice, "stalled", &timeout)
        .await
        .expect("record");
    // Another account sees nothing; a later stop replaces the earlier one.
    assert!(repo.stop_reasons("bob").await.expect("bob").is_empty());
    let later = Error::Upload {
        message: "server refused the upload".into(),
    };
    repo.record_stop(&alice, "stalled", &later)
        .await
        .expect("replace");

    db.pool().close().await;
    let db = Database::new(&path).await.expect("restart");
    let repo = PublisherRepository::new(db.pool().clone());
    assert_eq!(
        repo.stop_reasons(&alice).await.expect("reasons"),
        vec![("stalled".to_string(), later)]
    );

    // Finishing clears it, and a finished operation can't get one again.
    repo.complete(&alice, "stalled", &json!({"done":true}))
        .await
        .expect("complete");
    assert!(repo.stop_reasons(&alice).await.expect("cleared").is_empty());
    repo.record_stop(&alice, "stalled", &timeout)
        .await
        .expect("ignored");
    assert!(repo
        .stop_reasons(&alice)
        .await
        .expect("still clear")
        .is_empty());

    // A discarded publish is history too.
    repo.begin(&alice, &operation("dropped"))
        .await
        .expect("begin");
    repo.record_stop(&alice, "dropped", &timeout)
        .await
        .expect("record");
    repo.discard(&alice, "dropped").await.expect("discard");
    assert!(repo.stop_reasons(&alice).await.expect("hidden").is_empty());
}

#[test]
fn stop_reasons_never_store_credentials_or_unbounded_text() {
    use arcadestr_core::adp_publish_contract::PublishAdpListingError as Error;
    let plain = Error::Relay {
        message: "relay query timed out".into(),
    };
    assert_eq!(storable_stop_reason(&plain), plain);
    let leaky = Error::Transport {
        message: "https://user:secret@operator.test/upload".into(),
    };
    let stored = storable_stop_reason(&leaky);
    assert!(!format!("{stored:?}").contains("secret"), "{stored:?}");
    let embedded = Error::Upload {
        message: "failed to reach https://user:secret@operator.test/upload: timed out".into(),
    };
    let stored = storable_stop_reason(&embedded);
    assert!(!format!("{stored:?}").contains("secret"), "{stored:?}");
    // Ordinary URLs are kept.
    let ordinary = Error::Upload {
        message: "failed to reach https://operator.test/upload: timed out".into(),
    };
    assert_eq!(storable_stop_reason(&ordinary), ordinary);
    let huge = Error::Other {
        message: "x".repeat(10_000),
    };
    match storable_stop_reason(&huge) {
        Error::Other { message } => assert_eq!(message.chars().count(), 300),
        other => panic!("unexpected {other:?}"),
    }
}
