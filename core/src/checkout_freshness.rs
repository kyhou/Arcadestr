//! Arcadestr freshness policy for signed paid-listing evidence before
//! irreversible payments. This is local client policy (ADP-01 §Relay
//! availability leaves the policy to implementations), never a claim of global
//! relay consensus or completeness. See `docs/adr/0001-relay-evidence.md`.
//!
//! Evidence comes from [`crate::relay_evidence`]: one observation per relay in
//! a query set fixed before querying (trusted relays plus the publisher's
//! declared write relays). The policy:
//!
//! 1. Candidates: every correctly signed kind:30402 revision of exactly this
//!    coordinate, from any relay in any state, plus revisions this device
//!    already retained (a withholding relay cannot roll back below them).
//! 2. Selection: NIP-01 replaceable ordering (newest `created_at`, then lowest
//!    id). A different revision with the same timestamp is an ambiguous
//!    conflict. A pinned revision that is not the selected one is superseded.
//! 3. Replication: the selected revision must be returned, with EOSE, by at
//!    least `min_replica_operators` distinct operator groups from the query
//!    set, at least `min_trusted_replica_operators` of them trusted.
//! 4. Publisher coverage: when the publisher declared write relays, at least
//!    one of their operator groups must complete (an empty answer counts: the
//!    publisher writes there, so it is meaningful negative evidence).
//!
//! Failing 3 or 4 is *unavailable* evidence, never a claim that the listing is
//! stale. Relays outside the query set never count, so adding or removing URLs
//! elsewhere cannot satisfy or weaken the policy, and relays that failed stay
//! in the evidence rather than leaving a denominator.
use crate::relay_evidence::{RelayEvidence, RelayOutcome};
use nostr::{Event, EventId, Kind, PublicKey};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreshnessPolicy {
    min_replica_operators: usize,
    min_trusted_replica_operators: usize,
}

impl FreshnessPolicy {
    /// Two independent operators hold the revision, one of them trusted.
    pub const STANDARD: Self = Self {
        min_replica_operators: 2,
        min_trusted_replica_operators: 1,
    };

    pub fn standard() -> Self {
        Self::STANDARD
    }

    /// Only for an explicitly configured development relay set (debug relays),
    /// which typically has one local relay. Never selected automatically.
    pub fn development_single_operator() -> Self {
        Self {
            min_replica_operators: 1,
            min_trusted_replica_operators: 1,
        }
    }

    /// Raises requirements; values below the current ones are ignored, so
    /// configuration can only tighten the policy.
    pub fn tightened(self, min_replica_operators: usize) -> Self {
        Self {
            min_replica_operators: self.min_replica_operators.max(min_replica_operators),
            ..self
        }
    }

    pub fn min_replica_operators(&self) -> usize {
        self.min_replica_operators
    }
}

/// Why evidence was insufficient. None of these says the listing is stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EvidenceShortfall {
    /// No relay in the query set completed the query.
    NoRelayAnswered { asked: usize },
    /// No trusted relay returned the selected revision.
    NoTrustedReplica,
    /// Too few independent operators returned the selected revision.
    TooFewReplicas { operators: usize, required: usize },
    /// The publisher declared write relays, and none of them answered.
    PublisherRelaysUnanswered { declared: usize },
    /// Nothing was found, and too few relays answered to call it absent.
    AbsenceUnconfirmed { operators: usize, required: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListingFreshness {
    Current {
        event: Box<Event>,
        replica_operators: Vec<String>,
    },
    Unavailable(EvidenceShortfall),
    /// Confirmed absent under the same coverage required for currency.
    NotFound,
    Superseded {
        pinned: EventId,
        newer: EventId,
    },
    Conflicting {
        a: EventId,
        b: EventId,
    },
}

impl ListingFreshness {
    pub fn current(&self) -> Option<&Event> {
        match self {
            Self::Current { event, .. } => Some(event),
            _ => None,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Current {
                event,
                replica_operators,
            } => format!(
                "current revision {} (held by {})",
                event.id,
                replica_operators.join(", ")
            ),
            Self::Unavailable(shortfall) => match shortfall {
                EvidenceShortfall::NoRelayAnswered { asked } => format!(
                    "couldn't check the listing: none of the {asked} relays asked answered"
                ),
                EvidenceShortfall::NoTrustedReplica => {
                    "couldn't confirm the listing: none of your relays holds this revision".into()
                }
                EvidenceShortfall::TooFewReplicas {
                    operators,
                    required,
                } => format!(
                    "couldn't confirm the listing: {operators} independent relay operator(s) hold this revision, {required} needed"
                ),
                EvidenceShortfall::PublisherRelaysUnanswered { declared } => format!(
                    "couldn't confirm the listing: none of the publisher's {declared} relay(s) answered"
                ),
                EvidenceShortfall::AbsenceUnconfirmed {
                    operators,
                    required,
                } => format!(
                    "the listing wasn't found, but only {operators} independent relay operator(s) answered ({required} needed to be sure)"
                ),
            },
            Self::NotFound => "no signed listing revision was found".into(),
            Self::Superseded { newer, .. } => {
                format!("the listing was revised ({newer}); review and approve the new terms")
            }
            Self::Conflicting { .. } => {
                "conflicting listing revisions share the same timestamp".into()
            }
        }
    }
}

/// One row per relay asked, for diagnostics and the publisher/buyer UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelayDiagnostic {
    pub url: String,
    pub operator: String,
    pub trusted: bool,
    pub publisher_write: bool,
    pub outcome: RelayOutcome,
    /// Returned the revision the policy selected.
    pub holds_selected: bool,
    /// Newest revision of the coordinate this relay returned, if any.
    pub newest_seen: Option<String>,
    pub elapsed_ms: u64,
}

pub(crate) fn coordinate_parts(coordinate: &str) -> Option<(PublicKey, &str)> {
    let mut parts = coordinate.splitn(3, ':');
    if parts.next()? != "30402" {
        return None;
    }
    let author = PublicKey::from_hex(parts.next()?).ok()?;
    let identifier = parts.next().filter(|d| !d.is_empty())?;
    Some((author, identifier))
}

fn is_revision_of(event: &Event, author: PublicKey, identifier: &str) -> bool {
    let identifiers = event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().is_some_and(|name| name == "d"))
        .collect::<Vec<_>>();
    event.kind == Kind::Custom(30402)
        && event.pubkey == author
        && identifiers.len() == 1
        && identifiers[0].as_slice().get(1).map(String::as_str) == Some(identifier)
        && event.verify().is_ok()
}

/// NIP-01 replaceable ordering: newer first, ties by lowest id.
fn newer_first(a: &Event, b: &Event) -> std::cmp::Ordering {
    b.created_at
        .cmp(&a.created_at)
        .then_with(|| a.id.cmp(&b.id))
}

pub fn evaluate_checkout_listing(
    coordinate: &str,
    pinned: Option<EventId>,
    evidence: &RelayEvidence,
    retained: &[Event],
    policy: FreshnessPolicy,
) -> ListingFreshness {
    let Some((author, identifier)) = coordinate_parts(coordinate) else {
        return ListingFreshness::NotFound;
    };
    let mut candidates = evidence
        .all_events()
        .chain(retained)
        .filter(|e| is_revision_of(e, author, identifier))
        .collect::<Vec<_>>();
    candidates.sort_by(|a, b| newer_first(a, b));
    candidates.dedup_by(|a, b| a.id == b.id);

    let sources = evidence
        .observations
        .iter()
        .filter(|o| o.roles.is_evidence_source())
        .collect::<Vec<_>>();
    let declared = evidence
        .publisher_relays
        .as_ref()
        .map(Vec::len)
        .unwrap_or(0);
    let publisher_answered = !evidence.completed_publisher_operators().is_empty();
    let publisher_covered = declared == 0 || publisher_answered;

    let Some(selected) = candidates.first().copied() else {
        let completed = sources
            .iter()
            .filter(|o| o.outcome.is_completed())
            .map(|o| o.operator.as_str())
            .collect::<BTreeSet<_>>();
        if completed.is_empty() {
            return ListingFreshness::Unavailable(EvidenceShortfall::NoRelayAnswered {
                asked: sources.len(),
            });
        }
        if completed.len() < policy.min_replica_operators
            || evidence.completed_trusted_operators().len() < policy.min_trusted_replica_operators
        {
            return ListingFreshness::Unavailable(EvidenceShortfall::AbsenceUnconfirmed {
                operators: completed.len(),
                required: policy.min_replica_operators,
            });
        }
        if !publisher_covered {
            return ListingFreshness::Unavailable(EvidenceShortfall::PublisherRelaysUnanswered {
                declared,
            });
        }
        return ListingFreshness::NotFound;
    };
    if let Some(rival) = candidates
        .iter()
        .skip(1)
        .find(|event| event.created_at == selected.created_at)
    {
        return ListingFreshness::Conflicting {
            a: selected.id,
            b: rival.id,
        };
    }
    if let Some(pinned) = pinned.filter(|pinned| *pinned != selected.id) {
        return ListingFreshness::Superseded {
            pinned,
            newer: selected.id,
        };
    }

    let replicas = sources
        .iter()
        .filter(|o| o.outcome.is_completed() && o.events.iter().any(|e| e.id == selected.id))
        .collect::<Vec<_>>();
    if replicas.is_empty() && !sources.iter().any(|o| o.outcome.is_completed()) {
        return ListingFreshness::Unavailable(EvidenceShortfall::NoRelayAnswered {
            asked: sources.len(),
        });
    }
    let trusted_replicas = replicas
        .iter()
        .filter(|o| o.roles.trusted)
        .map(|o| o.operator.as_str())
        .collect::<BTreeSet<_>>();
    if trusted_replicas.len() < policy.min_trusted_replica_operators {
        return ListingFreshness::Unavailable(EvidenceShortfall::NoTrustedReplica);
    }
    let replica_operators = replicas
        .iter()
        .map(|o| o.operator.clone())
        .collect::<BTreeSet<_>>();
    if replica_operators.len() < policy.min_replica_operators {
        return ListingFreshness::Unavailable(EvidenceShortfall::TooFewReplicas {
            operators: replica_operators.len(),
            required: policy.min_replica_operators,
        });
    }
    if !publisher_covered {
        return ListingFreshness::Unavailable(EvidenceShortfall::PublisherRelaysUnanswered {
            declared,
        });
    }
    ListingFreshness::Current {
        event: Box::new(selected.clone()),
        replica_operators: replica_operators.into_iter().collect(),
    }
}

/// Replication of one exact, immutable event (for example a just-published
/// authorization or campaign event): the same replica rule as listings, at
/// least `min_replica_operators` operator groups from the query set returned
/// it with EOSE, one of them trusted. `None` means replicated.
pub fn event_replication_shortfall(
    evidence: &RelayEvidence,
    id: EventId,
    policy: FreshnessPolicy,
) -> Option<EvidenceShortfall> {
    let sources = evidence
        .observations
        .iter()
        .filter(|o| o.roles.is_evidence_source())
        .collect::<Vec<_>>();
    if !sources.iter().any(|o| o.outcome.is_completed()) {
        return Some(EvidenceShortfall::NoRelayAnswered {
            asked: sources.len(),
        });
    }
    let holders = sources
        .iter()
        .filter(|o| o.outcome.is_completed() && o.events.iter().any(|e| e.id == id))
        .collect::<Vec<_>>();
    let trusted = holders
        .iter()
        .filter(|o| o.roles.trusted)
        .map(|o| o.operator.as_str())
        .collect::<BTreeSet<_>>();
    if trusted.len() < policy.min_trusted_replica_operators {
        return Some(EvidenceShortfall::NoTrustedReplica);
    }
    let operators = holders
        .iter()
        .map(|o| o.operator.as_str())
        .collect::<BTreeSet<_>>();
    (operators.len() < policy.min_replica_operators).then_some(EvidenceShortfall::TooFewReplicas {
        operators: operators.len(),
        required: policy.min_replica_operators,
    })
}

/// Publication outcome for one event: per-relay acknowledgements merged with a
/// later read-back on fresh queries. `replicated` is true only when the
/// read-back satisfies the same policy buyers apply at checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicationReport {
    pub event_id: String,
    pub replicated: bool,
    /// User-facing explanation when not replicated.
    pub shortfall: Option<String>,
    pub relays: Vec<PublicationRelay>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicationRelay {
    pub url: String,
    pub operator: Option<String>,
    /// `Some(true)` OK true, `Some(false)` rejected, `None` not sent to it.
    pub accepted: Option<bool>,
    /// The relay's rejection or failure message (NIP-01 prefix kept).
    pub error: Option<String>,
    /// Read-back outcome on a fresh query, when the relay was asked.
    pub read_back: Option<RelayOutcome>,
    /// The read-back returned the exact event.
    pub holds_event: bool,
}

impl PublicationReport {
    /// Builds the report. `acks` are (url, accepted, error) from publishing;
    /// URLs are matched to read-back observations by canonical form.
    pub fn new(
        id: EventId,
        acks: &[(String, bool, Option<String>)],
        evidence: &RelayEvidence,
        shortfall: Option<String>,
    ) -> Self {
        let key = |url: &str| url.trim_end_matches('/').to_ascii_lowercase();
        let mut relays = acks
            .iter()
            .map(|(url, accepted, error)| {
                let observed = evidence
                    .observations
                    .iter()
                    .find(|o| key(&o.url) == key(url));
                PublicationRelay {
                    url: url.clone(),
                    operator: observed.map(|o| o.operator.clone()),
                    accepted: Some(*accepted),
                    error: error.clone(),
                    read_back: observed.map(|o| o.outcome.clone()),
                    holds_event: observed.is_some_and(|o| {
                        o.outcome.is_completed() && o.events.iter().any(|e| e.id == id)
                    }),
                }
            })
            .collect::<Vec<_>>();
        for o in &evidence.observations {
            if !relays.iter().any(|r| key(&r.url) == key(&o.url)) {
                relays.push(PublicationRelay {
                    url: o.url.clone(),
                    operator: Some(o.operator.clone()),
                    accepted: None,
                    error: None,
                    read_back: Some(o.outcome.clone()),
                    holds_event: o.outcome.is_completed() && o.events.iter().any(|e| e.id == id),
                });
            }
        }
        relays.sort_by(|a, b| a.url.cmp(&b.url));
        Self {
            event_id: id.to_hex(),
            replicated: shortfall.is_none(),
            shortfall,
            relays,
        }
    }

    /// One-line summary, e.g. "accepted by 4 of 6 relays; held by 3 operators;
    /// rejected: wss://x (blocked: kind not allowed)".
    pub fn summary(&self) -> String {
        let sent = self.relays.iter().filter(|r| r.accepted.is_some()).count();
        let accepted = self
            .relays
            .iter()
            .filter(|r| r.accepted == Some(true))
            .count();
        let holders = self
            .relays
            .iter()
            .filter(|r| r.holds_event)
            .filter_map(|r| r.operator.clone())
            .collect::<BTreeSet<_>>()
            .len();
        let rejected = self
            .relays
            .iter()
            .filter(|r| r.accepted == Some(false))
            .map(|r| match &r.error {
                Some(error) => format!("{} ({error})", r.url),
                None => r.url.clone(),
            })
            .collect::<Vec<_>>();
        let accepted_unreadable = self
            .relays
            .iter()
            .filter(|r| r.accepted == Some(true) && !r.holds_event)
            .map(|r| r.url.clone())
            .collect::<Vec<_>>();
        let mut parts = vec![
            format!("accepted by {accepted} of {sent} relays"),
            format!("read back from {holders} independent operator(s)"),
        ];
        if !rejected.is_empty() {
            parts.push(format!("rejected: {}", rejected.join(", ")));
        }
        if !accepted_unreadable.is_empty() {
            parts.push(format!(
                "accepted but not read back: {}",
                accepted_unreadable.join(", ")
            ));
        }
        parts.join("; ")
    }
}

/// Per-relay diagnostic rows for a coordinate, relative to `selected`.
pub fn listing_diagnostics(
    coordinate: &str,
    evidence: &RelayEvidence,
    selected: Option<EventId>,
) -> Vec<RelayDiagnostic> {
    let parts = coordinate_parts(coordinate);
    evidence
        .observations
        .iter()
        .map(|o| {
            let newest = parts.and_then(|(author, identifier)| {
                o.events
                    .iter()
                    .filter(|e| is_revision_of(e, author, identifier))
                    .min_by(|a, b| newer_first(a, b))
            });
            RelayDiagnostic {
                url: o.url.clone(),
                operator: o.operator.clone(),
                trusted: o.roles.trusted,
                publisher_write: o.roles.publisher_write,
                outcome: o.outcome.clone(),
                holds_selected: selected.is_some_and(|id| {
                    o.outcome.is_completed() && o.events.iter().any(|e| e.id == id)
                }),
                newest_seen: newest.map(|e| e.id.to_hex()),
                elapsed_ms: o.elapsed_ms,
            }
        })
        .collect()
}

/// A concise, user-facing summary of relays that did not answer, grouped by
/// reason, e.g. "unreachable: nos.lol, nostr.mom; requires sign-in: x".
pub fn unanswered_summary(evidence: &RelayEvidence) -> Option<String> {
    let mut by_reason: std::collections::BTreeMap<&str, Vec<String>> = Default::default();
    for o in evidence
        .observations
        .iter()
        .filter(|o| o.roles.is_evidence_source() && !o.outcome.is_completed())
    {
        let host = crate::relay_evidence::relay_host(&o.url).unwrap_or_else(|| o.url.clone());
        by_reason.entry(o.outcome.label()).or_default().push(host);
    }
    (!by_reason.is_empty()).then(|| {
        by_reason
            .into_iter()
            .map(|(reason, hosts)| format!("{reason}: {}", hosts.join(", ")))
            .collect::<Vec<_>>()
            .join("; ")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay_evidence::{RelayObservation, RelayRoles};
    use nostr::{EventBuilder, Keys, Tag, Timestamp};

    fn revision(keys: &Keys, d: &str, at: u64, price: &str) -> Event {
        EventBuilder::new(Kind::Custom(30402), "listing")
            .tags([
                Tag::parse(["d", d]).expect("d"),
                Tag::parse(["price", price, "sat"]).expect("price"),
            ])
            .custom_created_at(Timestamp::from_secs(at))
            .sign_with_keys(keys)
            .expect("signed")
    }

    fn obs(
        url: &str,
        operator: &str,
        roles: RelayRoles,
        outcome: RelayOutcome,
        events: Vec<Event>,
    ) -> RelayObservation {
        RelayObservation {
            url: url.into(),
            operator: operator.into(),
            roles,
            outcome,
            events,
            elapsed_ms: 1,
        }
    }

    fn ok(url: &str, events: Vec<Event>) -> RelayObservation {
        obs(
            url,
            url,
            RelayRoles::TRUSTED,
            RelayOutcome::Completed,
            events,
        )
    }

    fn evidence(observations: Vec<RelayObservation>) -> RelayEvidence {
        RelayEvidence {
            observations,
            publisher_relays: None,
        }
    }

    fn setup() -> (Keys, String, Event, Event) {
        let dev = Keys::generate();
        let coordinate = format!("30402:{}:game", dev.public_key());
        let v1 = revision(&dev, "game", 100, "1000");
        let v2 = revision(&dev, "game", 200, "5000");
        (dev, coordinate, v1, v2)
    }

    const P: FreshnessPolicy = FreshnessPolicy::STANDARD;

    #[test]
    fn two_independent_replicas_one_trusted_are_current() {
        let (_, c, v1, _) = setup();
        let e = evidence(vec![ok("a", vec![v1.clone()]), ok("b", vec![v1.clone()])]);
        assert!(matches!(
            evaluate_checkout_listing(&c, Some(v1.id), &e, &[], P),
            ListingFreshness::Current { .. }
        ));
    }

    /// The reported failure: six configured relays, only two reachable, both
    /// holding the listing. The old majority rule refused; replicas suffice.
    #[test]
    fn two_of_six_reachable_holding_the_listing_is_current() {
        let (_, c, v1, _) = setup();
        let mut o = vec![ok("a", vec![v1.clone()]), ok("b", vec![v1.clone()])];
        for url in ["c", "d", "e", "f"] {
            o.push(obs(
                url,
                url,
                RelayRoles::TRUSTED,
                RelayOutcome::Unreachable,
                vec![],
            ));
        }
        assert!(evaluate_checkout_listing(&c, None, &evidence(o), &[], P)
            .current()
            .is_some());
    }

    #[test]
    fn empty_answers_from_relays_without_the_listing_are_not_replicas() {
        let (_, c, v1, _) = setup();
        let e = evidence(vec![
            ok("a", vec![v1.clone()]),
            ok("b", vec![]),
            ok("c", vec![]),
            ok("d", vec![]),
        ]);
        assert_eq!(
            evaluate_checkout_listing(&c, None, &e, &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::TooFewReplicas {
                operators: 1,
                required: 2
            })
        );
    }

    #[test]
    fn urls_of_one_operator_count_once() {
        let (_, c, v1, _) = setup();
        let e = evidence(vec![
            obs(
                "wss://nos.lol",
                "nos.lol",
                RelayRoles::TRUSTED,
                RelayOutcome::Completed,
                vec![v1.clone()],
            ),
            obs(
                "wss://nostr.mom",
                "nos.lol",
                RelayRoles::TRUSTED,
                RelayOutcome::Completed,
                vec![v1.clone()],
            ),
        ]);
        assert!(matches!(
            evaluate_checkout_listing(&c, None, &e, &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::TooFewReplicas { operators: 1, .. })
        ));
    }

    #[test]
    fn listing_received_without_eose_is_a_candidate_not_a_replica() {
        let (_, c, v1, v2) = setup();
        let e = evidence(vec![
            ok("a", vec![v1.clone()]),
            ok("b", vec![v1.clone()]),
            obs(
                "c",
                "c",
                RelayRoles::TRUSTED,
                RelayOutcome::TimedOut,
                vec![v2.clone()],
            ),
        ]);
        assert_eq!(
            evaluate_checkout_listing(&c, Some(v1.id), &e, &[], P),
            ListingFreshness::Superseded {
                pinned: v1.id,
                newer: v2.id
            }
        );
        let only_partial = evidence(vec![
            ok("a", vec![v2.clone()]),
            obs(
                "c",
                "c",
                RelayRoles::TRUSTED,
                RelayOutcome::TimedOut,
                vec![v2.clone()],
            ),
        ]);
        assert!(matches!(
            evaluate_checkout_listing(&c, None, &only_partial, &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::TooFewReplicas { operators: 1, .. })
        ));
    }

    #[test]
    fn newer_revision_on_a_supplemental_relay_supersedes() {
        let (_, c, v1, v2) = setup();
        let e = evidence(vec![
            ok("a", vec![v1.clone()]),
            ok("b", vec![v1.clone()]),
            obs(
                "x",
                "x",
                RelayRoles::OTHER,
                RelayOutcome::Completed,
                vec![v2.clone()],
            ),
        ]);
        assert!(matches!(
            evaluate_checkout_listing(&c, Some(v1.id), &e, &[], P),
            ListingFreshness::Superseded { .. }
        ));
    }

    #[test]
    fn latest_only_on_a_publisher_relay_needs_a_trusted_replica() {
        let (_, c, _, v2) = setup();
        let mut e = evidence(vec![
            ok("a", vec![]),
            obs(
                "p1",
                "p1",
                RelayRoles::PUBLISHER,
                RelayOutcome::Completed,
                vec![v2.clone()],
            ),
            obs(
                "p2",
                "p2",
                RelayRoles::PUBLISHER,
                RelayOutcome::Completed,
                vec![v2.clone()],
            ),
        ]);
        e.publisher_relays = Some(vec!["p1".into(), "p2".into()]);
        assert_eq!(
            evaluate_checkout_listing(&c, None, &e, &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::NoTrustedReplica)
        );
        // Once a trusted relay also holds it, publisher relays count as replicas.
        e.observations[0].events.push(v2.clone());
        assert!(evaluate_checkout_listing(&c, None, &e, &[], P)
            .current()
            .is_some());
    }

    #[test]
    fn declared_publisher_relays_must_answer() {
        let (_, c, v1, _) = setup();
        let mut e = evidence(vec![
            ok("a", vec![v1.clone()]),
            ok("b", vec![v1.clone()]),
            obs(
                "p1",
                "p1",
                RelayRoles::PUBLISHER,
                RelayOutcome::Unreachable,
                vec![],
            ),
        ]);
        e.publisher_relays = Some(vec!["p1".into()]);
        assert_eq!(
            evaluate_checkout_listing(&c, None, &e, &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::PublisherRelaysUnanswered {
                declared: 1
            })
        );
        // An empty answer from the publisher's relay is meaningful coverage.
        e.observations[2].outcome = RelayOutcome::Completed;
        assert!(evaluate_checkout_listing(&c, None, &e, &[], P)
            .current()
            .is_some());
    }

    #[test]
    fn malicious_relay_replaying_an_older_revision_is_outvoted_by_any_newer() {
        let (_, c, v1, v2) = setup();
        let e = evidence(vec![
            ok("evil", vec![v1.clone()]),
            ok("evil2", vec![v1.clone()]),
            ok("honest", vec![v2.clone()]),
        ]);
        assert_eq!(
            evaluate_checkout_listing(&c, Some(v1.id), &e, &[], P),
            ListingFreshness::Superseded {
                pinned: v1.id,
                newer: v2.id
            }
        );
        // Without a pin, the newest is selected but has only one replica.
        assert!(matches!(
            evaluate_checkout_listing(&c, None, &e, &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::TooFewReplicas { operators: 1, .. })
        ));
    }

    #[test]
    fn retained_revision_is_a_rollback_floor() {
        let (_, c, v1, v2) = setup();
        let e = evidence(vec![ok("a", vec![v1.clone()]), ok("b", vec![v1.clone()])]);
        assert!(matches!(
            evaluate_checkout_listing(&c, Some(v1.id), &e, std::slice::from_ref(&v2), P),
            ListingFreshness::Superseded { .. }
        ));
        assert!(matches!(
            evaluate_checkout_listing(&c, None, &e, &[v2], P),
            ListingFreshness::Unavailable(EvidenceShortfall::NoTrustedReplica)
        ));
    }

    #[test]
    fn same_timestamp_conflicts_and_forgeries_fail_closed() {
        let (dev, c, _, _) = setup();
        let attacker = Keys::generate();
        let a = revision(&dev, "game", 100, "1000");
        let b = revision(&dev, "game", 100, "9000");
        let e = evidence(vec![ok("x", vec![a.clone()]), ok("y", vec![b.clone()])]);
        assert!(matches!(
            evaluate_checkout_listing(&c, Some(a.id), &e, &[], P),
            ListingFreshness::Conflicting { .. }
        ));
        let forged = revision(&attacker, "game", 300, "1");
        let other = revision(&dev, "other", 300, "1");
        let mut tampered = revision(&dev, "game", 400, "1");
        tampered.content = "changed".into();
        let noisy = evidence(vec![
            ok("x", vec![a.clone(), forged, other, tampered]),
            ok("y", vec![a.clone()]),
        ]);
        assert!(evaluate_checkout_listing(&c, Some(a.id), &noisy, &[], P)
            .current()
            .is_some());
        assert_eq!(
            evaluate_checkout_listing("30402:not-a-key:game", None, &noisy, &[], P),
            ListingFreshness::NotFound
        );
    }

    #[test]
    fn absence_needs_the_same_coverage_and_partitions_are_unavailable() {
        let (_, c, _, _) = setup();
        let one = evidence(vec![ok("a", vec![])]);
        assert!(matches!(
            evaluate_checkout_listing(&c, None, &one, &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::AbsenceUnconfirmed { .. })
        ));
        let two = evidence(vec![ok("a", vec![]), ok("b", vec![])]);
        assert_eq!(
            evaluate_checkout_listing(&c, None, &two, &[], P),
            ListingFreshness::NotFound
        );
        let partition = evidence(vec![
            obs(
                "a",
                "a",
                RelayRoles::TRUSTED,
                RelayOutcome::Unreachable,
                vec![],
            ),
            obs(
                "b",
                "b",
                RelayRoles::TRUSTED,
                RelayOutcome::Disconnected,
                vec![],
            ),
        ]);
        assert_eq!(
            evaluate_checkout_listing(&c, None, &partition, &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::NoRelayAnswered { asked: 2 })
        );
    }

    #[test]
    fn auth_required_and_slow_relays_do_not_count() {
        let (_, c, v1, _) = setup();
        let e = evidence(vec![
            ok("a", vec![v1.clone()]),
            obs(
                "b",
                "b",
                RelayRoles::TRUSTED,
                RelayOutcome::AuthRequired("auth-required: x".into()),
                vec![],
            ),
            obs(
                "c",
                "c",
                RelayRoles::TRUSTED,
                RelayOutcome::TimedOut,
                vec![v1.clone()],
            ),
        ]);
        assert!(matches!(
            evaluate_checkout_listing(&c, None, &e, &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::TooFewReplicas { operators: 1, .. })
        ));
        assert_eq!(
            unanswered_summary(&e).as_deref(),
            Some("requires sign-in: b; timed out: c")
        );
    }

    #[test]
    fn relays_outside_the_query_set_cannot_satisfy_the_policy() {
        let (_, c, v1, _) = setup();
        let mut o = vec![obs(
            "a",
            "a",
            RelayRoles::TRUSTED,
            RelayOutcome::Completed,
            vec![v1.clone()],
        )];
        for i in 0..10 {
            let url = format!("planted-{i}");
            o.push(obs(
                &url,
                &url,
                RelayRoles::OTHER,
                RelayOutcome::Completed,
                vec![v1.clone()],
            ));
        }
        assert!(matches!(
            evaluate_checkout_listing(&c, None, &evidence(o), &[], P),
            ListingFreshness::Unavailable(EvidenceShortfall::TooFewReplicas { operators: 1, .. })
        ));
    }

    #[test]
    fn policy_can_only_be_tightened() {
        assert_eq!(P.tightened(0).min_replica_operators(), 2);
        assert_eq!(P.tightened(3).min_replica_operators(), 3);
        let (_, c, v1, _) = setup();
        let one = evidence(vec![ok("a", vec![v1.clone()])]);
        assert!(evaluate_checkout_listing(
            &c,
            None,
            &one,
            &[],
            FreshnessPolicy::development_single_operator()
        )
        .current()
        .is_some());
    }

    #[test]
    fn exact_event_replication_and_publication_report() {
        let (_, _, v1, _) = setup();
        let e = evidence(vec![
            ok("wss://a", vec![v1.clone()]),
            ok("wss://b", vec![]),
            obs(
                "wss://c",
                "wss://c",
                RelayRoles::TRUSTED,
                RelayOutcome::Unreachable,
                vec![],
            ),
        ]);
        let shortfall = event_replication_shortfall(&e, v1.id, P);
        assert_eq!(
            shortfall,
            Some(EvidenceShortfall::TooFewReplicas {
                operators: 1,
                required: 2
            })
        );
        let report = PublicationReport::new(
            v1.id,
            &[
                ("wss://a/".into(), true, None),
                ("wss://b".into(), true, None),
                (
                    "wss://d".into(),
                    false,
                    Some("blocked: kind 30402 is not allowed".into()),
                ),
            ],
            &e,
            shortfall.map(|s| format!("{s:?}")),
        );
        assert!(!report.replicated);
        assert_eq!(
            report.summary(),
            "accepted by 2 of 3 relays; read back from 1 independent operator(s); rejected: wss://d (blocked: kind 30402 is not allowed); accepted but not read back: wss://b"
        );
        let both = evidence(vec![
            ok("wss://a", vec![v1.clone()]),
            ok("wss://b", vec![v1.clone()]),
        ]);
        assert_eq!(event_replication_shortfall(&both, v1.id, P), None);
    }

    #[test]
    fn diagnostics_mark_holders_of_the_selected_revision() {
        let (_, c, v1, v2) = setup();
        let e = evidence(vec![ok("a", vec![v1.clone()]), ok("b", vec![v2.clone()])]);
        let rows = listing_diagnostics(&c, &e, Some(v2.id));
        assert!(!rows[0].holds_selected && rows[1].holds_selected);
        assert_eq!(
            rows[0].newest_seen.as_deref(),
            Some(v1.id.to_hex().as_str())
        );
    }
}
