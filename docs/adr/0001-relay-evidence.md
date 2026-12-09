# ADR 0001: Replica-based relay evidence for listing freshness

- Status: accepted (2026-12-08)
- Scope: Arcadestr client (`core`, `desktop`) and the adp-server reference
  implementation. adp-server records the same decision in
  `docs/adr/0001-relay-evidence.md`.
- Protocol impact: ADP `0.5.0` moves the fulfillment authorization lifecycle
  from `kind:30406` to `kind:1035` (separate decision D2 below). The freshness
  policy itself is implementation policy, which ADP-01 §Relay availability
  explicitly leaves to implementations.

## Context

Purchases failed with:

```text
No purchase was created: insufficient relay evidence: 2 relay(s) completed the listing query, 4 required
```

### Verified audit findings (before this change)

| # | Finding | Source |
|---|---|---|
| R1 | The client required a strict majority of its trusted relays to answer with EOSE. The trusted set was `DEFAULT_RELAYS ∪ DISCOVERY_RELAYS − INDEXER_RELAYS` = 6 relays, so 4 were needed. | `core/src/relay_manager.rs` `trusted_relay_urls`, `core/src/checkout_freshness.rs` `for_configured_relays` (old) |
| R2 | `nos.lol` and `nostr.mom` resolve to one host (142.132.206.70). One outage removed two "independent" votes. | probe, 2026-12-08 |
| R3 | A trusted relay that was not connected *at that instant* was counted as failed immediately (no wait), so relays still connecting or in reconnect back-off failed checkout. adp-server waited. | `relay_manager.rs` `fetch_relay_coverage` (old) |
| R4 | An EOSE counted as coverage whether or not the relay held the listing. Live: `nostr.oxtr.dev` stores kind 30402 from many authors but answered empty for the Arcadestr listing and still counted. | probe; `checkout_freshness.rs` (old) |
| R5 | The publisher's NIP-65 write relays were queried but never counted. Only `relay.primal.net` overlapped with the client's trusted set and none with the server's. | `checkout_freshness.rs` `restricted_to` (old), adp-server `relay.rs` |
| R6 | adp-server defaulted to `relay.damus.io,nos.lol` and required 2 completions: both relays, always. | adp-server `config.rs`, `relay.rs` `MIN_SUCCESSFUL_RELAYS` |
| R7 | The client query connection has no signer, so NIP-42 `auth-required:` relays always fail. | `relay_manager.rs` `Client::default()` |
| R8 | Client keys for discovered relays carry a trailing slash (`wss://x/`) while the trusted set did not, so trusted discovery relays could be misclassified. | `relay_manager.rs` `normalize_relay_urls` vs `normalized_relay_urls` |
| P1 | `kind:30406` (authorization lifecycle) was declared regular but lies in the addressable range 30000–39999 and keeps one `d` across the chain, so relays drop the root when a cancellation is published. | ADP-01 §Event kinds (0.4.0) |
| P3 | Publication succeeded when any single relay said OK. Listing read-back counted any connected relay and treated `relay.arcadestr.com` alone as sufficient. Authorizations were never read back. | `desktop/src/adp_commands.rs` `publish_event`, `core/src/marketplace.rs` `exact_listing_confirmed` (old) |

### Relay behaviour (protocol vs observed)

- **NIP-01 guarantees**: EOSE marks the end of *stored* events the relay chose
  to send; it does not say the relay ever stored the event, nor that results
  are complete (`limit`, `max_limit`). `OK true` means accepted, not durably
  stored. Addressable kinds keep only the newest event per kind+pubkey+`d`.
- **Relay-specific**: strfry `shadowReject` acknowledges and drops; noteguard
  (damus) has kind blocklists and rate limits; nostr-rs-relay has
  `event_kind_allowlist`; Khatru has `RejectEvent` hooks; purplepag.es only
  accepts a fixed kind set; memlay-based relays evict from memory.
- **Advertised**: NIP-11 `supported_nips` says nothing about kind policy;
  `retention` was removed from NIP-11 in 2026. NIP-66 `k` tags may come from
  probing but are optional, sparse and must not be required (NIP-66).
- **Observed (2026-12-08, read-only probe)**: every reachable relay
  (strfry 1.0.4–1.1.3: damus, primal, bitcoiner.social, oxtr.dev,
  relay.arcadestr.com) answered EOSE for every ADP kind queried. `nos.lol` and
  `nostr.mom` were unreachable (same host). damus refused rapid reconnects.
  See `adp-server/docs/relay-compatibility-report.md` for the full report and
  the `adp-relay-probe` tool.

Conclusion: connectivity ≠ kind compatibility ≠ storage, and URLs ≠ operators.
A useful evidence model must count **independent operators that actually hold
the revision**, not relays that merely answered.

## Security model

What freshness protects: a payment, receipt, grant, upload or download must act
on the publisher's latest listing terms, so that a withdrawn listing, a
revoked `server`, or changed price is not acted on.

| Property | Meaning here | Mechanism |
|---|---|---|
| Authenticity | Who signed, unmodified | Schnorr signatures; relays cannot forge |
| Availability | Some relay returns the event | Any one valid copy (ADP-01 §Positive evidence) |
| Replication | Independent operators hold this exact revision | Replica count by operator group |
| Freshness evidence | No newer revision seen where the publisher writes and where we trust | Newest-wins over all candidates + publisher coverage + replicas |
| Source independence | Distinct operators, not URLs | Grouping by host, registrable domain, resolved address, known-operator table |
| Rollback protection | A relay cannot push us below what we already saw | Retained revisions as a floor (client); exact revision binding (quote) |
| Conflict detection | Equivocation at one timestamp | Same-`created_at` rival → fail closed |
| Settlement consistency | Paid terms = approved terms | Quote binds `listing_event_id`; client re-checks before each payment leg |

Threats and how the design treats them:

| Threat | Treatment | Residual risk |
|---|---|---|
| Stale listing replay | Newest valid revision from *any* relay, in any state, wins; a pinned older revision becomes `Superseded`. | Every queried operator withholding the newer revision (eclipse). |
| Price change / delisting / `server` revocation | Same; plus client checks before every leg, server checks at quote. | Change after the server's quote check and before payment: the client's per-leg check catches it; a change between the last check and settlement is accepted (bounded by seconds). |
| Malicious/compromised relay | Can withhold or replay old signed events only; cannot satisfy the replica rule alone (one operator) and cannot hide a newer revision another source returns. | Several colluding operators in the query set. |
| Relay censorship | Publisher relays and trusted relays are both queried; publisher coverage required. | Censorship of every relay the publisher uses → unavailable (fail closed), not stale. |
| Eclipse attack | Query set fixed in advance: trusted (user/app) + publisher-declared (signed). Discovered relays never count. | Network-level eclipse of the client (not specific to Nostr). |
| Selective omission | Requires *all* evidence sources to omit; newer revisions from incomplete relays still count as candidates. | As above. |
| Conflicting revisions / publisher equivocation | Same `created_at` with different ids → `Conflicting`, fail closed. Different timestamps → newest wins (the publisher signed both). | A publisher can always publish a newer revision; that is their right. |
| Malicious publisher-selected relays | They can be replicas only beside a trusted replica; their empty answers only satisfy "publisher coverage", which only the publisher's own interests depend on. | A publisher can make their own listing unavailable. |
| Sybil URLs / one operator, many URLs | Operator grouping merges by host, registrable domain, shared address, known-operator table; merging only reduces counts. | An operator on unrelated domains and addresses is counted twice. DNS-based grouping is a heuristic. |
| Network partition | No completed source → `Unavailable`, never "stale" or success. | Checkout unavailable during partitions (by design). |
| Client/server disagreement | Server returns `409 listing_revision_mismatch` with its current id; client shows "refresh". | Client and server may see different relay sets; both must still agree on the exact id to proceed. |
| Listing changes during checkout | Client re-checks before approval and before every payment leg; supersedes or halts. | See above. |
| Policy weakening by adding/removing URLs | Policy counts operator groups of the fixed query set; failed relays stay in the evidence; config may only raise `min_replica_operators`; planted relays (NIP-65 of others, hints) never count. | Changing the *trusted* configuration is a user/operator decision. |

**Nostr has no global consensus.** No finite quorum proves global freshness.
The policy bounds how many independent operators would have to withhold a newer
revision, and turns every shortfall into an explicit `Unavailable`.

## Alternatives considered

| Criterion | A0 lower threshold | A curated "ADP-capable" set | B count publisher relays freely | **C+D replica evidence (chosen)** | E server-signed evidence | F/G new capability event + ADP relay network |
|---|---|---|---|---|---|---|
| Security | weaker | = | weaker (one relay decides) | stronger (replicas, operators, publisher coverage) | stronger audit | = |
| Checkout availability | ↑ | ↑ | ↑↑ | ↑↑ | = | ↑ long-term |
| Decentralization | = | ↓ curator authority | ↑ | ↑ | = | risk of authority |
| Censorship resistance | ↓ | ↓ | ↑ | ↑ | = | ? |
| Rollback / stale replay resistance | ↓ | = | ↓ | ↑ | ↑ | = |
| Relay-set manipulation resistance | ↓ | depends on curator | ↓ | ↑ | = | ? |
| Works with today's relays | = | needs probing | = | = | = | ✗ needs adoption |
| Works with existing ADP implementations | = | = | = | = (no wire change) | needs field | ✗ |
| Publisher complexity | none | none | none | none (publish to ≥2 operators, as today) | none | high |
| Client / server complexity | trivial | medium | low | medium | medium | high |
| Network overhead / latency | = | = | = | +publisher relays, bounded (≤5, one deadline) | = | ? |
| Migration | none | none | none | none | protocol field | new kinds |
| Long-term interoperability | = | fragmenting | = | ↑ (shared fixtures) | ↑ | fragmenting |

Rejected:
- **A0** is excluded (security regression, does not address R2–R5).
- **A** makes a curator an authority and still lets "capable" relays answer
  empty for listings they never received.
- **B** lets a single publisher-chosen relay decide currency.
- **E** is deferred: the quote already binds the exact revision; a structured
  409 carrying the server's revision gives most of the benefit without a
  protocol change.
- **F/G**: existing NIP-11/NIP-66 plus read-back verification suffice; a new
  capability event would fragment. `relay.arcadestr.com` remains a bootstrap
  default, never required.

## Decision

### D1 — Replica-based freshness policy (both implementations)

Evidence: one observation per relay of a **query set fixed before querying**
(trusted relays + up to 5 publisher NIP-65 write relays), each with role(s),
operator group, outcome (`completed`, `unreachable`, `auth_required`,
`rejected`, `timed_out`, `disconnected`, `failed`), events and latency.

A listing revision is **current** only when:
1. it is the newest valid revision among all candidates (any relay, any state,
   plus locally retained revisions), with no same-`created_at` rival;
2. ≥ 2 distinct operator groups from the query set completed (EOSE) and
   returned exactly it;
3. ≥ 1 of them is trusted (application/user/operator configured);
4. if the publisher declared write relays, ≥ 1 of their operator groups
   completed (empty answers count here).

Otherwise the result is `Unavailable(shortfall)` — `no_relay_answered`,
`no_trusted_replica`, `too_few_replicas`, `publisher_relays_unanswered`,
`absence_unconfirmed` — or `Superseded`/`Conflicting`/`NotFound`. Configuration
can only raise the replica requirement (`ADP_FRESHNESS_MIN_REPLICA_OPERATORS`
on the server). An explicitly configured debug relay set (client) uses a
single-operator development policy; this is never an automatic fallback.

Empty EOSE answers: not replicas; meaningful negative evidence only from the
publisher's own write relays (coverage) and for confirmed absence.

### D2 — Fulfillment authorization lifecycle moves to `kind:1035`

Separately decided (protocol change, ADP `0.5.0`): regular kinds are never
replaced, so the root survives cancellation. No production events existed, so
no migration is defined.

### D3 — Publication = buyable

Publishing reports per-relay OK results and a read-back on fresh queries; a
listing is reported published only when the read-back satisfies D1 (what a
buyer's checkout will require). No relay is privileged. Authorizations and
campaigns are read back by id under the same replica rule (republished once
if short). Revocations are republished once and reported if still short (they
are never rolled back locally).

### D4 — Diagnostics

- Specific user-facing shortfalls plus "relays unreachable / requires sign-in /
  refused / timed out" summaries.
- Structured server errors: `409 listing_revision_mismatch` (with
  `current_listing_event_id`) and `503 listing_evidence_insufficient` /
  `listing_revisions_conflict`.
- An expiring in-memory relay capability cache per (relay, kind) for
  diagnostics only, never evidence.

## Consequences

- Checkout succeeds whenever two independent operators (one trusted) hold the
  current revision, regardless of how many other relays are down — the
  reported failure (2 of 6 reachable, both holding the listing) now succeeds.
- Checkout now fails where it previously succeeded when a majority answered
  but only one operator held the listing, or the publisher's declared relays
  were all unreachable. Both are cases where acting was unjustified.
- Publishers need their listing on ≥ 2 independent operators, one of which
  buyers trust. Publishing to the default relays achieves this.
- Local development with one relay uses `--relay`/`ARCADESTR_RELAYS` (debug
  relays) to get the single-operator policy.

## Verification

- Shared conformance fixtures, byte-identical in both repositories:
  `core/tests/fixtures/relay-evidence/*.json` and
  `adp-server/tests/fixtures/relay-evidence/*.json` (22 freshness scenarios,
  5 grouping scenarios), run by `core/tests/relay_evidence_conformance.rs` and
  `adp-server/tests/relay_evidence_conformance.rs`.
- Loopback relay tests of every outcome: `core/tests/relay_evidence_outcomes.rs`,
  `adp-server/tests/multi_relay_freshness_tests.rs`.
- Publication read-back: `core/tests/relay_fetch_outcomes.rs`
  `publication_is_confirmed_by_replicas_despite_silent_ones`.

## Remaining limitations

- No finite set of relays proves global freshness; a coordinated eclipse of all
  queried operators can still show a stale revision.
- Operator grouping is heuristic (no public-suffix list; DNS may vary).
- NIP-42 authentication for reads is not implemented in the client; such
  relays count as `auth_required`.
- adp-server keeps no retained-revision floor (no listing cache by design).
- Revocation replication shortfalls are logged, not surfaced in the UI.
- Settlement gaps unrelated to relay evidence are tracked in
  `adp-server/docs/protocol-implementation-gaps.md` (P2).
