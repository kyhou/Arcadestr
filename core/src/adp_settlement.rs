//! Pure domain rules for experimental ADP split settlement version 1.
use nostr::{Event, EventBuilder, Kind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

pub const TERMS_KIND: u16 = 1032;
pub const QUOTE_KIND: u16 = 1033;
pub const RECOVERY_KIND: u16 = 1034;
pub const SETTLEMENT_VERSION: u16 = 1;
/// Default processor payment window.
pub const PAYMENT_WINDOW_SECS: u64 = 1_800;
/// Default minimum confirmation window (the quote never closes earlier).
pub const CONFIRMATION_WINDOW_SECS: u64 = 86_400;
/// Default processor cap on the confirmation window. The window stretches to
/// the latest preflighted invoice expiry, but never beyond this.
pub const MAX_CONFIRMATION_WINDOW_SECS: u64 = 604_800;
/// Protocol ceiling every verifier enforces regardless of processor policy:
/// longer windows would let one wallet hold a partial-payment refund hostage.
pub const PROTOCOL_MAX_CONFIRMATION_WINDOW_SECS: u64 = 2_592_000;
pub const RECOVERY_CLAIM_GRACE_SECS: u64 = 3_600;
pub const REFUND_DUE_SECS: u64 = 604_800;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FeePolicy {
    None,
    Fixed {
        amount_msat: u64,
    },
    BasisPoints {
        basis_points: u64,
        #[serde(default)]
        minimum_msat: Option<u64>,
        #[serde(default)]
        maximum_msat: Option<u64>,
    },
}

/// What a distribution service advertises about fees, as the publisher sees it.
/// Derived from the service's public capabilities; the signed terms event stays
/// authoritative for any fee that is actually accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ServiceFeeOffer {
    /// The service has no fee terms and keeps nothing from sales.
    /// `paid_sales` says whether it still sells paid games on those terms.
    NoFee { paid_sales: bool },
    /// The service charges a fee under signed terms the publisher must accept.
    Terms { fee: FeePolicy },
    /// The service offers fee terms this app cannot use.
    Unsupported { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommercialTerms {
    pub version: u16,
    pub operator_pubkey: String,
    pub payment_destination: String,
    pub fee: FeePolicy,
    #[serde(default)]
    pub limitations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedTermsRef {
    pub operator_pubkey: String,
    pub terms_event_id: String,
}

/// Local publication intent, not a new protocol event or settlement approval.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "intent", rename_all = "snake_case")]
pub enum PublisherCommercialIntent {
    #[default]
    Preserve,
    ReplaceAfterReview {
        review: PublisherTermsReview,
    },
    /// Deliberately unavailable until prospective operator retirement is agreed.
    Retire,
}

impl PublisherCommercialIntent {
    pub fn is_preserve(&self) -> bool {
        matches!(self, Self::Preserve)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublisherTermsContext {
    pub publisher_pubkey: String,
    pub servers: Vec<String>,
    pub price_sats: u64,
    pub developer_destination: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublisherTermsReview {
    pub context: PublisherTermsContext,
    pub accepted_terms: Vec<AcceptedTermsRef>,
    pub offers: Vec<CommercialTerms>,
    pub legs: Vec<PaymentLeg>,
}

/// Validated live endpoint capabilities, supplied by the existing ADP discovery path.
#[derive(Debug, Clone)]
pub struct PublisherTermsServer {
    pub url: String,
    pub operator_pubkey: String,
    pub version: u16,
    pub split_enabled: bool,
    pub advertised_terms: Option<String>,
}

/// Decode exact developer acceptance; never substitute a current advertisement.
pub fn listing_accepted_terms(event: &Event) -> Result<Vec<AcceptedTermsRef>, SettlementError> {
    if event.kind.as_u16() != 30402 || event.verify().is_err() {
        return Err(SettlementError::Event("invalid source listing".into()));
    }
    let mut refs = BTreeMap::new();
    for tag in event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().map(String::as_str) == Some("adp_terms"))
    {
        let [_, operator, root] = tag.as_slice() else {
            return Err(SettlementError::TermsCoverage(
                "malformed acceptance".into(),
            ));
        };
        canonical_terms_reference(operator, root)?;
        if refs
            .insert(
                operator.clone(),
                AcceptedTermsRef {
                    operator_pubkey: operator.clone(),
                    terms_event_id: root.clone(),
                },
            )
            .is_some()
        {
            return Err(SettlementError::TermsCoverage("duplicate operator".into()));
        }
    }
    Ok(refs.into_values().collect())
}

fn canonical_terms_reference(operator: &str, root: &str) -> Result<(), SettlementError> {
    if !crate::is_sha256_hex(operator)
        || !crate::is_sha256_hex(root)
        || operator
            .bytes()
            .chain(root.bytes())
            .any(|b| b.is_ascii_uppercase())
        || nostr::PublicKey::from_hex(operator).is_err()
    {
        return Err(SettlementError::TermsCoverage(
            "noncanonical operator or root".into(),
        ));
    }
    Ok(())
}

/// Consent is pinned to a complete local review. This never mutates an old
/// listing, quote, receipt, or terms event and grants no payment authority.
pub fn publisher_commercial_references(
    intent: &PublisherCommercialIntent,
    source: Option<&Event>,
    fresh: Option<&PublisherTermsReview>,
) -> Result<Vec<AcceptedTermsRef>, SettlementError> {
    match intent {
        PublisherCommercialIntent::Preserve => source.map(listing_accepted_terms).transpose().map(Option::unwrap_or_default),
        PublisherCommercialIntent::ReplaceAfterReview { review } if fresh == Some(review) => {
            let previous = source.map(listing_accepted_terms).transpose()?.unwrap_or_default();
            if previous.iter().any(|old| !review.accepted_terms.iter().any(|new| new.operator_pubkey == old.operator_pubkey)) {
                return Err(SettlementError::TermsCoverage("replacement cannot implicitly retire an operator; prospective retirement is unavailable".into()));
            }
            Ok(review.accepted_terms.clone())
        }
        PublisherCommercialIntent::ReplaceAfterReview { .. } => Err(SettlementError::TermsCoverage("commercial terms or allocation changed; review and approve again".into())),
        PublisherCommercialIntent::Retire => Err(SettlementError::TermsCoverage("operator retirement is unavailable pending an agreed prospective workflow; historical sales remain unchanged".into())),
    }
}

fn valid_commercial_destination(value: &str) -> bool {
    if value.chars().any(char::is_whitespace) {
        return false;
    }
    if let Ok(url) = url::Url::parse(value) {
        return url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https"
                || (cfg!(debug_assertions)
                    && url.scheme() == "http"
                    && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))));
    }
    let parts = value.split('@').collect::<Vec<_>>();
    parts.len() == 2
        && !parts[0].is_empty()
        && !parts[0].chars().any(|c| matches!(c, '/' | '?' | '#' | ':'))
        && url::Url::parse(&format!("https://{}", parts[1])).is_ok_and(|url| {
            url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
}

/// Build the same deterministic allocation as buyer quote verification, without
/// requesting an invoice. `events` must include exact roots and the observed
/// operator terms history from a successful bounded relay query. Absence of a
/// withdrawal here is not a claim of global relay completeness.
pub fn review_publisher_terms(
    context: &PublisherTermsContext,
    servers: &[PublisherTermsServer],
    accepted: &[AcceptedTermsRef],
    events: &[Event],
    require_advertised: bool,
    now: u64,
) -> Result<PublisherTermsReview, SettlementError> {
    if servers.len() != context.servers.len()
        || servers
            .iter()
            .zip(&context.servers)
            .any(|(info, url)| &info.url != url)
        || !crate::is_sha256_hex(&context.publisher_pubkey)
        || context
            .publisher_pubkey
            .bytes()
            .any(|b| b.is_ascii_uppercase())
        || nostr::PublicKey::from_hex(&context.publisher_pubkey).is_err()
    {
        return Err(SettlementError::TermsCoverage(
            "publication context mismatch".into(),
        ));
    }
    let operators = servers
        .iter()
        .map(|s| ServerOperator {
            url: s.url.clone(),
            operator_pubkey: s.operator_pubkey.clone(),
        })
        .collect::<Vec<_>>();
    let accepted = validate_terms_coverage(&operators, accepted)?;
    if accepted.is_empty() {
        return Err(SettlementError::TermsCoverage(
            "no operator terms selected".into(),
        ));
    }
    let mut offers = Vec::new();
    for reference in &accepted {
        canonical_terms_reference(&reference.operator_pubkey, &reference.terms_event_id)?;
        for server in servers
            .iter()
            .filter(|s| s.operator_pubkey == reference.operator_pubkey)
        {
            if server.version != SETTLEMENT_VERSION || !server.split_enabled {
                return Err(SettlementError::Version);
            }
            if require_advertised
                && server.advertised_terms.as_deref() != Some(&reference.terms_event_id)
            {
                return Err(SettlementError::TermsCoverage(
                    "advertised terms changed; review again".into(),
                ));
            }
        }
        let root = events
            .iter()
            .find(|e| e.id.to_hex() == reference.terms_event_id)
            .ok_or_else(|| SettlementError::TermsCoverage("exact terms root unavailable".into()))?;
        let TermsPayload::Offer { terms } = parse_terms_event(root)? else {
            return Err(SettlementError::TermsCoverage(
                "root is not an offer".into(),
            ));
        };
        if terms.operator_pubkey != reference.operator_pubkey || root.created_at.as_secs() > now {
            return Err(SettlementError::TermsCoverage(
                "wrong operator or future offer".into(),
            ));
        }
        // Destinations follow the existing Lightning-address contract. Limitations
        // are operator-authored disclosure text, not invented client policy rules.
        if !valid_commercial_destination(&terms.payment_destination) {
            return Err(SettlementError::TermsCoverage(
                "invalid operator destination".into(),
            ));
        }
        for event in events.iter().filter(|e| {
            e.pubkey == root.pubkey
                && e.created_at.as_secs() <= now
                && e.kind.as_u16() == TERMS_KIND
        }) {
            if event.verify().is_err() {
                continue;
            }
            if let Ok(TermsPayload::Withdraw { terms_event_id, .. }) = parse_terms_event(event) {
                if terms_event_id == reference.terms_event_id {
                    verify_terms_withdrawal(event, root)?;
                    return Err(SettlementError::TermsCoverage(
                        "accepted terms were withdrawn; no new publication".into(),
                    ));
                }
            }
        }
        offers.push((terms, reference.terms_event_id.clone()));
    }
    let gross = context
        .price_sats
        .checked_mul(1000)
        .ok_or(SettlementError::Overflow)?;
    let legs = if gross == 0 && !require_advertised {
        // Preserve existing references during a non-payment listing update;
        // grants/public access never acquire payment legs or require settlement.
        Vec::new()
    } else {
        if !valid_commercial_destination(&context.developer_destination) {
            return Err(SettlementError::TermsCoverage(
                "invalid developer destination".into(),
            ));
        }
        build_payment_legs(
            gross,
            &context.publisher_pubkey,
            &context.developer_destination,
            &offers,
        )?
    };
    Ok(PublisherTermsReview {
        context: context.clone(),
        accepted_terms: accepted,
        offers: offers.into_iter().map(|(terms, _)| terms).collect(),
        legs,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerOperator {
    pub url: String,
    pub operator_pubkey: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentRole {
    Developer,
    Operator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentLeg {
    pub leg_id: String,
    pub role: PaymentRole,
    pub recipient_pubkey: String,
    pub destination: String,
    pub amount_msat: u64,
    #[serde(default)]
    pub accepted_terms_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundDestination {
    pub endpoint: String,
    pub min_sendable_msat: u64,
    pub max_sendable_msat: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoicePreflight {
    pub leg_id: String,
    pub recipient_pubkey: String,
    pub amount_msat: u64,
    pub payment_hash: String,
    pub lnurl_origin: String,
    pub callback: String,
    pub lsp_pubkey: String,
    pub invoice_expires_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteState {
    Draft,
    Preflighting,
    Active,
    Failed,
    Settled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedQuote {
    pub version: u16,
    pub quote_id: String,
    pub buyer_pubkey: String,
    pub listing_event_id: String,
    pub listing_coordinate: String,
    pub processor_pubkey: String,
    pub gross_msat: u64,
    pub issued_at: u64,
    pub payment_expires_at: u64,
    pub confirmation_expires_at: u64,
    pub refund_destination_commitment: String,
    pub legs: Vec<PaymentLeg>,
    pub state: QuoteState,
    #[serde(default)]
    pub failure_at: Option<u64>,
}

/// Processor-chosen quote deadlines. The confirmation deadline is
/// `max(issued_at + min_confirmation, latest invoice expiry)` and the latest
/// invoice expiry may not exceed `issued_at + max_confirmation`. Clients do not
/// know the processor's policy; they enforce [`validate_quote_deadlines`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteDeadlinePolicy {
    pub payment_window_secs: u64,
    pub min_confirmation_window_secs: u64,
    pub max_confirmation_window_secs: u64,
}

impl Default for QuoteDeadlinePolicy {
    fn default() -> Self {
        Self {
            payment_window_secs: PAYMENT_WINDOW_SECS,
            min_confirmation_window_secs: CONFIRMATION_WINDOW_SECS,
            max_confirmation_window_secs: MAX_CONFIRMATION_WINDOW_SECS,
        }
    }
}

impl QuoteDeadlinePolicy {
    /// `0 < payment <= min_confirmation <= max_confirmation <= protocol ceiling`.
    pub fn validate(&self) -> Result<(), SettlementError> {
        if self.payment_window_secs == 0
            || self.payment_window_secs > self.min_confirmation_window_secs
            || self.min_confirmation_window_secs > self.max_confirmation_window_secs
            || self.max_confirmation_window_secs > PROTOCOL_MAX_CONFIRMATION_WINDOW_SECS
        {
            return Err(SettlementError::Quote(format!(
                "deadline policy must satisfy 0 < payment ({}) <= min confirmation ({}) <= max confirmation ({}) <= {}",
                self.payment_window_secs,
                self.min_confirmation_window_secs,
                self.max_confirmation_window_secs,
                PROTOCOL_MAX_CONFIRMATION_WINDOW_SECS
            )));
        }
        Ok(())
    }
}

/// Structural deadline invariants every verifier checks, independent of the
/// processor's configured policy.
pub fn validate_quote_deadlines(quote: &SignedQuote) -> Result<(), SettlementError> {
    let ceiling = quote
        .issued_at
        .checked_add(PROTOCOL_MAX_CONFIRMATION_WINDOW_SECS)
        .ok_or(SettlementError::Overflow)?;
    if quote.payment_expires_at <= quote.issued_at
        || quote.confirmation_expires_at < quote.payment_expires_at
        || quote.confirmation_expires_at > ceiling
    {
        return Err(SettlementError::Quote("non-canonical deadlines".into()));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregateProofLeg {
    pub leg_id: String,
    pub role: PaymentRole,
    pub recipient_pubkey: String,
    pub amount_msat: u64,
    pub payment_hash: String,
    pub proof_type: String,
    pub proof_reference: String,
    #[serde(default)]
    pub accepted_terms_id: Option<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SettlementError {
    #[error("unsupported settlement version")]
    Version,
    #[error("fixed fee must be positive")]
    FixedFeeZero,
    #[error("basis points must be positive")]
    BasisPointsZero,
    #[error("fee bounds are invalid")]
    InvalidBounds,
    #[error("fee arithmetic overflow")]
    Overflow,
    #[error("operator terms coverage is missing or conflicting: {0}")]
    TermsCoverage(String),
    #[error("aggregate operator fees must be less than gross")]
    FeesConsumeGross,
    #[error("split settlement only supports SAT, SATS, or exactly convertible BTC")]
    UnsupportedCurrency,
    #[error("invalid amount")]
    InvalidAmount,
    #[error("quote invariant failed: {0}")]
    Quote(String),
    #[error("invoice preflight mismatch: {0}")]
    Preflight(String),
    #[error("refund destination cannot receive every possible principal refund")]
    RefundDestination,
    #[error("aggregate proof invariant failed: {0}")]
    Aggregate(String),
    #[error("serialization failed")]
    Serialization,
    #[error("invalid signed settlement event: {0}")]
    Event(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TermsPayload {
    Offer {
        terms: CommercialTerms,
    },
    Withdraw {
        version: u16,
        terms_event_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryEvidence {
    pub version: u16,
    pub quote_id: String,
    pub quote_event_id: String,
    pub buyer_pubkey: String,
    pub processor_pubkey: String,
    pub failure_at: u64,
    pub paid_leg_ids: Vec<String>,
    pub evidence_commitment: String,
}

pub fn build_terms_event_builder(payload: &TermsPayload) -> Result<EventBuilder, SettlementError> {
    match payload {
        TermsPayload::Offer { terms } if terms.version != SETTLEMENT_VERSION => {
            return Err(SettlementError::Version)
        }
        TermsPayload::Withdraw { version, .. } if *version != SETTLEMENT_VERSION => {
            return Err(SettlementError::Version)
        }
        _ => {}
    }
    let content = serde_json::to_string(payload).map_err(|_| SettlementError::Serialization)?;
    Ok(EventBuilder::new(Kind::Custom(TERMS_KIND), content))
}

pub fn parse_terms_event(event: &Event) -> Result<TermsPayload, SettlementError> {
    if event.kind.as_u16() != TERMS_KIND || event.verify().is_err() {
        return Err(SettlementError::Event("wrong kind or signature".into()));
    }
    let payload: TermsPayload = serde_json::from_str(&event.content)
        .map_err(|_| SettlementError::Event("malformed terms payload".into()))?;
    match &payload {
        TermsPayload::Offer { terms } => {
            if terms.version != SETTLEMENT_VERSION || terms.operator_pubkey != event.pubkey.to_hex()
            {
                return Err(SettlementError::Event(
                    "offer signer is not the operator".into(),
                ));
            }
            terms.fee.amount_msat(1)?;
        }
        TermsPayload::Withdraw {
            version,
            terms_event_id,
        } => {
            if *version != SETTLEMENT_VERSION
                || terms_event_id.len() != 64
                || hex::decode(terms_event_id).is_err()
            {
                return Err(SettlementError::Event("invalid withdrawal root".into()));
            }
        }
    }
    Ok(payload)
}

pub fn verify_terms_withdrawal(withdrawal: &Event, root: &Event) -> Result<(), SettlementError> {
    let offer = parse_terms_event(root)?;
    let withdrawn = parse_terms_event(withdrawal)?;
    if !matches!(offer, TermsPayload::Offer { .. })
        || withdrawal.pubkey != root.pubkey
        || !matches!(withdrawn, TermsPayload::Withdraw { ref terms_event_id, .. } if terms_event_id == &root.id.to_hex())
    {
        return Err(SettlementError::Event(
            "withdrawal does not bind the operator root".into(),
        ));
    }
    Ok(())
}

pub fn verify_quote_event(
    event: &Event,
    decrypted_quote_json: &str,
) -> Result<SignedQuote, SettlementError> {
    if event.kind.as_u16() != QUOTE_KIND || event.verify().is_err() {
        return Err(SettlementError::Event(
            "wrong quote kind or signature".into(),
        ));
    }
    let quote: SignedQuote = serde_json::from_str(decrypted_quote_json)
        .map_err(|_| SettlementError::Event("malformed quote payload".into()))?;
    if quote.version != SETTLEMENT_VERSION || quote.processor_pubkey != event.pubkey.to_hex() {
        return Err(SettlementError::Event(
            "quote signer is not the processor".into(),
        ));
    }
    validate_leg_set(quote.gross_msat, &quote.legs)?;
    validate_quote_deadlines(&quote)?;
    Ok(quote)
}

/// Compare a processor quote with the developer's signed listing and exact
/// accepted term roots. A valid processor signature alone is not consent.
pub fn verify_quote_listing_terms(
    quote: &SignedQuote,
    listing: &Event,
    term_events: &[Event],
) -> Result<(), SettlementError> {
    if listing.verify().is_err() || listing.kind.as_u16() != 30402 {
        return Err(SettlementError::Quote("invalid source listing".into()));
    }
    let one = |name: &str| -> Result<Vec<String>, SettlementError> {
        let values: Vec<_> = listing
            .tags
            .iter()
            .filter(|t| t.as_slice().first().map(String::as_str) == Some(name))
            .collect();
        if values.len() != 1 {
            return Err(SettlementError::Quote(format!(
                "ambiguous or missing {name}"
            )));
        }
        Ok(values[0].as_slice().to_vec())
    };
    let identifier = one("d")?;
    let destination = one("lud16")?;
    let price = one("price")?;
    if identifier.len() != 2
        || identifier[1].is_empty()
        || destination.len() != 2
        || destination[1].trim().is_empty()
        || price.len() != 3
    {
        return Err(SettlementError::Quote(
            "malformed or unsupported listing policy".into(),
        ));
    }
    let mut accepted = BTreeMap::new();
    for tag in listing
        .tags
        .iter()
        .filter(|t| t.as_slice().first().map(String::as_str) == Some("adp_terms"))
    {
        let v = tag.as_slice();
        if v.len() != 3 || accepted.insert(v[1].clone(), v[2].clone()).is_some() {
            return Err(SettlementError::TermsCoverage(
                "ambiguous accepted roots".into(),
            ));
        }
    }
    if accepted.is_empty()
        || accepted.len() != term_events.len()
        || !accepted.contains_key(&quote.processor_pubkey)
    {
        return Err(SettlementError::TermsCoverage(
            "processor or accepted roots missing".into(),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut operators = Vec::new();
    for event in term_events {
        let TermsPayload::Offer { terms } = parse_terms_event(event)? else {
            return Err(SettlementError::TermsCoverage(
                "withdrawal is not an offer".into(),
            ));
        };
        let id = event.id.to_hex();
        if accepted.get(&terms.operator_pubkey) != Some(&id)
            || !seen.insert(terms.operator_pubkey.clone())
        {
            return Err(SettlementError::TermsCoverage(
                "unaccepted or duplicate terms".into(),
            ));
        }
        operators.push((terms, id));
    }
    let gross = parse_gross_msat(&price[1], &price[2])?;
    let legs = build_payment_legs(gross, &listing.pubkey.to_hex(), &destination[1], &operators)?;
    if quote.listing_event_id != listing.id.to_hex()
        || quote.listing_coordinate
            != format!("30402:{}:{}", listing.pubkey.to_hex(), identifier[1])
        || quote.gross_msat != gross
        || quote.legs != legs
    {
        return Err(SettlementError::Quote(
            "quote differs from developer-accepted split".into(),
        ));
    }
    Ok(())
}

/// Validate the existing ADP invoice response against its immutable plan. This
/// checks the BOLT11 signature/hash/amount and disclosed expiry, not an invented
/// signed preflight protocol. Expired originals may still be reconciled.
#[cfg(feature = "native")]
pub fn verify_original_invoice(
    quote: &SignedQuote,
    invoice: &crate::adp_client::SettlementInvoiceResponse,
) -> Result<(), SettlementError> {
    let parsed = invoice
        .bolt11
        .parse::<lightning_invoice::Bolt11Invoice>()
        .map_err(|_| SettlementError::Preflight("invalid BOLT11".into()))?;
    let leg = quote
        .legs
        .iter()
        .find(|leg| leg.leg_id == invoice.leg_id)
        .ok_or_else(|| SettlementError::Preflight("unknown leg".into()))?;
    if invoice.quote_id != quote.quote_id
        || invoice.attempt_id.is_empty()
        || invoice.amount_msat != leg.amount_msat
        || parsed.amount_milli_satoshis() != Some(leg.amount_msat)
        || parsed.payment_hash().to_string() != invoice.payment_hash
        || parsed
            .duration_since_epoch()
            .as_secs()
            .checked_add(parsed.expiry_time().as_secs())
            != Some(invoice.expires_at)
        || invoice.expires_at > quote.confirmation_expires_at
    {
        return Err(SettlementError::Preflight(
            "original invoice differs from quote or BOLT11".into(),
        ));
    }
    Ok(())
}

pub fn verify_recovery_event(
    event: &Event,
    decrypted_evidence_json: &str,
) -> Result<RecoveryEvidence, SettlementError> {
    if event.kind.as_u16() != RECOVERY_KIND || event.verify().is_err() {
        return Err(SettlementError::Event(
            "wrong recovery kind or signature".into(),
        ));
    }
    let evidence: RecoveryEvidence = serde_json::from_str(decrypted_evidence_json)
        .map_err(|_| SettlementError::Event("malformed recovery payload".into()))?;
    if evidence.version != SETTLEMENT_VERSION
        || (event.pubkey.to_hex() != evidence.processor_pubkey
            && event.pubkey.to_hex() != evidence.buyer_pubkey)
    {
        return Err(SettlementError::Event(
            "recovery signer has no purchase role".into(),
        ));
    }
    Ok(evidence)
}

impl FeePolicy {
    pub fn amount_msat(&self, gross_msat: u64) -> Result<u64, SettlementError> {
        match self {
            Self::None => Ok(0),
            Self::Fixed { amount_msat: 0 } => Err(SettlementError::FixedFeeZero),
            Self::Fixed { amount_msat } => Ok(*amount_msat),
            Self::BasisPoints {
                basis_points: 0, ..
            } => Err(SettlementError::BasisPointsZero),
            Self::BasisPoints {
                basis_points,
                minimum_msat,
                maximum_msat,
            } => {
                if minimum_msat
                    .zip(*maximum_msat)
                    .is_some_and(|(min, max)| min > max)
                {
                    return Err(SettlementError::InvalidBounds);
                }
                let raw = (gross_msat as u128)
                    .checked_mul(*basis_points as u128)
                    .ok_or(SettlementError::Overflow)?
                    / 10_000;
                let mut amount = u64::try_from(raw).map_err(|_| SettlementError::Overflow)?;
                if let Some(min) = minimum_msat {
                    amount = amount.max(*min);
                }
                if let Some(max) = maximum_msat {
                    amount = amount.min(*max);
                }
                Ok(amount)
            }
        }
    }
}

pub fn validate_terms_coverage(
    servers: &[ServerOperator],
    accepted: &[AcceptedTermsRef],
) -> Result<Vec<AcceptedTermsRef>, SettlementError> {
    let operators: BTreeSet<_> = servers.iter().map(|s| s.operator_pubkey.as_str()).collect();
    let mut by_operator = BTreeMap::new();
    for reference in accepted {
        if !operators.contains(reference.operator_pubkey.as_str())
            || by_operator
                .insert(reference.operator_pubkey.clone(), reference.clone())
                .is_some()
        {
            return Err(SettlementError::TermsCoverage(
                reference.operator_pubkey.clone(),
            ));
        }
    }
    if by_operator.len() != operators.len() {
        let missing = operators
            .into_iter()
            .find(|op| !by_operator.contains_key(*op))
            .unwrap_or("unknown");
        return Err(SettlementError::TermsCoverage(missing.to_string()));
    }
    Ok(by_operator.into_values().collect())
}

pub fn build_payment_legs(
    gross_msat: u64,
    developer_pubkey: &str,
    developer_destination: &str,
    operators: &[(CommercialTerms, String)],
) -> Result<Vec<PaymentLeg>, SettlementError> {
    let mut legs = Vec::new();
    let mut fees = 0_u64;
    for (terms, terms_id) in operators {
        if terms.version != SETTLEMENT_VERSION {
            return Err(SettlementError::Version);
        }
        let amount = terms.fee.amount_msat(gross_msat)?;
        fees = fees.checked_add(amount).ok_or(SettlementError::Overflow)?;
        if amount > 0 {
            legs.push(PaymentLeg {
                leg_id: format!("operator:{}", terms.operator_pubkey),
                role: PaymentRole::Operator,
                recipient_pubkey: terms.operator_pubkey.clone(),
                destination: terms.payment_destination.clone(),
                amount_msat: amount,
                accepted_terms_id: Some(terms_id.clone()),
            });
        }
    }
    if fees >= gross_msat {
        return Err(SettlementError::FeesConsumeGross);
    }
    legs.push(PaymentLeg {
        leg_id: "developer".into(),
        role: PaymentRole::Developer,
        recipient_pubkey: developer_pubkey.into(),
        destination: developer_destination.into(),
        amount_msat: gross_msat - fees,
        accepted_terms_id: None,
    });
    legs.sort_by(|a, b| {
        (&a.amount_msat, &a.role, &a.recipient_pubkey).cmp(&(
            &b.amount_msat,
            &b.role,
            &b.recipient_pubkey,
        ))
    });
    Ok(legs)
}

pub fn parse_gross_msat(amount: &str, currency: &str) -> Result<u64, SettlementError> {
    match currency.to_ascii_uppercase().as_str() {
        "SAT" | "SATS" => amount
            .parse::<u64>()
            .ok()
            .and_then(|v| v.checked_mul(1_000))
            .ok_or(SettlementError::InvalidAmount),
        "BTC" => {
            let (whole, fraction) = amount.split_once('.').unwrap_or((amount, ""));
            if fraction.len() > 11
                || whole.starts_with('-')
                || !fraction.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(SettlementError::InvalidAmount);
            }
            let whole = whole
                .parse::<u64>()
                .map_err(|_| SettlementError::InvalidAmount)?;
            let mut fractional = fraction.to_string();
            fractional.extend(std::iter::repeat_n('0', 11 - fractional.len()));
            let fraction = fractional
                .parse::<u64>()
                .map_err(|_| SettlementError::InvalidAmount)?;
            whole
                .checked_mul(100_000_000_000)
                .and_then(|v| v.checked_add(fraction))
                .ok_or(SettlementError::Overflow)
        }
        _ => Err(SettlementError::UnsupportedCurrency),
    }
}

pub fn destination_commitment(destination: &RefundDestination) -> Result<String, SettlementError> {
    canonical_commitment(destination)
}

impl SignedQuote {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        quote_id: String,
        buyer_pubkey: String,
        listing_event_id: String,
        listing_coordinate: String,
        processor_pubkey: String,
        gross_msat: u64,
        issued_at: u64,
        destination: &RefundDestination,
        legs: Vec<PaymentLeg>,
    ) -> Result<Self, SettlementError> {
        Self::new_with_policy(
            quote_id,
            buyer_pubkey,
            listing_event_id,
            listing_coordinate,
            processor_pubkey,
            gross_msat,
            issued_at,
            destination,
            legs,
            &QuoteDeadlinePolicy::default(),
        )
    }

    /// Builds a draft quote whose confirmation deadline starts at the policy
    /// minimum; [`Self::activate_with_policy`] may stretch it to cover the
    /// preflighted invoices.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_policy(
        quote_id: String,
        buyer_pubkey: String,
        listing_event_id: String,
        listing_coordinate: String,
        processor_pubkey: String,
        gross_msat: u64,
        issued_at: u64,
        destination: &RefundDestination,
        legs: Vec<PaymentLeg>,
        policy: &QuoteDeadlinePolicy,
    ) -> Result<Self, SettlementError> {
        policy.validate()?;
        validate_leg_set(gross_msat, &legs)?;
        validate_refund_destination(destination, &legs)?;
        Ok(Self {
            version: SETTLEMENT_VERSION,
            quote_id,
            buyer_pubkey,
            listing_event_id,
            listing_coordinate,
            processor_pubkey,
            gross_msat,
            issued_at,
            payment_expires_at: issued_at
                .checked_add(policy.payment_window_secs)
                .ok_or(SettlementError::Overflow)?,
            confirmation_expires_at: issued_at
                .checked_add(policy.min_confirmation_window_secs)
                .ok_or(SettlementError::Overflow)?,
            refund_destination_commitment: destination_commitment(destination)?,
            legs,
            state: QuoteState::Draft,
            failure_at: None,
        })
    }

    /// Latest invoice expiry a processor using `policy` may accept for this
    /// quote: `issued_at + max_confirmation_window_secs`.
    pub fn max_invoice_expires_at(
        &self,
        policy: &QuoteDeadlinePolicy,
    ) -> Result<u64, SettlementError> {
        self.issued_at
            .checked_add(policy.max_confirmation_window_secs)
            .ok_or(SettlementError::Overflow)
    }

    pub fn activate(
        &mut self,
        now: u64,
        attempts: &[InvoicePreflight],
    ) -> Result<(), SettlementError> {
        self.activate_with_policy(now, attempts, &QuoteDeadlinePolicy::default())
    }

    /// Activates the quote and stretches the confirmation deadline to the
    /// latest preflighted invoice expiry, so every disclosed invoice stays
    /// payable for the whole quote lifetime. The deadline is fixed from here
    /// on; replacement invoices must fit inside it.
    pub fn activate_with_policy(
        &mut self,
        now: u64,
        attempts: &[InvoicePreflight],
        policy: &QuoteDeadlinePolicy,
    ) -> Result<(), SettlementError> {
        policy.validate()?;
        if !matches!(self.state, QuoteState::Draft | QuoteState::Preflighting)
            || now > self.payment_expires_at
        {
            return Err(SettlementError::Quote("quote is not activatable".into()));
        }
        let by_leg: BTreeMap<_, _> = attempts.iter().map(|a| (a.leg_id.as_str(), a)).collect();
        if by_leg.len() != self.legs.len() {
            return Err(SettlementError::Preflight(
                "every positive leg requires exactly one invoice".into(),
            ));
        }
        let max_expiry = self.max_invoice_expires_at(policy)?;
        let mut confirmation_expires_at = self.confirmation_expires_at;
        for leg in &self.legs {
            let attempt = by_leg
                .get(leg.leg_id.as_str())
                .ok_or_else(|| SettlementError::Preflight(leg.leg_id.clone()))?;
            if attempt.amount_msat != leg.amount_msat
                || attempt.recipient_pubkey != leg.recipient_pubkey
                || attempt.invoice_expires_at <= now
                || attempt.invoice_expires_at > max_expiry
                || attempt.payment_hash.len() != 64
            {
                return Err(SettlementError::Preflight(leg.leg_id.clone()));
            }
            confirmation_expires_at = confirmation_expires_at.max(attempt.invoice_expires_at);
        }
        self.confirmation_expires_at = confirmation_expires_at;
        validate_quote_deadlines(self)?;
        self.state = QuoteState::Active;
        Ok(())
    }

    pub fn fail(&mut self, failure_at: u64) -> Result<(), SettlementError> {
        if matches!(self.state, QuoteState::Settled)
            || self
                .failure_at
                .is_some_and(|existing| existing != failure_at)
        {
            return Err(SettlementError::Quote("failure time is immutable".into()));
        }
        self.failure_at = Some(failure_at);
        self.state = QuoteState::Failed;
        Ok(())
    }

    pub fn refund_due_at(&self) -> Result<u64, SettlementError> {
        self.failure_at
            .ok_or_else(|| SettlementError::Quote("quote has not failed".into()))?
            .checked_add(REFUND_DUE_SECS)
            .ok_or(SettlementError::Overflow)
    }
}

pub fn validate_refund_destination(
    destination: &RefundDestination,
    legs: &[PaymentLeg],
) -> Result<(), SettlementError> {
    if destination.endpoint.trim().is_empty()
        || legs.iter().any(|leg| {
            leg.amount_msat < destination.min_sendable_msat
                || leg.amount_msat > destination.max_sendable_msat
        })
    {
        return Err(SettlementError::RefundDestination);
    }
    Ok(())
}

pub fn validate_leg_set(gross_msat: u64, legs: &[PaymentLeg]) -> Result<(), SettlementError> {
    let mut ids = BTreeSet::new();
    let mut sum = 0_u64;
    let mut previous: Option<&PaymentLeg> = None;
    for leg in legs {
        if leg.amount_msat == 0 || !ids.insert(&leg.leg_id) {
            return Err(SettlementError::Quote("zero or duplicate leg".into()));
        }
        if previous.is_some_and(|prior| {
            (&prior.amount_msat, &prior.role, &prior.recipient_pubkey)
                > (&leg.amount_msat, &leg.role, &leg.recipient_pubkey)
        }) {
            return Err(SettlementError::Quote(
                "legs are not canonically ordered".into(),
            ));
        }
        previous = Some(leg);
        sum = sum
            .checked_add(leg.amount_msat)
            .ok_or(SettlementError::Overflow)?;
    }
    if sum != gross_msat {
        return Err(SettlementError::Quote("leg sum differs from gross".into()));
    }
    Ok(())
}

pub fn aggregate_commitment(
    gross_msat: u64,
    legs: &[AggregateProofLeg],
) -> Result<String, SettlementError> {
    let mut ids = BTreeSet::new();
    let mut hashes = BTreeSet::new();
    let mut sum = 0_u64;
    for leg in legs {
        if leg.amount_msat == 0
            || leg.payment_hash.len() != 64
            || leg.proof_reference.is_empty()
            || !ids.insert(&leg.leg_id)
            || !hashes.insert(&leg.payment_hash)
        {
            return Err(SettlementError::Aggregate(
                "invalid, duplicate, or unproved leg".into(),
            ));
        }
        sum = sum
            .checked_add(leg.amount_msat)
            .ok_or(SettlementError::Overflow)?;
    }
    if sum != gross_msat {
        return Err(SettlementError::Aggregate(
            "leg sum differs from gross".into(),
        ));
    }
    canonical_commitment(&(SETTLEMENT_VERSION, gross_msat, legs))
}

fn canonical_commitment<T: Serialize>(value: &T) -> Result<String, SettlementError> {
    let bytes = serde_json::to_vec(value).map_err(|_| SettlementError::Serialization)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}
