//! Structured relay evidence for freshness-sensitive reads.
//!
//! Gathering (network) and policy evaluation (`checkout_freshness`) are kept
//! apart: a gatherer records one [`RelayObservation`] per relay it was required
//! to ask, and the policy decides what that evidence proves. Nothing here
//! claims global completeness: Nostr has no consensus, so evidence can only
//! bound how many independent sources would have to withhold a newer revision.
//!
//! Terms used here:
//! - *role*: why a relay was asked. A relay can be trusted (application or user
//!   configured), a publisher write relay (from the publisher's signed NIP-65
//!   list), both, or neither (another relay the client happens to hold, whose
//!   events are candidates only).
//! - *operator group*: relays presumed to share one operator. Distinct URLs
//!   are not independent sources when they share a host, an address or a
//!   registrable domain, so policies count groups, never URLs.
use nostr::Event;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

/// Hosts known to be served by one operator even when DNS answers differ.
/// Grouping only ever merges, so an entry here can reduce counted sources but
/// never inflate them.
pub const KNOWN_SHARED_OPERATORS: &[&[&str]] = &[&["nos.lol", "nostr.mom"]];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RelayRoles {
    /// Configured by the application or the user (never learned at runtime).
    pub trusted: bool,
    /// Declared as a write relay in the publisher's signed NIP-65 list.
    pub publisher_write: bool,
}

impl RelayRoles {
    pub const TRUSTED: Self = Self {
        trusted: true,
        publisher_write: false,
    };
    pub const PUBLISHER: Self = Self {
        trusted: false,
        publisher_write: true,
    };
    pub const OTHER: Self = Self {
        trusted: false,
        publisher_write: false,
    };

    /// Whether the relay belongs to the query set fixed before querying. Only
    /// these relays can count as sources; others only contribute candidates.
    pub fn is_evidence_source(self) -> bool {
        self.trusted || self.publisher_write
    }
}

/// What happened when one relay was asked. Only [`RelayOutcome::Completed`]
/// (an EOSE for this subscription) makes the relay's answer complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum RelayOutcome {
    /// EOSE received. Says the relay sent what it has; not that it ever had it.
    Completed,
    /// No connection within the deadline.
    Unreachable,
    /// NIP-42: the relay requires authentication for this read.
    AuthRequired(String),
    /// CLOSED with another reason (restricted, unsupported filter, limits).
    Rejected(String),
    /// Connected, but no EOSE before the deadline.
    TimedOut,
    /// Connection lost before EOSE.
    Disconnected,
    /// Anything else (subscription error, local failure).
    Failed(String),
}

impl RelayOutcome {
    pub fn is_completed(&self) -> bool {
        matches!(self, Self::Completed)
    }

    /// Classifies a CLOSED message by its NIP-01 machine-readable prefix.
    pub fn from_closed(message: &str) -> Self {
        if message.starts_with("auth-required:") {
            Self::AuthRequired(message.to_owned())
        } else {
            Self::Rejected(message.to_owned())
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Completed => "answered",
            Self::Unreachable => "unreachable",
            Self::AuthRequired(_) => "requires sign-in",
            Self::Rejected(_) => "refused the query",
            Self::TimedOut => "timed out",
            Self::Disconnected => "disconnected",
            Self::Failed(_) => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayObservation {
    pub url: String,
    pub operator: String,
    pub roles: RelayRoles,
    pub outcome: RelayOutcome,
    /// Signature-verified events delivered, complete or not.
    pub events: Vec<Event>,
    pub elapsed_ms: u64,
}

/// Evidence for one query. `publisher_relays` holds the write relays the
/// publisher declared (normalized URLs) when a signed relay list was found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayEvidence {
    pub observations: Vec<RelayObservation>,
    pub publisher_relays: Option<Vec<String>>,
}

impl RelayEvidence {
    /// Every distinct event delivered by any relay, in any state.
    pub fn all_events(&self) -> impl Iterator<Item = &Event> {
        self.observations.iter().flat_map(|o| o.events.iter())
    }

    /// Operator groups containing at least one trusted relay.
    pub fn trusted_operators(&self) -> BTreeSet<&str> {
        self.observations
            .iter()
            .filter(|o| o.roles.trusted)
            .map(|o| o.operator.as_str())
            .collect()
    }

    /// Operator groups where a trusted relay completed.
    pub fn completed_trusted_operators(&self) -> BTreeSet<&str> {
        self.observations
            .iter()
            .filter(|o| o.roles.trusted && o.outcome.is_completed())
            .map(|o| o.operator.as_str())
            .collect()
    }

    /// Operator groups where a publisher write relay completed.
    pub fn completed_publisher_operators(&self) -> BTreeSet<&str> {
        self.observations
            .iter()
            .filter(|o| o.roles.publisher_write && o.outcome.is_completed())
            .map(|o| o.operator.as_str())
            .collect()
    }

    /// Negative evidence for collections (for example terms withdrawals):
    /// a majority of trusted *operator groups* must complete. Positive
    /// evidence from any relay is kept. A completed relay that returned
    /// `limit` events or more may have truncated its answer.
    pub fn operator_majority_events(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<Event>, InsufficientRelayEvidence> {
        let configured = self.trusted_operators().len();
        let completed = self.completed_trusted_operators().len();
        let required = (configured / 2 + 1).max(1);
        if completed < required {
            return Err(InsufficientRelayEvidence::TooFewOperators {
                completed,
                configured,
                required,
            });
        }
        if limit.is_some_and(|limit| {
            self.observations
                .iter()
                .any(|o| o.outcome.is_completed() && o.events.len() >= limit)
        }) {
            return Err(InsufficientRelayEvidence::Truncated);
        }
        let mut seen = BTreeSet::new();
        Ok(self
            .all_events()
            .filter(|event| seen.insert(event.id))
            .cloned()
            .collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsufficientRelayEvidence {
    TooFewOperators {
        completed: usize,
        configured: usize,
        required: usize,
    },
    Truncated,
}

impl std::fmt::Display for InsufficientRelayEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooFewOperators {
                completed,
                configured,
                required,
            } => write!(
                f,
                "only {completed} of {configured} independent relay operators answered, and {required} are needed"
            ),
            Self::Truncated => write!(
                f,
                "a relay returned too many events to be sure none are missing"
            ),
        }
    }
}

/// Host of a relay URL, lowercased, without a trailing dot.
pub fn relay_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Whether a URL points at this machine. Loopback relays only exist in local
/// development and tests, where each port is a separate relay process.
fn loopback_endpoint(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let loopback = match parsed.host()? {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
    };
    loopback.then(|| {
        format!(
            "{}:{}",
            parsed.host_str().unwrap_or_default(),
            parsed.port_or_known_default().unwrap_or_default()
        )
    })
}

/// Approximate registrable domain: the last two labels, or the address for IP
/// literals. Without a public-suffix list this over-merges (for example two
/// tenants of one dynamic-DNS suffix), which can only reduce counted sources.
fn site_of(host: &str) -> String {
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if unbracketed.parse::<IpAddr>().is_ok() {
        return unbracketed.to_owned();
    }
    let labels = host.split('.').collect::<Vec<_>>();
    if labels.len() <= 2 {
        host.to_owned()
    } else {
        labels[labels.len() - 2..].join(".")
    }
}

/// Assigns each relay URL an operator group key. URLs share a group when they
/// share a registrable domain, any resolved address, or a known-operator
/// entry. The key is the smallest site name in the group, so it is stable and
/// readable. Unparseable URLs are their own group.
pub fn group_operators(
    relays: &[(String, Vec<IpAddr>)],
    shared: &[&[&str]],
) -> BTreeMap<String, String> {
    let mut parent: Vec<usize> = (0..relays.len()).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    fn union(parent: &mut [usize], a: usize, b: usize) {
        let (ra, rb) = (find(parent, a), find(parent, b));
        if ra != rb {
            parent[ra.max(rb)] = ra.min(rb);
        }
    }
    let sites = relays
        .iter()
        .map(|(url, _)| {
            loopback_endpoint(url)
                .or_else(|| relay_host(url).map(|h| site_of(&h)))
                .unwrap_or(url.clone())
        })
        .collect::<Vec<_>>();
    let mut by_key: BTreeMap<String, usize> = BTreeMap::new();
    for (i, (url, addresses)) in relays.iter().enumerate() {
        let mut keys = vec![format!("site:{}", sites[i])];
        if loopback_endpoint(url).is_none() {
            keys.extend(
                addresses
                    .iter()
                    .filter(|ip| !ip.is_loopback())
                    .map(|ip| format!("ip:{ip}")),
            );
        }
        if let Some(host) = relay_host(url) {
            for (n, set) in shared.iter().enumerate() {
                if set
                    .iter()
                    .any(|h| host == *h || host.ends_with(&format!(".{h}")))
                {
                    keys.push(format!("shared:{n}"));
                }
            }
        }
        for key in keys {
            match by_key.get(&key) {
                Some(&j) => union(&mut parent, i, j),
                None => {
                    by_key.insert(key, i);
                }
            }
        }
    }
    let mut label: BTreeMap<usize, String> = BTreeMap::new();
    for (i, site) in sites.iter().enumerate() {
        let root = find(&mut parent, i);
        let entry = label.entry(root).or_insert_with(|| site.clone());
        if site < entry {
            *entry = site.clone();
        }
    }
    relays
        .iter()
        .enumerate()
        .map(|(i, (url, _))| {
            let root = find(&mut parent, i);
            (url.clone(), label[&root].clone())
        })
        .collect()
}

/// What has been observed about one relay and one event kind. Capabilities
/// describe *compatibility*, never trust or freshness: they never count as
/// evidence, and only help explain failures and order diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KindCapability {
    /// An event of this kind was accepted and later read back.
    StoredAndServed,
    /// The relay answered queries for this kind (EOSE). Says nothing about
    /// whether it stores the kind.
    Queryable,
    /// The relay acknowledged an event of this kind that a later read-back
    /// did not return (possible shadow rejection, eviction or replication lag).
    AcceptedNotServed,
    /// The relay refused an event or query of this kind (`blocked:`,
    /// `restricted:`, `invalid:` ...). The message is kept.
    Rejected(String),
    /// The relay requires NIP-42 authentication.
    AuthRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityObservation {
    pub capability: KindCapability,
    /// Unix seconds.
    pub observed_at: u64,
}

/// Expiring, in-memory relay capability observations keyed by (relay, kind).
/// Kept in memory only: capabilities change with relay configuration, are
/// cheap to re-observe, and must never block a relay permanently. Entries
/// older than `ttl_secs` are ignored and pruned.
#[derive(Debug, Clone, Default)]
pub struct RelayCapabilities {
    entries: BTreeMap<(String, u16), CapabilityObservation>,
}

impl RelayCapabilities {
    pub const TTL_SECS: u64 = 6 * 3600;

    pub fn record(&mut self, url: &str, kind: u16, capability: KindCapability, now: u64) {
        let key = (url.trim_end_matches('/').to_ascii_lowercase(), kind);
        // A stronger positive observation is not overwritten by a weaker one
        // within the TTL (e.g. Queryable after StoredAndServed).
        if let Some(existing) = self.entries.get(&key) {
            if existing.capability == KindCapability::StoredAndServed
                && capability == KindCapability::Queryable
                && now.saturating_sub(existing.observed_at) < Self::TTL_SECS
            {
                return;
            }
        }
        self.entries.insert(
            key,
            CapabilityObservation {
                capability,
                observed_at: now,
            },
        );
    }

    pub fn get(&self, url: &str, kind: u16, now: u64) -> Option<&CapabilityObservation> {
        self.entries
            .get(&(url.trim_end_matches('/').to_ascii_lowercase(), kind))
            .filter(|o| now.saturating_sub(o.observed_at) < Self::TTL_SECS)
    }

    pub fn prune(&mut self, now: u64) {
        self.entries
            .retain(|_, o| now.saturating_sub(o.observed_at) < Self::TTL_SECS);
    }

    /// Records what a query revealed: EOSE means queryable; a CLOSED reason
    /// or auth requirement is recorded as such. Transport failures
    /// (unreachable, timeouts) say nothing about the kind and are ignored.
    pub fn record_evidence(&mut self, evidence: &RelayEvidence, kind: u16, now: u64) {
        for o in &evidence.observations {
            match &o.outcome {
                RelayOutcome::Completed => {
                    let capability = if o.events.iter().any(|e| e.kind.as_u16() == kind) {
                        KindCapability::StoredAndServed
                    } else {
                        KindCapability::Queryable
                    };
                    self.record(&o.url, kind, capability, now);
                }
                RelayOutcome::AuthRequired(_) => {
                    self.record(&o.url, kind, KindCapability::AuthRequired, now)
                }
                RelayOutcome::Rejected(reason) => {
                    self.record(&o.url, kind, KindCapability::Rejected(reason.clone()), now)
                }
                _ => {}
            }
        }
    }

    /// Records a publication: per-relay acknowledgement plus read-back.
    pub fn record_publication(
        &mut self,
        relays: &[(String, Option<bool>, Option<String>, bool)],
        kind: u16,
        now: u64,
    ) {
        for (url, accepted, error, held) in relays {
            let capability = match (accepted, held) {
                (_, true) => KindCapability::StoredAndServed,
                (Some(false), false) => {
                    let reason = error.clone().unwrap_or_default();
                    if reason.starts_with("auth-required:") {
                        KindCapability::AuthRequired
                    } else {
                        KindCapability::Rejected(reason)
                    }
                }
                (Some(true), false) => KindCapability::AcceptedNotServed,
                (None, false) => continue,
            };
            self.record(url, kind, capability, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("ip")
    }

    #[test]
    fn shared_address_domain_and_known_operator_merge_groups() {
        let relays = vec![
            ("wss://nos.lol".to_string(), vec![ip("142.132.206.70")]),
            ("wss://nostr.mom".to_string(), vec![]),
            ("wss://relay.example.com".to_string(), vec![ip("10.0.0.1")]),
            ("wss://other.example.com".to_string(), vec![]),
            ("wss://alias.net".to_string(), vec![ip("10.0.0.1")]),
            ("wss://independent.org".to_string(), vec![ip("10.0.0.2")]),
        ];
        let groups = group_operators(&relays, KNOWN_SHARED_OPERATORS);
        assert_eq!(groups["wss://nos.lol"], groups["wss://nostr.mom"]);
        assert_eq!(
            groups["wss://relay.example.com"],
            groups["wss://other.example.com"]
        );
        assert_eq!(groups["wss://relay.example.com"], groups["wss://alias.net"]);
        assert_ne!(groups["wss://independent.org"], groups["wss://nos.lol"]);
        assert_ne!(groups["wss://independent.org"], groups["wss://alias.net"]);
        let distinct = groups.values().collect::<BTreeSet<_>>();
        assert_eq!(distinct.len(), 3);
    }

    #[test]
    fn many_urls_of_one_host_are_one_operator() {
        let relays = (0..10)
            .map(|i| (format!("wss://r{i}.sybil.example/"), vec![]))
            .chain([("wss://203.0.113.9:7777".to_string(), vec![])])
            .chain([("wss://203.0.113.9:7778".to_string(), vec![])])
            .collect::<Vec<_>>();
        let groups = group_operators(&relays, &[]);
        assert_eq!(groups.values().collect::<BTreeSet<_>>().len(), 2);
    }

    #[test]
    fn loopback_relays_are_separate_per_port_but_public_ips_merge() {
        let relays = vec![
            ("ws://127.0.0.1:7001".to_string(), vec![ip("127.0.0.1")]),
            ("ws://127.0.0.1:7002".to_string(), vec![ip("127.0.0.1")]),
            ("ws://localhost:7001".to_string(), vec![ip("127.0.0.1")]),
            ("wss://a.example.org".to_string(), vec![ip("127.0.0.1")]),
        ];
        let groups = group_operators(&relays, &[]);
        assert_ne!(groups["ws://127.0.0.1:7001"], groups["ws://127.0.0.1:7002"]);
        // A public name resolving to loopback is not merged with local relays.
        assert_ne!(groups["wss://a.example.org"], groups["ws://127.0.0.1:7001"]);
    }

    #[test]
    fn capabilities_expire_and_never_come_from_transport_failures() {
        let mut caps = RelayCapabilities::default();
        let evidence = RelayEvidence {
            observations: vec![
                RelayObservation {
                    url: "wss://a/".into(),
                    operator: "a".into(),
                    roles: RelayRoles::TRUSTED,
                    outcome: RelayOutcome::Completed,
                    events: vec![],
                    elapsed_ms: 0,
                },
                RelayObservation {
                    url: "wss://b".into(),
                    operator: "b".into(),
                    roles: RelayRoles::TRUSTED,
                    outcome: RelayOutcome::Unreachable,
                    events: vec![],
                    elapsed_ms: 0,
                },
            ],
            publisher_relays: None,
        };
        caps.record_evidence(&evidence, 30402, 1000);
        assert_eq!(
            caps.get("wss://a", 30402, 1000).map(|o| &o.capability),
            Some(&KindCapability::Queryable)
        );
        assert!(caps.get("wss://b", 30402, 1000).is_none());
        caps.record_publication(
            &[
                ("wss://a".into(), Some(true), None, true),
                (
                    "wss://c".into(),
                    Some(false),
                    Some("blocked: kind".into()),
                    false,
                ),
                ("wss://d".into(), Some(true), None, false),
            ],
            30402,
            1001,
        );
        assert_eq!(
            caps.get("wss://a", 30402, 1001).map(|o| &o.capability),
            Some(&KindCapability::StoredAndServed)
        );
        // A later empty query doesn't downgrade a fresh stored observation.
        caps.record_evidence(&evidence, 30402, 1002);
        assert_eq!(
            caps.get("wss://a", 30402, 1002).map(|o| &o.capability),
            Some(&KindCapability::StoredAndServed)
        );
        assert!(matches!(
            caps.get("wss://c", 30402, 1001).map(|o| &o.capability),
            Some(KindCapability::Rejected(_))
        ));
        assert_eq!(
            caps.get("wss://d", 30402, 1001).map(|o| &o.capability),
            Some(&KindCapability::AcceptedNotServed)
        );
        let later = 1001 + RelayCapabilities::TTL_SECS;
        assert!(caps.get("wss://c", 30402, later).is_none());
        caps.prune(later);
        assert!(caps.get("wss://a", 30402, 1001).is_none());
    }

    #[test]
    fn closed_prefixes_are_classified() {
        assert!(matches!(
            RelayOutcome::from_closed("auth-required: sign in"),
            RelayOutcome::AuthRequired(_)
        ));
        assert!(matches!(
            RelayOutcome::from_closed("restricted: paid relay"),
            RelayOutcome::Rejected(_)
        ));
    }
}
