//! Durable intent/checkpoints for the existing publisher pipeline, never an executor.
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublisherDraft {
    pub draft_id: String,
    pub kind: String,
    pub payload: Value,
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublisherOperation {
    pub operation_id: String,
    pub kind: String,
    pub coordinate: String,
    pub intent: Value,
    pub artifact_hash: Option<String>,
    pub state: String,
    pub result: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublisherCheckpoint {
    pub step_id: String,
    pub kind: String,
    pub target: String,
    pub intent: Value,
    pub state: String,
    pub outcome: Option<Value>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublisherRecoveryState {
    pub drafts: Vec<PublisherDraft>,
    pub operations: Vec<PublisherOperation>,
    pub checkpoints: Vec<(String, Vec<PublisherCheckpoint>)>,
    /// Why each unfinished operation last stopped, by operation ID.
    #[serde(default)]
    pub stop_reasons: Vec<(String, crate::adp_publish_contract::PublishAdpListingError)>,
}

/// Largest stop reason kept as is; a longer one keeps only its summary.
const MAX_STOP_REASON_BYTES: usize = 4096;

/// The stop reason to persist: the structured error when it is small, else
/// its first few hundred characters. Anything a draft couldn't hold (a
/// credential, a file path) is never stored.
pub fn storable_stop_reason(
    reason: &crate::adp_publish_contract::PublishAdpListingError,
) -> crate::adp_publish_contract::PublishAdpListingError {
    use crate::adp_publish_contract::PublishAdpListingError as Error;
    let summary = |text: String| Error::Other {
        message: text.chars().take(300).collect(),
    };
    let Ok(value) = serde_json::to_value(reason) else {
        return summary(reason.to_string());
    };
    // Error messages embed URLs mid-sentence, where the whole-string URL
    // check in `validate_draft_payload` can't see them.
    let embeds_credentials = value
        .to_string()
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | ')' | '<' | '>' | ','))
        .any(|token| {
            url::Url::parse(token.trim_end_matches(['.', ':', ';']))
                .is_ok_and(|url| !url.username().is_empty() || url.password().is_some())
        });
    if embeds_credentials || validate_draft_payload(&value).is_err() {
        return summary(
            "Stopped with an error whose details can't be stored on this device.".into(),
        );
    }
    if value.to_string().len() > MAX_STOP_REASON_BYTES {
        return summary(reason.to_string());
    }
    reason.clone()
}

pub fn verify_reselected_artifact(expected: &str, verified_actual: &str) -> Result<(), String> {
    if expected != verified_actual || crate::distribution::Sha256Digest::parse(expected).is_err() {
        return Err("Reselected archive does not match the original pinned digest".into());
    }
    Ok(())
}

/// Artifact digests an operation committed to when it leased new archives,
/// keyed by artifact ID. Stored canonically in `PublisherOperation::artifact_hash`.
pub type ArtifactPins = std::collections::BTreeMap<String, String>;

/// Canonical persisted form of the pins: a JSON object with sorted keys.
pub fn encode_artifact_pins(pins: &ArtifactPins) -> Result<String, String> {
    for (artifact_id, digest) in pins {
        crate::distribution::ArtifactId::parse(artifact_id)
            .map_err(|_| "Invalid pinned artifact ID".to_string())?;
        crate::distribution::Sha256Digest::parse(digest)
            .map_err(|_| "Invalid pinned artifact digest".to_string())?;
    }
    serde_json::to_string(pins).map_err(|_| "Invalid artifact pins".into())
}

/// Parses persisted pins, rejecting non-canonical IDs or digests.
pub fn decode_artifact_pins(value: &str) -> Result<ArtifactPins, String> {
    let pins: ArtifactPins =
        serde_json::from_str(value).map_err(|_| "Invalid pinned artifact record".to_string())?;
    if pins.is_empty() {
        return Err("Pinned artifact record is empty".into());
    }
    encode_artifact_pins(&pins)?;
    Ok(pins)
}

/// A reselected archive for `artifact_id` must reproduce its pinned digest.
pub fn verify_reselected_artifact_pin(
    pins: &ArtifactPins,
    artifact_id: &str,
    verified_actual: &str,
) -> Result<(), String> {
    let expected = pins.get(artifact_id).ok_or_else(|| {
        "Recovery cannot introduce an archive for an artifact the operation did not select"
            .to_string()
    })?;
    verify_reselected_artifact(expected, verified_actual)
}

#[cfg(test)]
mod artifact_pin_tests {
    use super::*;

    #[test]
    fn pins_round_trip_canonically_and_reject_hostile_values() {
        let mut pins = ArtifactPins::new();
        pins.insert("win".into(), "ab".repeat(32));
        pins.insert("linux".into(), "cd".repeat(32));
        let encoded = encode_artifact_pins(&pins).expect("encodes");
        assert_eq!(
            encoded,
            format!(
                r#"{{"linux":"{}","win":"{}"}}"#,
                "cd".repeat(32),
                "ab".repeat(32)
            )
        );
        assert_eq!(decode_artifact_pins(&encoded).expect("decodes"), pins);

        assert!(decode_artifact_pins("{}").is_err());
        assert!(decode_artifact_pins(&"ab".repeat(32)).is_err());
        assert!(decode_artifact_pins(&format!(r#"{{"Win":"{}"}}"#, "ab".repeat(32))).is_err());
        assert!(decode_artifact_pins(&format!(r#"{{"win":"{}"}}"#, "AB".repeat(32))).is_err());
    }

    #[test]
    fn reselection_must_match_the_pin_of_the_same_artifact() {
        let mut pins = ArtifactPins::new();
        pins.insert("win".into(), "ab".repeat(32));
        pins.insert("linux".into(), "cd".repeat(32));
        assert!(verify_reselected_artifact_pin(&pins, "win", &"ab".repeat(32)).is_ok());
        assert!(verify_reselected_artifact_pin(&pins, "linux", &"ab".repeat(32)).is_err());
        assert!(verify_reselected_artifact_pin(&pins, "mac", &"ab".repeat(32)).is_err());
    }
}

/// The `d` tag of `30402:<publisher>:<d>`, only when it names a listing of `publisher`.
pub fn listing_d_tag<'a>(publisher: &str, coordinate: &'a str) -> Option<&'a str> {
    let mut parts = coordinate.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("30402"), Some(author), Some(d_tag)) if author == publisher && !d_tag.is_empty() => {
            Some(d_tag)
        }
        _ => None,
    }
}

/// The game identifier a listing operation's external steps committed to,
/// or `None` while nothing names one yet.
///
/// Provisioning is scoped to it, and the signed listing (`d`) and its
/// distribution authorization (`a`) name it. Once any of these exists, the
/// operation can only finish under that identifier: anything else would leave
/// the provisioned key and the published authorization orphaned and publish a
/// second game. Steps naming different games, or another publisher's
/// listing, are refused.
pub fn retained_game_identity(
    publisher: &str,
    steps: &[PublisherCheckpoint],
) -> Result<Option<String>, String> {
    fn tag_value(event: &Value, name: &str) -> Option<String> {
        event.get("tags")?.as_array()?.iter().find_map(|tag| {
            let tag = tag.as_array()?;
            (tag.first()?.as_str()? == name)
                .then(|| tag.get(1)?.as_str().map(str::to_owned))
                .flatten()
        })
    }
    let mismatch = || "Retained publish steps name different games; no external action was taken";
    let mut identity: Option<String> = None;
    for step in steps {
        let named = match step.kind.as_str() {
            "provision" => Some(
                step.intent
                    .get("scope")
                    .and_then(Value::as_str)
                    .ok_or("Invalid retained provisioning step")?
                    .to_owned(),
            ),
            "signing" | "signed_event" => match step.intent.get("kind").and_then(Value::as_u64) {
                Some(30402) => Some(tag_value(&step.intent, "d").ok_or(mismatch())?),
                Some(k) if k == u64::from(crate::adp_protocol::FULFILLMENT_AUTHORIZATION_KIND) => {
                    let coordinate = tag_value(&step.intent, "a").ok_or(mismatch())?;
                    Some(
                        listing_d_tag(publisher, &coordinate)
                            .ok_or(mismatch())?
                            .to_owned(),
                    )
                }
                _ => None,
            },
            "upload" => {
                let coordinate = step
                    .intent
                    .get("coordinate")
                    .and_then(Value::as_str)
                    .ok_or("Invalid retained upload step")?;
                Some(
                    listing_d_tag(publisher, coordinate)
                        .ok_or(mismatch())?
                        .to_owned(),
                )
            }
            _ => None,
        };
        match (named, identity.as_deref()) {
            (Some(named), Some(known)) if named != known => return Err(mismatch().into()),
            (Some(named), None) if !named.is_empty() => identity = Some(named),
            (Some(_), None) => return Err(mismatch().into()),
            _ => {}
        }
    }
    Ok(identity)
}

/// A step that signed, or was about to sign, a game page (kind 30402). Once
/// one exists the page may be live, so the publish can't be discarded.
pub fn signs_game_page(step: &PublisherCheckpoint) -> bool {
    matches!(step.kind.as_str(), "signing" | "signed_event")
        && step.intent.get("kind").and_then(Value::as_u64) == Some(30402)
        || step.step_id.starts_with("signed:30402:")
        || step.step_id.starts_with("intent:signed:30402:")
}

/// Whether an unfinished publish may be discarded instead of finished.
pub fn can_discard(operation: &PublisherOperation, steps: &[PublisherCheckpoint]) -> bool {
    operation.kind == "listing"
        && operation.state == "incomplete"
        && !steps.iter().any(signs_game_page)
}

/// No native capability or credential can be restored from an operation.
pub fn validate_durable_payload(value: &Value) -> Result<(), String> {
    validate_payload(value, false)
}

/// What a saved draft may hold: as [`validate_durable_payload`], except that
/// it may name the build files picked for it by opaque selection ID. The
/// desktop keeps those selections bound to the publisher that picked them
/// and re-checks the file before any use, so the ID alone grants nothing.
/// Staged hashes (`selected_build`) and file paths are still refused.
pub fn validate_draft_payload(value: &Value) -> Result<(), String> {
    validate_payload(value, true)
}

fn validate_payload(value: &Value, allow_selection_ids: bool) -> Result<(), String> {
    if serde_json::to_vec(value)
        .map_err(|_| "Invalid publisher data")?
        .len()
        > 2 * 1024 * 1024
    {
        return Err("Publisher draft exceeds 2 MiB".into());
    }
    fn walk(value: &Value, depth: usize, allow_selection_ids: bool) -> Result<(), String> {
        if depth > 64 {
            return Err("Publisher data is too deeply nested".into());
        }
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    let key = key.to_ascii_lowercase();
                    let forbidden = matches!(
                        key.as_str(),
                        "nsec"
                            | "private_key"
                            | "secret_key"
                            | "password"
                            | "download_token"
                            | "authorization_header"
                            | "selected_build"
                            | "file_path"
                    ) || (key == "selection_id" && !allow_selection_ids);
                    if forbidden {
                        return Err(
                            "Publisher data contains a credential or ephemeral archive capability"
                                .into(),
                        );
                    }
                    walk(value, depth + 1, allow_selection_ids)?;
                }
            }
            Value::Array(values) => {
                for value in values {
                    walk(value, depth + 1, allow_selection_ids)?;
                }
            }
            Value::String(value)
                if url::Url::parse(value)
                    .is_ok_and(|url| !url.username().is_empty() || url.password().is_some()) =>
            {
                return Err("Publisher data contains a credential-bearing URL".into());
            }
            _ => {}
        }
        Ok(())
    }
    walk(value, 0, allow_selection_ids)
}

#[cfg(feature = "native")]
pub mod repository {
    use super::*;
    use sqlx::{Row, SqlitePool};

    #[derive(Clone)]
    pub struct PublisherRepository {
        pool: SqlitePool,
    }
    impl PublisherRepository {
        pub fn new(pool: SqlitePool) -> Self {
            Self { pool }
        }

        pub async fn save_draft(
            &self,
            publisher: &str,
            draft: &PublisherDraft,
            expected: Option<u64>,
        ) -> Result<u64, String> {
            validate_draft_payload(&draft.payload)?;
            if draft.draft_id.is_empty()
                || draft.draft_id.len() > 256
                || !matches!(draft.kind.as_str(), "listing" | "store_page")
            {
                return Err("Invalid publisher draft identity".into());
            }
            let next = expected
                .unwrap_or(0)
                .checked_add(1)
                .ok_or("Draft revision overflow")?;
            let next = i64::try_from(next).map_err(|_| "Draft revision overflow")?;
            let payload = serde_json::to_string(&draft.payload).map_err(|_| "Invalid draft")?;
            let changed = if let Some(expected) = expected {
                sqlx::query("UPDATE publisher_drafts SET payload_json=?, revision=?, updated_at=unixepoch() WHERE publisher=? AND draft_id=? AND kind=? AND revision=?")
                    .bind(payload).bind(next).bind(publisher).bind(&draft.draft_id).bind(&draft.kind).bind(i64::try_from(expected).map_err(|_| "Invalid draft revision")?)
                    .execute(&self.pool).await.map_err(db)?.rows_affected()
            } else {
                sqlx::query("INSERT INTO publisher_drafts(publisher,draft_id,kind,payload_json,revision,updated_at) VALUES(?,?,?,?,?,unixepoch()) ON CONFLICT DO NOTHING")
                    .bind(publisher).bind(&draft.draft_id).bind(&draft.kind).bind(payload).bind(next).execute(&self.pool).await.map_err(db)?.rows_affected()
            };
            if changed != 1 {
                return Err("Draft changed on this device; restore it before saving again".into());
            }
            Ok(next as u64)
        }

        /// Removes one draft only when the caller observed its current revision,
        /// so a stale editor cannot delete a newer draft written elsewhere.
        pub async fn delete_draft(
            &self,
            publisher: &str,
            draft_id: &str,
            kind: &str,
            expected: u64,
        ) -> Result<(), String> {
            let expected = i64::try_from(expected).map_err(|_| "Invalid draft revision")?;
            let changed = sqlx::query("DELETE FROM publisher_drafts WHERE publisher=? AND draft_id=? AND kind=? AND revision=?")
                .bind(publisher).bind(draft_id).bind(kind).bind(expected)
                .execute(&self.pool).await.map_err(db)?.rows_affected();
            if changed != 1 {
                return Err("Draft changed on this device or no longer exists".into());
            }
            Ok(())
        }

        pub async fn drafts(&self, publisher: &str) -> Result<Vec<PublisherDraft>, String> {
            sqlx::query("SELECT draft_id,kind,payload_json,revision FROM publisher_drafts WHERE publisher=? ORDER BY updated_at DESC")
                .bind(publisher).fetch_all(&self.pool).await.map_err(db)?.into_iter().map(|row| Ok(PublisherDraft {
                    draft_id: row.get("draft_id"), kind: row.get("kind"),
                    payload: serde_json::from_str(&row.get::<String,_>("payload_json")).map_err(|_| "Stored draft is invalid")?,
                    revision: row.get::<i64,_>("revision") as u64,
                })).collect()
        }

        pub async fn begin(
            &self,
            publisher: &str,
            operation: &PublisherOperation,
        ) -> Result<(), String> {
            validate_durable_payload(&operation.intent)?;
            let changed = sqlx::query("INSERT INTO publisher_operations(publisher,operation_id,kind,coordinate,intent_json,artifact_hash,state,updated_at) VALUES(?,?,?,?,?,?,'incomplete',unixepoch()) ON CONFLICT DO NOTHING")
                .bind(publisher).bind(&operation.operation_id).bind(&operation.kind).bind(&operation.coordinate)
                .bind(serde_json::to_string(&operation.intent).map_err(|_| "Invalid publisher intent")?).bind(&operation.artifact_hash)
                .execute(&self.pool).await.map_err(db)?.rows_affected();
            if changed != 1 {
                return Err("Operation already exists; reconcile it from Publisher recovery instead of starting it again".into());
            }
            Ok(())
        }

        pub async fn operations(&self, publisher: &str) -> Result<Vec<PublisherOperation>, String> {
            sqlx::query(
                "SELECT * FROM publisher_operations WHERE publisher=? ORDER BY updated_at DESC",
            )
            .bind(publisher)
            .fetch_all(&self.pool)
            .await
            .map_err(db)?
            .into_iter()
            .map(|row| {
                Ok(PublisherOperation {
                    operation_id: row.get("operation_id"),
                    kind: row.get("kind"),
                    coordinate: row.get("coordinate"),
                    intent: serde_json::from_str(&row.get::<String, _>("intent_json"))
                        .map_err(|_| "Invalid stored intent")?,
                    artifact_hash: row.get("artifact_hash"),
                    state: row.get("state"),
                    result: row
                        .get::<Option<String>, _>("result_json")
                        .map(|s| serde_json::from_str(&s))
                        .transpose()
                        .map_err(|_| "Invalid stored result")?,
                })
            })
            .collect()
        }

        pub async fn operation(
            &self,
            publisher: &str,
            id: &str,
        ) -> Result<PublisherOperation, String> {
            self.operations(publisher)
                .await?
                .into_iter()
                .find(|op| op.operation_id == id)
                .ok_or("Publisher operation unavailable for this account".into())
        }

        pub async fn checkpoint(
            &self,
            publisher: &str,
            operation: &str,
            step: &PublisherCheckpoint,
        ) -> Result<(), String> {
            let mut tx = self.pool.begin().await.map_err(db)?;
            // Immutable step intent and operation ownership are checked in the same transaction.
            let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM publisher_operations WHERE publisher=? AND operation_id=? AND state='incomplete'")
                .bind(publisher).bind(operation).fetch_one(&mut *tx).await.map_err(db)?;
            if exists != 1 {
                return Err("Publisher operation is missing or already completed".into());
            }
            let intent = serde_json::to_string(&step.intent).map_err(|_| "Invalid checkpoint")?;
            sqlx::query("INSERT INTO publisher_checkpoints(publisher,operation_id,step_id,kind,target,intent_json,state,updated_at) VALUES(?,?,?,?,?,?,'prepared',unixepoch()) ON CONFLICT DO NOTHING")
                .bind(publisher).bind(operation).bind(&step.step_id).bind(&step.kind).bind(&step.target).bind(&intent)
                .execute(&mut *tx).await.map_err(db)?;
            let row = sqlx::query("SELECT kind,target,intent_json FROM publisher_checkpoints WHERE publisher=? AND operation_id=? AND step_id=?")
                .bind(publisher).bind(operation).bind(&step.step_id).fetch_one(&mut *tx).await.map_err(db)?;
            if row.get::<String, _>("kind") != step.kind
                || row.get::<String, _>("target") != step.target
                || serde_json::from_str::<Value>(&row.get::<String, _>("intent_json"))
                    .map_err(|_| "Invalid checkpoint")?
                    != step.intent
            {
                return Err(
                    "Checkpoint intent changed; the original signed publication is immutable"
                        .into(),
                );
            }
            tx.commit().await.map_err(db)
        }

        pub async fn acknowledge(
            &self,
            publisher: &str,
            operation: &str,
            step: &str,
            outcome: &Value,
        ) -> Result<(), String> {
            let value = serde_json::to_string(outcome).map_err(|_| "Invalid publisher result")?;
            let changed = sqlx::query("UPDATE publisher_checkpoints SET state='acknowledged',outcome_json=?,updated_at=unixepoch() WHERE publisher=? AND operation_id=? AND step_id=? AND (outcome_json IS NULL OR outcome_json=?)")
                .bind(&value).bind(publisher).bind(operation).bind(step).bind(&value).execute(&self.pool).await.map_err(db)?.rows_affected();
            if changed != 1 {
                return Err("Checkpoint result conflicts with retained evidence".into());
            }
            Ok(())
        }

        pub async fn record_failure(
            &self,
            publisher: &str,
            operation: &str,
            step: &str,
            safe_message: &str,
        ) -> Result<(), String> {
            let changed = sqlx::query("UPDATE publisher_checkpoints SET last_error=?,updated_at=unixepoch() WHERE publisher=? AND operation_id=? AND step_id=?")
                .bind(safe_message).bind(publisher).bind(operation).bind(step).execute(&self.pool).await.map_err(db)?.rows_affected();
            if changed != 1 {
                return Err("Publisher checkpoint is unavailable for this account".into());
            }
            Ok(())
        }

        pub async fn steps(
            &self,
            publisher: &str,
            operation: &str,
        ) -> Result<Vec<PublisherCheckpoint>, String> {
            sqlx::query(STEPS_QUERY)
                .bind(publisher)
                .bind(operation)
                .fetch_all(&self.pool)
                .await
                .map_err(db)?
                .iter()
                .map(checkpoint_from_row)
                .collect()
        }

        /// Records why an unfinished operation stopped, replacing the previous
        /// reason. Failures often happen between steps, where no checkpoint
        /// records them. A finished or discarded operation is left as is.
        pub async fn record_stop(
            &self,
            publisher: &str,
            operation: &str,
            reason: &crate::adp_publish_contract::PublishAdpListingError,
        ) -> Result<(), String> {
            let reason = serde_json::to_string(&storable_stop_reason(reason))
                .map_err(|_| "Invalid stop reason")?;
            sqlx::query("UPDATE publisher_operations SET stop_reason=? WHERE publisher=? AND operation_id=? AND state='incomplete'")
                .bind(reason).bind(publisher).bind(operation)
                .execute(&self.pool).await.map_err(db)?;
            Ok(())
        }

        /// Why each unfinished operation of `publisher` last stopped.
        /// Unreadable reasons are skipped rather than hiding the others.
        pub async fn stop_reasons(
            &self,
            publisher: &str,
        ) -> Result<Vec<(String, crate::adp_publish_contract::PublishAdpListingError)>, String>
        {
            Ok(sqlx::query("SELECT operation_id,stop_reason FROM publisher_operations WHERE publisher=? AND state='incomplete' AND stop_reason IS NOT NULL ORDER BY updated_at DESC")
                .bind(publisher)
                .fetch_all(&self.pool)
                .await
                .map_err(db)?
                .iter()
                .filter_map(|row| {
                    let reason = serde_json::from_str(&row.get::<String, _>("stop_reason")).ok()?;
                    Some((row.get("operation_id"), reason))
                })
                .collect())
        }

        /// Abandons an unfinished listing publish, keeping its record.
        ///
        /// Only allowed while its game page was never signed: once it was,
        /// it may already be live, and the publish must be finished instead.
        /// Steps that already happened elsewhere (a provisioned key, a
        /// published authorization) stay as they are; a discarded operation
        /// can't be resumed, checkpointed or completed.
        pub async fn discard(&self, publisher: &str, operation: &str) -> Result<(), String> {
            let mut tx = self.pool.begin().await.map_err(db)?;
            let steps = sqlx::query(STEPS_QUERY)
                .bind(publisher)
                .bind(operation)
                .fetch_all(&mut *tx)
                .await
                .map_err(db)?
                .iter()
                .map(checkpoint_from_row)
                .collect::<Result<Vec<_>, String>>()?;
            if steps.iter().any(signs_game_page) {
                return Err("This publish already signed its game page, so it may be live. Finish it instead of discarding it".into());
            }
            let changed = sqlx::query("UPDATE publisher_operations SET state='discarded',updated_at=unixepoch() WHERE publisher=? AND operation_id=? AND kind='listing' AND state='incomplete'")
                .bind(publisher).bind(operation)
                .execute(&mut *tx).await.map_err(db)?.rows_affected();
            if changed != 1 {
                return Err("Only an unfinished game publish can be discarded".into());
            }
            tx.commit().await.map_err(db)
        }

        /// Records the game coordinate a listing operation settled on.
        ///
        /// A first publish may mint a new identifier after the operation
        /// began, so the coordinate recorded by `begin` is provisional until
        /// the pipeline settles it, which it does before any external step.
        /// Once retained steps name a game, only that game's coordinate is
        /// accepted: finishing elsewhere would orphan them.
        pub async fn settle_coordinate(
            &self,
            publisher: &str,
            operation: &str,
            coordinate: &str,
        ) -> Result<(), String> {
            let d_tag = listing_d_tag(publisher, coordinate)
                .ok_or("Invalid game coordinate for this publisher")?;
            let mut tx = self.pool.begin().await.map_err(db)?;
            let steps = sqlx::query(STEPS_QUERY)
                .bind(publisher)
                .bind(operation)
                .fetch_all(&mut *tx)
                .await
                .map_err(db)?
                .iter()
                .map(checkpoint_from_row)
                .collect::<Result<Vec<_>, String>>()?;
            if let Some(retained) = retained_game_identity(publisher, &steps)? {
                if retained != d_tag {
                    return Err("This publish already set up a different game identifier; it can only be finished under that one. No external action was taken".into());
                }
            }
            let changed = sqlx::query("UPDATE publisher_operations SET coordinate=?,updated_at=unixepoch() WHERE publisher=? AND operation_id=? AND kind='listing' AND state='incomplete'")
                .bind(coordinate).bind(publisher).bind(operation)
                .execute(&mut *tx).await.map_err(db)?.rows_affected();
            if changed != 1 {
                return Err("Publisher operation is missing or already completed".into());
            }
            tx.commit().await.map_err(db)
        }

        pub async fn complete(
            &self,
            publisher: &str,
            operation: &str,
            result: &Value,
        ) -> Result<(), String> {
            let result = serde_json::to_string(result).map_err(|_| "Invalid result")?;
            let changed = sqlx::query("UPDATE publisher_operations SET state='complete',result_json=?,stop_reason=NULL,updated_at=unixepoch() WHERE publisher=? AND operation_id=? AND state<>'discarded' AND (result_json IS NULL OR result_json=?)")
                .bind(&result).bind(publisher).bind(operation).bind(&result).execute(&self.pool).await.map_err(db)?.rows_affected();
            if changed != 1 {
                return Err("Completed publisher result conflicts with retained evidence".into());
            }
            Ok(())
        }
    }
    /// The UI gets a fixed message; the cause goes to the log so a failure
    /// (a locked database, an exhausted pool, a schema problem) can be told apart.
    const STEPS_QUERY: &str = "SELECT * FROM publisher_checkpoints WHERE publisher=? AND operation_id=? ORDER BY updated_at,step_id";

    fn checkpoint_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<PublisherCheckpoint, String> {
        Ok(PublisherCheckpoint {
            step_id: row.get("step_id"),
            kind: row.get("kind"),
            target: row.get("target"),
            state: row.get("state"),
            intent: serde_json::from_str(&row.get::<String, _>("intent_json"))
                .map_err(|_| "Invalid checkpoint")?,
            outcome: row
                .get::<Option<String>, _>("outcome_json")
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|_| "Invalid checkpoint result")?,
            last_error: row.get("last_error"),
        })
    }

    fn db(error: sqlx::Error) -> String {
        tracing::warn!(error = %error, "publisher database operation failed");
        "Couldn't read or save publishing data on this device. Nothing was sent; try again.".into()
    }
}
