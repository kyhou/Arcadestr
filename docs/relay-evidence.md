# Relays, listing freshness and publication (operations guide)

Design and threat model: [ADR 0001](adr/0001-relay-evidence.md). This page is
the practical guide for buyers, publishers and developers.

## What the app checks before a payment

Before creating a purchase, before approval, and before every payment leg, the
app asks its relays for the listing and decides from the answers:

| Relay set | Where it comes from | Counts as |
|---|---|---|
| Trusted | `DEFAULT_RELAYS` plus non-indexer `DISCOVERY_RELAYS` (`core/src/relay_defaults.rs`); in debug mode only the debug relays | evidence; at least one must hold the listing |
| Publisher | The publisher's signed NIP-65 write relays (up to 5, cached 10 min) | evidence beside a trusted replica; one must answer |
| Others | Relays learned at runtime (follows, hints) | candidate events only, never evidence |

The listing is **current** when the newest revision is held by two independent
relay operators (one trusted) and a publisher relay answered. Relays on the
same host or domain count once (`nos.lol` and `nostr.mom` are one operator).
Relays that are still connecting get the full 10-second deadline.

Local development: pass `--relay ws://127.0.0.1:7777` (or `ARCADESTR_RELAYS`).
An explicit debug relay set uses a one-operator development policy.

## Messages and what to do

| Message (start) | Meaning | What to do |
|---|---|---|
| `couldn't check the listing: none of the N relays asked answered` | No relay finished the query (offline, firewall, all down) | Check the connection; try again |
| `couldn't confirm the listing: none of your relays holds this revision` | Only publisher or other relays have it | Publisher: publish to a default relay. Buyer: try later |
| `couldn't confirm the listing: 1 independent relay operator(s) hold this revision, 2 needed` | Not replicated enough | Publisher: republish; buyer: try later |
| `couldn't confirm the listing: none of the publisher's N relay(s) answered` | The publisher's own relays are down; a newer revision could be there | Try later; publisher: check their relays |
| `the listing was revised (…); review and approve the new terms` | A newer revision exists | Review and approve again |
| `conflicting listing revisions share the same timestamp` | Publisher published two different revisions at one second | Publisher must publish a new revision |
| `the distribution server sees a different current listing revision (…)` | Server and app disagree | Refresh the store page and retry |
| `the distribution server couldn't confirm the listing on its relays: …` | Server-side shortfall (`503 listing_evidence_insufficient`) | Try later; operator: see adp-server README |

Unavailable evidence never means the listing is stale or fake. The app refuses
to pay until evidence is sufficient; nothing is charged.

The parenthesized part lists relays that did not answer, grouped by reason
(`unreachable`, `requires sign-in`, `refused the query`, `timed out`), and
relays recently seen not to keep game listings.

## Publishing

Publishing sends to every connected relay, records each relay's `OK` result,
then reads the listing back on fresh queries. It is reported as published only
when a buyer's checkout would accept it (two independent operators, one
trusted). Otherwise the publish step fails with a summary such as:

```text
accepted by 4 of 6 relays; read back from 1 independent operator(s);
rejected: wss://x (blocked: kind 30402 is not allowed); accepted but not read back: wss://y
```

- `rejected` relays refused the kind or require payment/sign-in.
- `accepted but not read back` relays acknowledged but did not serve the event
  (shadow rejection, eviction, or lag). An `OK` is never proof of storage.

Access permissions (`kind:1035`) and campaigns are read back by event id and
republished once if needed. Revocations are republished once; a remaining
shortfall is logged.

Publishers should keep their NIP-65 write list small, current, and on relays
that accept ADP kinds. The `adp-relay-probe` tool (adp-server repository)
reports which relays accept and serve each kind.

## Diagnostics in logs

- `Checkout listing evidence`: coordinate, outcome, and a JSON row per relay
  (URL, operator, roles, outcome, holds selected revision, newest revision seen,
  latency).
- `Listing publication report` / `Relay publication acknowledgements`: per-relay
  publish results and read-back.

Logs contain relay URLs and public event ids only; no keys or tokens.
