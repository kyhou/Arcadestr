//! Shareable links to a game's store page.
//!
//! A game is the addressable `kind:30402` listing, so its stable, client
//! interoperable identifier is a NIP-19 `naddr`. Links take three shapes:
//!
//! - `https://arcadestr.com/game/<naddr>` — what people share; the site page
//!   offers an "Open in Arcadestr" button.
//! - `arcadestr://game/<naddr>` — the OS deep link that opens the desktop app.
//! - `nostr:<naddr>` or a bare `<naddr>` — interoperable with other clients.
//!
//! Links come from untrusted sources (chat, clipboard, the OS), so parsing is
//! strict about kind, host, path and identifier, and relay hints are reduced to
//! a short list of public `wss://` URLs.

use nostr::nips::nip01::Coordinate;
use nostr::nips::nip19::{FromBech32, Nip19Coordinate, ToBech32};
use nostr::{Kind, PublicKey, RelayUrl};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Public site serving `/game/<naddr>` landing pages.
pub const SHARE_SITE_ORIGIN: &str = "https://arcadestr.com";
/// Hosts accepted for incoming web links.
const SHARE_SITE_HOSTS: [&str; 2] = ["arcadestr.com", "www.arcadestr.com"];
/// Custom URL scheme registered by the desktop app.
pub const APP_URL_SCHEME: &str = "arcadestr";
/// Path segment (web) and host (app scheme) naming a game page.
const GAME_SEGMENT: &str = "game";
const LISTING_KIND: u16 = 30402;

/// Relay hints written into a shared link.
pub const MAX_ENCODED_RELAY_HINTS: usize = 2;
/// Relay hints honoured from an incoming link.
pub const MAX_PARSED_RELAY_HINTS: usize = 3;
/// Longest input considered; real links are a few hundred bytes.
const MAX_LINK_LEN: usize = 2048;
/// Longest accepted `d` tag.
const MAX_IDENTIFIER_LEN: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ShareLinkError {
    #[error("link is empty")]
    Empty,
    #[error("link is too long")]
    TooLong,
    #[error("not an Arcadestr game link")]
    NotAGameLink,
    #[error("invalid game address: {0}")]
    InvalidAddress(String),
    #[error("link does not point to a game listing")]
    WrongKind,
    #[error("game identifier is missing or malformed")]
    InvalidIdentifier,
}

/// A validated pointer to a game listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListingPointer {
    /// Publisher public key, lowercase hex.
    pub publisher_pubkey: String,
    /// The same key as a bech32 `npub`, which app listings are keyed by.
    pub publisher_npub: String,
    /// Listing `d` tag.
    pub identifier: String,
    /// Public `wss://` relay hints, at most [`MAX_PARSED_RELAY_HINTS`].
    pub relay_hints: Vec<String>,
}

impl ListingPointer {
    /// `30402:<pubkey hex>:<d>` coordinate.
    pub fn coordinate(&self) -> String {
        format!(
            "{LISTING_KIND}:{}:{}",
            self.publisher_pubkey, self.identifier
        )
    }
}

/// Every form of a link to one game.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareLink {
    pub naddr: String,
    /// `https://arcadestr.com/game/<naddr>`
    pub web_url: String,
    /// `arcadestr://game/<naddr>`
    pub app_url: String,
    /// `nostr:<naddr>`
    pub nostr_uri: String,
}

/// Builds the share link for a listing.
///
/// `publisher` accepts an `npub` or hex key. Unsafe relay hints are dropped and
/// at most [`MAX_ENCODED_RELAY_HINTS`] are kept, in the given order.
pub fn encode_listing_share<I, S>(
    publisher: &str,
    identifier: &str,
    relay_hints: I,
) -> Result<ShareLink, ShareLinkError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let public_key = PublicKey::parse(publisher.trim())
        .map_err(|error| ShareLinkError::InvalidAddress(error.to_string()))?;
    if !is_valid_identifier(identifier) {
        return Err(ShareLinkError::InvalidIdentifier);
    }
    let relays = safe_relay_hints(
        relay_hints
            .into_iter()
            .filter_map(|hint| RelayUrl::parse(hint.as_ref().trim()).ok()),
        MAX_ENCODED_RELAY_HINTS,
    );
    let coordinate = Coordinate::new(Kind::Custom(LISTING_KIND), public_key).identifier(identifier);
    let naddr = Nip19Coordinate::new(coordinate, relays)
        .to_bech32()
        .map_err(|error| ShareLinkError::InvalidAddress(error.to_string()))?;
    Ok(ShareLink {
        web_url: format!("{SHARE_SITE_ORIGIN}/{GAME_SEGMENT}/{naddr}"),
        app_url: format!("{APP_URL_SCHEME}://{GAME_SEGMENT}/{naddr}"),
        nostr_uri: format!("nostr:{naddr}"),
        naddr,
    })
}

/// Parses any supported link form into a validated listing pointer.
pub fn parse_listing_link(input: &str) -> Result<ListingPointer, ShareLinkError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(ShareLinkError::Empty);
    }
    if input.len() > MAX_LINK_LEN {
        return Err(ShareLinkError::TooLong);
    }
    decode_naddr(extract_naddr(input)?)
}

/// Whether the input looks like a game link, without validating it. Lets
/// search tell "this was meant as a link" (show a link error) from a query.
pub fn looks_like_listing_link(input: &str) -> bool {
    let input = input.trim();
    let lower = input.to_ascii_lowercase();
    lower.starts_with("naddr1")
        || lower.starts_with("nostr:naddr1")
        || lower.starts_with(&format!("{APP_URL_SCHEME}://"))
        || SHARE_SITE_HOSTS.iter().any(|host| {
            lower.starts_with(&format!("https://{host}/{GAME_SEGMENT}/"))
                || lower.starts_with(&format!("http://{host}/{GAME_SEGMENT}/"))
        })
}

fn extract_naddr(input: &str) -> Result<&str, ShareLinkError> {
    if let Some(rest) = strip_prefix_ignore_case(input, "nostr:") {
        return Ok(rest);
    }
    if !input.contains(':') {
        return Ok(input);
    }
    let url = url::Url::parse(input).map_err(|_| ShareLinkError::NotAGameLink)?;
    if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
        return Err(ShareLinkError::NotAGameLink);
    }
    let segments = path_segments(&url)?;
    let naddr = match url.scheme() {
        "https" => {
            let host = url.host_str().ok_or(ShareLinkError::NotAGameLink)?;
            if !SHARE_SITE_HOSTS.contains(&host) {
                return Err(ShareLinkError::NotAGameLink);
            }
            match segments.as_slice() {
                [GAME_SEGMENT, naddr] => *naddr,
                _ => return Err(ShareLinkError::NotAGameLink),
            }
        }
        APP_URL_SCHEME => {
            if url.host_str() != Some(GAME_SEGMENT) || url.query().is_some() {
                return Err(ShareLinkError::NotAGameLink);
            }
            match segments.as_slice() {
                [naddr] => *naddr,
                _ => return Err(ShareLinkError::NotAGameLink),
            }
        }
        _ => return Err(ShareLinkError::NotAGameLink),
    };
    // Borrow from the input, not the parsed URL.
    input
        .find(naddr)
        .map(|start| &input[start..start + naddr.len()])
        .ok_or(ShareLinkError::NotAGameLink)
}

/// Non-empty path segments; a single trailing slash is tolerated.
fn path_segments(url: &url::Url) -> Result<Vec<&str>, ShareLinkError> {
    let mut segments: Vec<&str> = url
        .path_segments()
        .map(Iterator::collect)
        .unwrap_or_default();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    if segments.iter().any(|segment| segment.is_empty()) {
        return Err(ShareLinkError::NotAGameLink);
    }
    Ok(segments)
}

fn strip_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &input[prefix.len()..])
}

fn decode_naddr(naddr: &str) -> Result<ListingPointer, ShareLinkError> {
    let lower = naddr.to_ascii_lowercase();
    if !lower.starts_with("naddr1") {
        return Err(ShareLinkError::NotAGameLink);
    }
    let decoded = Nip19Coordinate::from_bech32(naddr)
        .map_err(|error| ShareLinkError::InvalidAddress(error.to_string()))?;
    if decoded.coordinate.kind != Kind::Custom(LISTING_KIND) {
        return Err(ShareLinkError::WrongKind);
    }
    if !is_valid_identifier(&decoded.coordinate.identifier) {
        return Err(ShareLinkError::InvalidIdentifier);
    }
    let publisher_npub = decoded
        .coordinate
        .public_key
        .to_bech32()
        .map_err(|error| ShareLinkError::InvalidAddress(error.to_string()))?;
    Ok(ListingPointer {
        publisher_pubkey: decoded.coordinate.public_key.to_hex(),
        publisher_npub,
        identifier: decoded.coordinate.identifier.clone(),
        relay_hints: safe_relay_hints(decoded.relays.iter().cloned(), MAX_PARSED_RELAY_HINTS)
            .into_iter()
            .map(|relay| relay.to_string())
            .collect(),
    })
}

fn is_valid_identifier(identifier: &str) -> bool {
    !identifier.is_empty()
        && identifier.len() <= MAX_IDENTIFIER_LEN
        && !identifier
            .chars()
            .any(|character| character.is_control() || character == char::REPLACEMENT_CHARACTER)
}

/// Public `wss://` relays only, de-duplicated, capped at `limit`.
fn safe_relay_hints(relays: impl Iterator<Item = RelayUrl>, limit: usize) -> Vec<RelayUrl> {
    let mut safe: Vec<RelayUrl> = Vec::new();
    for relay in relays {
        if safe.len() >= limit {
            break;
        }
        if is_public_wss(&relay) && !safe.contains(&relay) {
            safe.push(relay);
        }
    }
    safe
}

fn is_public_wss(relay: &RelayUrl) -> bool {
    let Ok(url) = url::Url::parse(relay.as_str()) else {
        return false;
    };
    if url.scheme() != "wss" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.host() {
        Some(url::Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain.contains('.')
                && domain != "localhost"
                && !domain.ends_with(".localhost")
                && !domain.ends_with(".local")
                && !domain.ends_with(".internal")
        }
        Some(url::Host::Ipv4(ip)) => {
            !(ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast())
        }
        // IPv6 literals are never needed for a public relay hint.
        Some(url::Host::Ipv6(_)) | None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    fn keys() -> Keys {
        Keys::parse("0000000000000000000000000000000000000000000000000000000000000003")
            .expect("test key")
    }

    fn naddr(kind: u16, identifier: &str, relays: &[&str]) -> String {
        let coordinate =
            Coordinate::new(Kind::Custom(kind), keys().public_key()).identifier(identifier);
        let relays = relays
            .iter()
            .map(|relay| RelayUrl::parse(relay).expect("relay"));
        Nip19Coordinate::new(coordinate, relays)
            .to_bech32()
            .expect("naddr")
    }

    #[test]
    fn share_link_round_trips_through_every_form() {
        let npub = keys().public_key().to_bech32().expect("npub");
        let link = encode_listing_share(
            &npub,
            "my-game",
            [
                "wss://relay.example.com",
                "wss://two.example.com",
                "wss://three.example.com",
            ],
        )
        .expect("encode");

        assert!(link
            .web_url
            .starts_with("https://arcadestr.com/game/naddr1"));
        assert!(link.app_url.starts_with("arcadestr://game/naddr1"));
        assert_eq!(link.nostr_uri, format!("nostr:{}", link.naddr));

        for input in [
            link.web_url.clone(),
            format!("{}/", link.web_url),
            format!("{}?utm_source=chat#top", link.web_url),
            link.web_url.replace("https://", "https://www."),
            link.app_url.clone(),
            format!("{}/", link.app_url),
            link.nostr_uri.clone(),
            link.naddr.clone(),
            link.naddr.to_ascii_uppercase(),
            format!("  {}\n", link.naddr),
        ] {
            let pointer = parse_listing_link(&input).unwrap_or_else(|error| {
                panic!("{input} should parse: {error}");
            });
            assert_eq!(pointer.publisher_pubkey, keys().public_key().to_hex());
            assert_eq!(pointer.publisher_npub, npub);
            assert_eq!(pointer.identifier, "my-game");
            assert_eq!(
                pointer.relay_hints,
                ["wss://relay.example.com", "wss://two.example.com"],
                "encoding keeps at most two hints"
            );
            assert_eq!(
                pointer.coordinate(),
                format!("30402:{}:my-game", keys().public_key().to_hex())
            );
        }
    }

    #[test]
    fn encoding_drops_unsafe_relay_hints() {
        let link = encode_listing_share(
            &keys().public_key().to_hex(),
            "game",
            [
                "ws://relay.example.com",
                "wss://127.0.0.1",
                "wss://localhost",
                "not a url",
                "wss://relay.example.com",
            ],
        )
        .expect("encode");
        let pointer = parse_listing_link(&link.naddr).expect("parse");
        assert_eq!(pointer.relay_hints, ["wss://relay.example.com"]);
    }

    #[test]
    fn encoding_rejects_bad_publisher_or_identifier() {
        assert!(matches!(
            encode_listing_share("npub1nope", "game", Vec::<String>::new()),
            Err(ShareLinkError::InvalidAddress(_))
        ));
        let hex = keys().public_key().to_hex();
        for identifier in ["", "line\nbreak", &"x".repeat(MAX_IDENTIFIER_LEN + 1)] {
            assert_eq!(
                encode_listing_share(&hex, identifier, Vec::<String>::new()),
                Err(ShareLinkError::InvalidIdentifier)
            );
        }
    }

    #[test]
    fn parsing_rejects_other_kinds_and_nip19_types() {
        assert_eq!(
            parse_listing_link(&naddr(30023, "post", &[])),
            Err(ShareLinkError::WrongKind)
        );
        let npub = keys().public_key().to_bech32().expect("npub");
        assert_eq!(parse_listing_link(&npub), Err(ShareLinkError::NotAGameLink));
        let nevent = nostr::nips::nip19::Nip19Event::new(nostr::EventId::all_zeros())
            .to_bech32()
            .expect("nevent");
        assert_eq!(
            parse_listing_link(&format!("nostr:{nevent}")),
            Err(ShareLinkError::NotAGameLink)
        );
    }

    #[test]
    fn parsing_rejects_corrupted_addresses() {
        let valid = naddr(30402, "game", &[]);
        let mut corrupted = valid.clone();
        let last = corrupted.pop().expect("char");
        corrupted.push(if last == 'q' { 'p' } else { 'q' });
        assert!(matches!(
            parse_listing_link(&corrupted),
            Err(ShareLinkError::InvalidAddress(_))
        ));
        assert!(matches!(
            parse_listing_link("naddr1"),
            Err(ShareLinkError::InvalidAddress(_))
        ));
        assert_eq!(
            parse_listing_link(&naddr(30402, "", &[])),
            Err(ShareLinkError::InvalidIdentifier)
        );
    }

    #[test]
    fn parsing_rejects_foreign_hosts_paths_and_schemes() {
        let valid = naddr(30402, "game", &[]);
        for input in [
            format!("https://arcadestr.com.evil.example/game/{valid}"),
            format!("https://evil.example/game/{valid}"),
            format!("https://evilarcadestr.com/game/{valid}"),
            format!("https://user@arcadestr.com/game/{valid}"),
            format!("https://arcadestr.com:8443/game/{valid}"),
            format!("https://arcadestr.com/games/{valid}"),
            format!("https://arcadestr.com/game/{valid}/extra"),
            format!("https://arcadestr.com/game//{valid}"),
            format!("https://arcadestr.com/{valid}"),
            format!("ftp://arcadestr.com/game/{valid}"),
            format!("javascript:{valid}"),
            format!("arcadestr://store/{valid}"),
            format!("arcadestr://game/{valid}/extra"),
            format!("arcadestr://game/{valid}?then=pay"),
            format!("arcadestr://game/"),
        ] {
            assert!(
                parse_listing_link(&input).is_err(),
                "{input} must be rejected"
            );
        }
    }

    #[test]
    fn parsing_caps_and_filters_incoming_relay_hints() {
        let input = naddr(
            30402,
            "game",
            &[
                "ws://plain.example.com",
                "wss://10.0.0.1",
                "wss://[::1]",
                "wss://printer.local",
                "wss://a.example.com",
                "wss://a.example.com",
                "wss://b.example.com",
                "wss://c.example.com",
                "wss://d.example.com",
            ],
        );
        let pointer = parse_listing_link(&input).expect("parse");
        assert_eq!(
            pointer.relay_hints,
            [
                "wss://a.example.com",
                "wss://b.example.com",
                "wss://c.example.com"
            ]
        );
    }

    #[test]
    fn parsing_rejects_empty_and_oversized_input() {
        assert_eq!(parse_listing_link("   "), Err(ShareLinkError::Empty));
        assert_eq!(
            parse_listing_link(&format!("naddr1{}", "q".repeat(MAX_LINK_LEN))),
            Err(ShareLinkError::TooLong)
        );
    }

    #[test]
    fn link_detection_separates_links_from_search_terms() {
        assert!(looks_like_listing_link("naddr1abc"));
        assert!(looks_like_listing_link("nostr:naddr1abc"));
        assert!(looks_like_listing_link("arcadestr://game/x"));
        assert!(looks_like_listing_link("https://arcadestr.com/game/x"));
        assert!(!looks_like_listing_link("space game"));
        assert!(!looks_like_listing_link("naddress"));
        assert!(!looks_like_listing_link("https://example.com/game/x"));
    }
}
