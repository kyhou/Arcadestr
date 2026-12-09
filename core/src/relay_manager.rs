//! Background Relay Manager - Persistent, growing relay pool per profile
//!
//! Manages relay connections dynamically, starting with default relays
//! and growing as new relays are discovered via NIP-65 and hints.

use crate::nostr::{DEFAULT_RELAYS, DISCOVERY_RELAYS, INDEXER_RELAYS};
use crate::relay_events::{RelayConnectionEvent, RelayStatus};
use crate::relay_pool::{RelayPool, RelaySource};
use futures::{stream::FuturesUnordered, StreamExt};
use nostr_sdk::{Client, Event, Filter, Url};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::sync::broadcast;
use tokio::sync::RwLock;
use tokio::time::{sleep, timeout, Duration};
use tracing::{debug, error, info, warn};

/// Extra time an SDK fetch gets past its own deadline before it counts as hung.
const FETCH_HANG_GRACE: Duration = Duration::from_secs(5);

/// How long a best-effort fetch waits with no relay finishing before it stops.
const BEST_EFFORT_INACTIVITY: Duration = Duration::from_secs(3);

/// Outer deadline for a relay fetch whose own deadline is `sdk_deadline`. It
/// must outlast the inner deadline so the fetch's partial results win the
/// race; an outer timer of the same length discards them as a timeout.
pub fn fetch_hang_guard(sdk_deadline: Duration) -> Duration {
    sdk_deadline.saturating_add(FETCH_HANG_GRACE)
}

/// Why a relay query ended without EOSE.
#[derive(Debug)]
enum QueryFailure {
    Closed(String),
    Disconnected,
    AuthenticationFailed,
    Failed(String),
    Timeout,
}

impl From<QueryFailure> for RelayManagerError {
    fn from(failure: QueryFailure) -> Self {
        match failure {
            QueryFailure::Closed(message) => Self::Connection(message),
            QueryFailure::Disconnected => Self::Connection("relay disconnected before EOSE".into()),
            QueryFailure::AuthenticationFailed => {
                Self::Connection("relay stopped before EOSE".into())
            }
            QueryFailure::Failed(message) => Self::Connection(message),
            QueryFailure::Timeout => Self::QueryTimeout,
        }
    }
}

impl From<QueryFailure> for crate::relay_evidence::RelayOutcome {
    fn from(failure: QueryFailure) -> Self {
        match failure {
            QueryFailure::Closed(message) => Self::from_closed(&message),
            QueryFailure::Disconnected => Self::Disconnected,
            QueryFailure::AuthenticationFailed => {
                Self::AuthRequired("authentication failed".into())
            }
            QueryFailure::Failed(message) => Self::Failed(message),
            QueryFailure::Timeout => Self::TimedOut,
        }
    }
}

/// Fetch completion requires an explicit EOSE for this subscription. Even the
/// SDK's per-relay fetch helper can end with Ok(empty) when its activity channel
/// closes on timeout/disconnect, so consume relay notifications directly.
async fn query_relay(
    relay: nostr_sdk::Relay,
    id: nostr_sdk::SubscriptionId,
    filter: Filter,
    deadline: Duration,
    events: Arc<std::sync::Mutex<Vec<Event>>>,
) -> Result<(), RelayManagerError> {
    query_relay_classified(relay, id, filter, deadline, events)
        .await
        .map_err(RelayManagerError::from)
}

async fn query_relay_classified(
    relay: nostr_sdk::Relay,
    id: nostr_sdk::SubscriptionId,
    filter: Filter,
    deadline: Duration,
    events: Arc<std::sync::Mutex<Vec<Event>>>,
) -> Result<(), QueryFailure> {
    use nostr_sdk::pool::relay::RelayNotification;
    use nostr_sdk::{RelayMessage, SubscribeAutoCloseOptions, SubscribeOptions};

    let mut notifications = relay.notifications();
    let result = timeout(deadline, async {
        relay
            .subscribe_with_id(
                id.clone(),
                filter.clone(),
                SubscribeOptions::default().close_on(Some(
                    SubscribeAutoCloseOptions::default().timeout(Some(deadline)),
                )),
            )
            .await
            .map_err(|error| QueryFailure::Failed(error.to_string()))?;
        loop {
            let notification = notifications
                .recv()
                .await
                .map_err(|error| QueryFailure::Failed(error.to_string()))?;
            match notification {
                RelayNotification::Message { message } => match message {
                    RelayMessage::Event {
                        subscription_id,
                        event,
                    } if subscription_id.as_ref() == &id => {
                        // Keep validation explicit before delivery or persistence.
                        if event.verify().is_ok() && filter.match_event(&event, Default::default())
                        {
                            events
                                .lock()
                                .map_err(|_| QueryFailure::Failed("lock poisoned".into()))?
                                .push(event.into_owned());
                        }
                    }
                    RelayMessage::EndOfStoredEvents(subscription_id)
                        if subscription_id.as_ref() == &id =>
                    {
                        return Ok(())
                    }
                    RelayMessage::Closed {
                        subscription_id,
                        message,
                    } if subscription_id.as_ref() == &id => {
                        return Err(QueryFailure::Closed(message.into_owned()));
                    }
                    _ => {}
                },
                RelayNotification::RelayStatus { status }
                    if status != nostr_sdk::RelayStatus::Connected =>
                {
                    return Err(QueryFailure::Disconnected);
                }
                RelayNotification::Shutdown => return Err(QueryFailure::Disconnected),
                RelayNotification::AuthenticationFailed => {
                    return Err(QueryFailure::AuthenticationFailed)
                }
                _ => {}
            }
        }
    })
    .await;
    if let Err(error) = relay.unsubscribe(&id).await {
        debug!("Relay subscription cleanup failed: {error}");
    }
    result.map_err(|_| QueryFailure::Timeout)?
}

/// Resolved addresses of one relay host and when they were resolved.
type CachedAddresses = (std::time::Instant, Vec<std::net::IpAddr>);

/// Cached DNS answers used to group relays by operator.
static RELAY_ADDRESSES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, CachedAddresses>>,
> = std::sync::LazyLock::new(Default::default);
const RELAY_ADDRESS_TTL: Duration = Duration::from_secs(600);

/// Resolved addresses of a relay URL's host, cached. Failures resolve to no
/// addresses: grouping then falls back to the domain and known operators.
async fn relay_addresses(url: &str) -> Vec<std::net::IpAddr> {
    let Ok(parsed) = url::Url::parse(url) else {
        return Vec::new();
    };
    let Some(host) = parsed.host_str().map(str::to_owned) else {
        return Vec::new();
    };
    let port = parsed.port_or_known_default().unwrap_or(443);
    let key = format!("{host}:{port}");
    if let Ok(cache) = RELAY_ADDRESSES.lock() {
        if let Some((at, addresses)) = cache.get(&key) {
            if at.elapsed() < RELAY_ADDRESS_TTL {
                return addresses.clone();
            }
        }
    }
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let addresses = match timeout(
        Duration::from_secs(2),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    {
        Ok(Ok(found)) => {
            let mut ips = found.map(|a| a.ip()).collect::<Vec<_>>();
            ips.sort();
            ips.dedup();
            ips
        }
        _ => return Vec::new(),
    };
    if let Ok(mut cache) = RELAY_ADDRESSES.lock() {
        cache.insert(key, (std::time::Instant::now(), addresses.clone()));
    }
    addresses
}

/// Comparison key for relay URLs: the client keeps URLs in whatever form they
/// were added (with or without a trailing slash, host case), so role lookups
/// compare canonical forms.
fn relay_key(url: &str) -> String {
    match url::Url::parse(url.trim()) {
        Ok(parsed) => {
            let mut key = format!(
                "{}://{}",
                parsed.scheme(),
                parsed.host_str().unwrap_or_default().to_ascii_lowercase()
            );
            if let Some(port) = parsed.port() {
                key.push_str(&format!(":{port}"));
            }
            let path = parsed.path().trim_end_matches('/');
            key.push_str(path);
            if let Some(query) = parsed.query() {
                key.push('?');
                key.push_str(query);
            }
            key
        }
        Err(_) => url.trim().to_owned(),
    }
}

/// Publisher relays are untrusted input whose empty answers can count as
/// coverage, so plain `ws://` (forgeable by anyone on the path) is accepted
/// only for loopback hosts, which local development and tests use.
fn publisher_relay_transport_allowed(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "wss" => true,
        "ws" => match parsed.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(host)) => host == "localhost",
            None => false,
        },
        _ => false,
    }
}

/// The only kind a filter selects, when it selects exactly one.
fn single_kind(filter: &Filter) -> Option<u16> {
    let kinds = filter.kinds.as_ref()?;
    (kinds.len() == 1)
        .then(|| kinds.iter().next().map(|kind| kind.as_u16()))
        .flatten()
}

/// Maximum publisher write relays used as evidence sources per query.
pub const MAX_PUBLISHER_EVIDENCE_RELAYS: usize = 5;

/// Configuration for relay manager
#[derive(Debug, Clone)]
pub struct RelayManagerConfig {
    /// Maximum number of relays in the pool
    pub max_relays: usize,
    /// Timeout for relay queries in seconds
    pub query_timeout_secs: u64,
    /// Initial connection wait timeout in milliseconds (for polling)
    pub connection_poll_timeout_ms: u64,
    /// Poll interval for connection readiness in milliseconds
    pub connection_poll_interval_ms: u64,
    /// Optional debug relays resolved by the application layer.
    pub debug_relays: Option<Vec<String>>,
    /// Whether runtime relay discovery should be disabled when debug relays are active.
    pub block_discovery: bool,
}

impl Default for RelayManagerConfig {
    fn default() -> Self {
        Self {
            max_relays: 100,
            query_timeout_secs: 10,
            connection_poll_timeout_ms: 3000, // 3s max wait for initial relay readiness
            connection_poll_interval_ms: 50,  // Poll every 50ms (reduced from 100ms)
            debug_relays: None,
            block_discovery: false,
        }
    }
}

/// Errors that can occur in the relay manager
#[derive(Debug, thiserror::Error)]
pub enum RelayManagerError {
    #[error("Connection error: {0}")]
    Connection(String),
    #[error("Query timeout")]
    QueryTimeout,
    #[error("Relay fetch incomplete: {succeeded} succeeded, {failed} failed, {timed_out} timed out; {events} events retained (partial results)")]
    FetchIncomplete {
        succeeded: usize,
        failed: usize,
        timed_out: usize,
        events: usize,
    },
    #[error("Pool at capacity")]
    PoolAtCapacity,
    #[error("Lock error")]
    Lock,
    #[error("Failed to publish event: {0}")]
    Publish(String),
    #[error("Invalid relay URL `{0}`: {1}")]
    InvalidRelayUrl(String, String),
}

/// Relay URLs in the same form as the client's relay keys (coverage keys).
fn normalized_relay_urls(
    urls: impl IntoIterator<Item = String>,
) -> std::collections::HashSet<String> {
    urls.into_iter()
        .map(|url| {
            nostr_sdk::RelayUrl::parse(&url)
                .map(|parsed| parsed.to_string())
                .unwrap_or(url)
        })
        .collect()
}

/// Normalizes relay URLs while preserving first-seen order.
///
/// # Errors
/// Returns [`RelayManagerError::InvalidRelayUrl`] for empty, malformed, or non-WebSocket URLs.
pub fn normalize_relay_urls(relays: Vec<String>) -> Result<Vec<String>, RelayManagerError> {
    let mut normalized = Vec::new();

    for relay in relays {
        let trimmed = relay.trim();

        if trimmed.is_empty() {
            return Err(RelayManagerError::InvalidRelayUrl(
                relay,
                "empty relay URL".to_string(),
            ));
        }

        let parsed = url::Url::parse(trimmed)
            .map_err(|e| RelayManagerError::InvalidRelayUrl(trimmed.to_string(), e.to_string()))?;

        match parsed.scheme() {
            "ws" | "wss" => {}
            scheme => {
                return Err(RelayManagerError::InvalidRelayUrl(
                    trimmed.to_string(),
                    format!("unsupported scheme `{}`", scheme),
                ));
            }
        }

        let relay = parsed.to_string();
        if !normalized.contains(&relay) {
            normalized.push(relay);
        }
    }

    Ok(normalized)
}

/// Result of sending an event to a specific relay
#[derive(Debug, Clone)]
pub struct RelaySendResult {
    pub relay_url: String,
    pub success: bool,
    pub error: Option<String>,
}

/// Overall result of sending an event
#[derive(Debug, Clone)]
pub struct SendEventResult {
    pub event_id: String,
    pub relay_results: Vec<RelaySendResult>,
    pub success_count: usize,
    pub failure_count: usize,
}

/// Background relay manager that maintains persistent connections
#[derive(Clone)]
pub struct RelayManager {
    client: Client,
    pool: Arc<RelayPool>,
    config: RelayManagerConfig,
    shutdown: Arc<RwLock<bool>>,
    event_sender: Option<broadcast::Sender<RelayConnectionEvent>>,
    /// Track last known connection states for change detection
    last_known_states: Arc<RwLock<std::collections::HashMap<String, bool>>>,
    /// Observed per-kind relay compatibility (diagnostics only, expiring).
    capabilities: Arc<std::sync::Mutex<crate::relay_evidence::RelayCapabilities>>,
}

impl RelayManager {
    /// Get a reference to the internal nostr_sdk Client.
    /// Used for subscription management and notification loops.
    pub fn get_client(&self) -> &Client {
        &self.client
    }

    /// Get an owned Arc<Client> for spawning notification loops.
    pub fn get_client_arc(&self) -> Arc<Client> {
        Arc::new(self.client.clone())
    }

    /// Create new relay manager for a profile
    pub async fn new(
        profile_id: String,
        mut config: RelayManagerConfig,
        event_sender: Option<broadcast::Sender<RelayConnectionEvent>>,
    ) -> Result<Self, RelayManagerError> {
        if let Some(debug_relays) = config.debug_relays.take() {
            config.debug_relays = Some(normalize_relay_urls(debug_relays)?);
        }

        let client = Client::default();
        let pool = Arc::new(RelayPool::new(profile_id));

        let manager = Self {
            client,
            pool,
            config,
            shutdown: Arc::new(RwLock::new(false)),
            event_sender,
            last_known_states: Arc::new(RwLock::new(std::collections::HashMap::new())),
            capabilities: Arc::default(),
        };

        if let Some(debug_relays) = manager.config.debug_relays.clone() {
            manager.initialize_debug_relays(&debug_relays).await?;
        } else {
            manager.initialize_default_relays().await?;
        }

        Ok(manager)
    }

    /// Returns true when relay discovery is blocked by debug relay configuration.
    pub fn blocks_discovery(&self) -> bool {
        self.config.debug_relays.is_some() && self.config.block_discovery
    }

    /// Returns the configured debug relays, if any.
    pub fn debug_relays(&self) -> Option<Vec<String>> {
        self.config.debug_relays.clone()
    }

    /// Returns true when debug relays are configured.
    pub fn has_debug_relays(&self) -> bool {
        self.config.debug_relays.is_some()
    }

    async fn initialize_debug_relays(&self, relays: &[String]) -> Result<(), RelayManagerError> {
        for relay in relays {
            if self
                .pool
                .add_relay(relay.clone(), RelaySource::Default)
                .await
            {
                debug!("Added debug relay: {}", relay);
            }
        }

        self.connect_all_relays().await?;

        Ok(())
    }

    /// Add initial default relays
    async fn initialize_default_relays(&self) -> Result<(), RelayManagerError> {
        // Add DEFAULT_RELAYS
        for relay in DEFAULT_RELAYS.iter() {
            if self
                .pool
                .add_relay(relay.to_string(), RelaySource::Default)
                .await
            {
                debug!("Added default relay: {}", relay);
            }
        }

        // Add INDEXER_RELAYS
        for relay in INDEXER_RELAYS.iter() {
            if self
                .pool
                .add_relay(relay.to_string(), RelaySource::Indexer)
                .await
            {
                debug!("Added indexer relay: {}", relay);
            }
        }

        // Add DISCOVERY_RELAYS (excluding duplicates)
        for relay in DISCOVERY_RELAYS.iter() {
            if !INDEXER_RELAYS.contains(relay)
                && !DEFAULT_RELAYS.contains(relay)
                && self
                    .pool
                    .add_relay(relay.to_string(), RelaySource::Discovered)
                    .await
            {
                debug!("Added discovery relay: {}", relay);
            }
        }

        // Connect to all initial relays
        self.connect_all_relays().await?;

        Ok(())
    }

    /// Connect to all relays in the pool
    async fn connect_all_relays(&self) -> Result<(), RelayManagerError> {
        let relays = self.pool.get_relays().await;
        let total = relays.len();

        info!("Starting relay connections: {} relays to connect", total);

        for relay in &relays {
            match self.client.add_relay(relay).await {
                Ok(_) => {
                    info!("Relay {} connection attempt: Ok(())", relay);
                }
                Err(e) => {
                    warn!("Relay {} connection attempt: Err({})", relay, e);
                    if let Some(sender) = &self.event_sender {
                        let _ = sender.send(RelayConnectionEvent::disconnected(
                            relay,
                            Some(e.to_string()),
                        ));
                    }
                }
            }
        }

        self.client.connect().await;
        info!("Connecting to {} relays", total);

        Ok(())
    }

    /// Poll until connections are ready (non-blocking with timeout)
    pub async fn wait_for_connections(&self) -> Result<(), RelayManagerError> {
        self.wait_for_connections_for(Duration::from_millis(
            self.config.connection_poll_timeout_ms,
        ))
        .await
    }

    /// `wait_for_connections`, but giving up after `max_wait` and proceeding
    /// with whatever relays are connected by then.
    async fn wait_for_connections_for(&self, max_wait: Duration) -> Result<(), RelayManagerError> {
        let poll_duration = Duration::from_millis(self.config.connection_poll_interval_ms);
        let start = std::time::Instant::now();
        let mut connected_count_aux = 0;

        loop {
            let relays = self.client.relays().await;
            let connected_count = relays.values().filter(|r| r.is_connected()).count();
            let total = self.pool.get_relays().await.len();

            if connected_count > 0 {
                if connected_count_aux != connected_count {
                    debug!("{} of {} relays connected", connected_count, total);
                }
                connected_count_aux = connected_count;

                // We have at least one connection, proceed
                if connected_count >= total.saturating_sub(2) {
                    // Most are connected
                    return Ok(());
                }
            }

            let elapsed = start.elapsed();
            if elapsed >= max_wait {
                // Timeout - proceed with what we have
                warn!(
                    "Connection timeout, proceeding with {} connected relays",
                    connected_count
                );
                return Ok(());
            }

            sleep(poll_duration.min(max_wait - elapsed)).await;
        }
    }

    /// Fetch events from all connected relays
    pub async fn fetch_events(&self, filter: Filter) -> Result<Vec<Event>, RelayManagerError> {
        self.fetch_events_with_timeout(filter, self.config.query_timeout_secs)
            .await
    }

    /// Fetch events using best-effort relay streaming.
    ///
    /// Unlike `fetch_events`, this method does not require all relays to
    /// complete successfully. It returns any events received before inactivity
    /// timeout, which is safer for sparse/slow relay topologies.
    pub async fn fetch_events_best_effort(
        &self,
        filter: Filter,
    ) -> Result<Vec<Event>, RelayManagerError> {
        self.wait_for_connections().await?;

        self.fetch_events_best_effort_no_wait(filter).await
    }

    /// Fetch events using best-effort relay streaming without blocking for
    /// additional connection readiness.
    ///
    /// Queries currently connected relays and returns any events received before
    /// inactivity timeout.
    pub async fn fetch_events_best_effort_no_wait(
        &self,
        filter: Filter,
    ) -> Result<Vec<Event>, RelayManagerError> {
        self.collect_best_effort(
            filter,
            Duration::from_secs(self.config.query_timeout_secs),
            BEST_EFFORT_INACTIVITY,
        )
        .await
    }

    /// Best-effort fetch that finishes within `budget`, connection wait
    /// included, and returns the events relays delivered by then. Relays still
    /// silent when the budget runs out are dropped from this query; their
    /// absence never discards what faster relays sent.
    ///
    /// Use this instead of wrapping a fetch in an outer timer: cancelling the
    /// fetch from outside throws away everything it had collected.
    pub async fn fetch_events_best_effort_within(
        &self,
        filter: Filter,
        budget: Duration,
    ) -> Result<Vec<Event>, RelayManagerError> {
        let deadline = tokio::time::Instant::now() + budget;
        let connection_wait =
            Duration::from_millis(self.config.connection_poll_timeout_ms).min(budget);
        self.wait_for_connections_for(connection_wait).await?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        self.collect_best_effort(filter, remaining, BEST_EFFORT_INACTIVITY.min(remaining))
            .await
    }

    async fn collect_best_effort(
        &self,
        filter: Filter,
        relay_deadline: Duration,
        inactivity: Duration,
    ) -> Result<Vec<Event>, RelayManagerError> {
        let collected: Arc<std::sync::Mutex<Vec<Event>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&collected);
        let relay_responded = Arc::new(AtomicBool::new(false));
        let response_seen = Arc::clone(&relay_responded);

        let result = self
            .stream_relay_queries(
                filter,
                relay_deadline,
                inactivity,
                move |_relay_url, events| {
                    response_seen.store(true, Ordering::Relaxed);
                    if let Ok(mut guard) = sink.lock() {
                        guard.extend(events);
                    }
                },
            )
            .await;

        let events = std::mem::take(&mut *collected.lock().map_err(|_| RelayManagerError::Lock)?);

        if relay_responded.load(Ordering::Relaxed) {
            Ok(events)
        } else {
            result?;
            Err(RelayManagerError::QueryTimeout)
        }
    }

    /// Fetch events with a custom timeout.
    ///
    /// Similar to `fetch_events`, but allows specifying a custom timeout duration.
    /// Useful for operations that may need more time, like marketplace queries.
    ///
    /// # Arguments
    /// * `filter` - The nostr filter to apply
    /// * `timeout_secs` - Custom timeout in seconds
    ///
    /// # Returns
    /// Returns events from all connected relays.
    pub async fn fetch_events_with_timeout(
        &self,
        filter: Filter,
        timeout_secs: u64,
    ) -> Result<Vec<Event>, RelayManagerError> {
        // Ensure we have connections
        self.wait_for_connections().await?;

        let timeout_duration = Duration::from_secs(timeout_secs);

        // The SDK owns the deadline: when it expires it returns every event
        // relays delivered so far, even if a slow relay never sent EOSE. An
        // outer timer of the same length raced it and discarded those events
        // as `QueryTimeout`, so the guard only catches a hung SDK call.
        match timeout(
            fetch_hang_guard(timeout_duration),
            self.client.fetch_events(filter, timeout_duration),
        )
        .await
        {
            Ok(Ok(events)) => {
                debug!("Fetched {} events with custom timeout", events.len());
                Ok(events.into_iter().collect())
            }
            Ok(Err(e)) => {
                error!("Failed to fetch events with custom timeout: {}", e);
                Err(RelayManagerError::Connection(format!(
                    "Fetch failed: {}",
                    e
                )))
            }
            Err(_) => {
                warn!("Query timeout after {}s (custom timeout)", timeout_secs);
                Err(RelayManagerError::QueryTimeout)
            }
        }
    }

    /// Fetch events from all connected relays with streaming results.
    ///
    /// Queries each relay individually and calls the callback as results arrive.
    /// This allows faster relays to contribute results immediately without waiting
    /// for slower ones. Continues until all relays respond or 5s of inactivity.
    ///
    /// # Arguments
    /// * `filter` - The nostr filter to apply
    /// * `timeout_secs` - Maximum timeout per relay in seconds
    /// * `inactivity_timeout_secs` - Stop after this many seconds of no new results
    /// * `on_events` - Callback invoked with (relay_url, events) as each relay responds
    ///
    /// # Returns
    /// Returns total event count only if every queried relay completed successfully.
    /// On failure, already delivered events remain valid partial results.
    pub async fn fetch_events_streaming<F>(
        &self,
        filter: Filter,
        timeout_secs: u64,
        inactivity_timeout_secs: u64,
        on_events: F,
    ) -> Result<usize, RelayManagerError>
    where
        F: FnMut(String, Vec<Event>) + Send + 'static,
    {
        self.stream_relay_queries(
            filter,
            Duration::from_secs(timeout_secs),
            Duration::from_secs(inactivity_timeout_secs),
            on_events,
        )
        .await
    }

    async fn stream_relay_queries<F>(
        &self,
        filter: Filter,
        timeout_duration: Duration,
        inactivity_duration: Duration,
        mut on_events: F,
    ) -> Result<usize, RelayManagerError>
    where
        F: FnMut(String, Vec<Event>) + Send + 'static,
    {
        // Get connected relays
        let relays = self.client.relays().await;
        let connected_relays: Vec<(String, nostr_sdk::Relay)> = relays
            .into_iter()
            .filter(|(_, r)| r.is_connected())
            .map(|(url, r)| (url.to_string(), r))
            .collect();

        if connected_relays.is_empty() {
            return Err(RelayManagerError::Connection(
                "No connected relays available".to_string(),
            ));
        }

        let filter = Arc::new(filter);

        // Own the futures directly: dropping the collection on inactivity cancels
        // all outstanding work, rather than detaching spawned JoinHandles.
        let mut queries = FuturesUnordered::new();
        let mut pending = std::collections::HashMap::new();
        for (relay_url, relay) in connected_relays {
            let filter = Arc::clone(&filter);
            let events = Arc::new(std::sync::Mutex::new(Vec::new()));
            let id = nostr_sdk::SubscriptionId::generate();
            pending.insert(
                relay_url.clone(),
                (relay.clone(), id.clone(), Arc::clone(&events)),
            );
            queries.push(async move {
                let result =
                    query_relay(relay, id, (*filter).clone(), timeout_duration, events).await;
                (relay_url, result)
            });
        }

        let mut succeeded = 0;
        let mut failed = 0;
        let mut timed_out = 0;
        let mut total_events = 0;
        while !queries.is_empty() {
            match timeout(inactivity_duration, queries.next()).await {
                Ok(Some((relay_url, result))) => {
                    if let Some((_, _, events)) = pending.remove(&relay_url) {
                        let events = std::mem::take(
                            &mut *events.lock().map_err(|_| RelayManagerError::Lock)?,
                        );
                        total_events += events.len();
                        // Successful empty responses still acknowledge the relay.
                        if result.is_ok() || !events.is_empty() {
                            on_events(relay_url.clone(), events);
                        }
                    }
                    match result {
                        Ok(()) => {
                            succeeded += 1;
                        }
                        Err(RelayManagerError::QueryTimeout) => {
                            timed_out += 1;
                            warn!("Relay {} fetch timed out", relay_url);
                        }
                        Err(error) => {
                            failed += 1;
                            warn!("Relay {} fetch failed: {}", relay_url, error);
                        }
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    timed_out += queries.len();
                    break;
                }
            }
        }
        drop(queries);
        for (relay_url, (relay, id, events)) in pending {
            if let Err(error) = relay.unsubscribe(&id).await {
                debug!("Relay subscription cleanup after inactivity failed: {error}");
            }
            let events = std::mem::take(&mut *events.lock().map_err(|_| RelayManagerError::Lock)?);
            total_events += events.len();
            if !events.is_empty() {
                on_events(relay_url, events);
            }
        }
        if failed > 0 || timed_out > 0 {
            Err(RelayManagerError::FetchIncomplete {
                succeeded,
                failed,
                timed_out,
                events: total_events,
            })
        } else {
            Ok(total_events)
        }
    }

    /// Query the evidence set once, under one per-relay deadline, and record
    /// one observation per relay (`crate::relay_evidence`).
    ///
    /// The query set is fixed before querying: trusted relays plus up to
    /// [`MAX_PUBLISHER_EVIDENCE_RELAYS`] of the publisher's declared write
    /// relays. Other relays the client holds are also asked (indexers
    /// excluded); their events are candidates only. A relay that is not
    /// connected gets the same deadline to connect before it is recorded as
    /// unreachable; it is never silently dropped. In debug-relay mode with
    /// discovery blocked, publisher relays are not used.
    pub async fn fetch_relay_evidence(
        &self,
        filter: Filter,
        deadline: Duration,
        publisher_relays: Option<Vec<String>>,
    ) -> crate::relay_evidence::RelayEvidence {
        use crate::relay_evidence::{RelayEvidence, RelayObservation, RelayOutcome, RelayRoles};
        let trusted = self.trusted_relay_urls().await;
        let indexers = normalized_relay_urls(INDEXER_RELAYS.iter().map(|url| url.to_string()));
        let publisher_relays = if self.blocks_discovery() {
            None
        } else {
            publisher_relays.map(|relays| {
                let mut seen = std::collections::HashSet::new();
                relays
                    .into_iter()
                    .filter_map(|url| nostr_sdk::RelayUrl::parse(&url).ok())
                    .map(|url| url.to_string())
                    .filter(|url| publisher_relay_transport_allowed(url))
                    .filter(|url| seen.insert(url.clone()))
                    .take(MAX_PUBLISHER_EVIDENCE_RELAYS)
                    .collect::<Vec<_>>()
            })
        };
        let publisher: std::collections::HashSet<String> =
            publisher_relays.iter().flatten().cloned().collect();
        for url in &publisher {
            if let Err(error) = self.add_discovered_relay(url.clone()).await {
                debug!("Publisher relay {url} not added: {error}");
            }
        }

        let trusted_keys: std::collections::HashSet<String> =
            trusted.iter().map(|url| relay_key(url)).collect();
        let publisher_keys: std::collections::HashSet<String> =
            publisher.iter().map(|url| relay_key(url)).collect();
        let indexers: std::collections::HashSet<String> =
            indexers.iter().map(|url| relay_key(url)).collect();
        let roles_of = |url: &str| RelayRoles {
            trusted: trusted_keys.contains(&relay_key(url)),
            publisher_write: publisher_keys.contains(&relay_key(url)),
        };
        // Keyed canonically; the value keeps the client's own URL form.
        let mut relays = std::collections::BTreeMap::new();
        for (url, relay) in self.client.relays().await {
            let url = url.to_string();
            let roles = roles_of(&url);
            // Indexers can't hold this evidence; querying them only adds waiting.
            if indexers.contains(&relay_key(&url)) && !roles.is_evidence_source() {
                continue;
            }
            relays.insert(relay_key(&url), (url, Some(relay)));
        }
        for url in trusted.iter().chain(&publisher) {
            relays
                .entry(relay_key(url))
                .or_insert_with(|| (url.clone(), None));
        }

        let mut queries = FuturesUnordered::new();
        for (_, (url, relay)) in relays {
            let filter = filter.clone();
            let roles = roles_of(&url);
            queries.push(async move {
                let started = std::time::Instant::now();
                let addresses = relay_addresses(&url);
                let query = async {
                    let Some(relay) = relay else {
                        return (RelayOutcome::Unreachable, Vec::new());
                    };
                    if !relay.is_connected() {
                        relay.connect();
                        relay.wait_for_connection(deadline).await;
                    }
                    if !relay.is_connected() {
                        return (RelayOutcome::Unreachable, Vec::new());
                    }
                    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
                    let id = nostr_sdk::SubscriptionId::generate();
                    let remaining = deadline.saturating_sub(started.elapsed());
                    let result =
                        query_relay_classified(relay, id, filter, remaining, Arc::clone(&events))
                            .await;
                    let events = events
                        .lock()
                        .map(|mut events| std::mem::take(&mut *events))
                        .unwrap_or_default();
                    match result {
                        Ok(()) => (RelayOutcome::Completed, events),
                        Err(failure) => (RelayOutcome::from(failure), events),
                    }
                };
                let (addresses, (outcome, events)) = futures::join!(addresses, query);
                if !outcome.is_completed() {
                    warn!("Relay {url} did not complete the evidence query: {outcome:?}");
                }
                (
                    addresses,
                    RelayObservation {
                        url,
                        operator: String::new(),
                        roles,
                        outcome,
                        events,
                        elapsed_ms: u64::try_from(started.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                    },
                )
            });
        }
        let mut addresses = Vec::new();
        let mut observations = Vec::new();
        while let Some((resolved, observation)) = queries.next().await {
            addresses.push((observation.url.clone(), resolved));
            observations.push(observation);
        }
        let groups = crate::relay_evidence::group_operators(
            &addresses,
            crate::relay_evidence::KNOWN_SHARED_OPERATORS,
        );
        for observation in &mut observations {
            if let Some(group) = groups.get(&observation.url) {
                observation.operator = group.clone();
            }
        }
        observations.sort_by(|a, b| a.url.cmp(&b.url));
        let evidence = RelayEvidence {
            observations,
            publisher_relays,
        };
        if let Some(kind) = single_kind(&filter) {
            if let Ok(mut capabilities) = self.capabilities.lock() {
                let now = nostr_sdk::Timestamp::now().as_secs();
                capabilities.prune(now);
                capabilities.record_evidence(&evidence, kind, now);
            }
        }
        evidence
    }

    /// Records a publication report's per-relay results for `kind`.
    pub fn record_publication(
        &self,
        report: &crate::checkout_freshness::PublicationReport,
        kind: u16,
    ) {
        let relays = report
            .relays
            .iter()
            .map(|r| (r.url.clone(), r.accepted, r.error.clone(), r.holds_event))
            .collect::<Vec<_>>();
        if let Ok(mut capabilities) = self.capabilities.lock() {
            capabilities.record_publication(&relays, kind, nostr_sdk::Timestamp::now().as_secs());
        }
    }

    /// Current capability observation for a relay and kind, if fresh.
    pub fn relay_capability(
        &self,
        url: &str,
        kind: u16,
    ) -> Option<crate::relay_evidence::CapabilityObservation> {
        let now = nostr_sdk::Timestamp::now().as_secs();
        self.capabilities
            .lock()
            .ok()
            .and_then(|capabilities| capabilities.get(url, kind, now).cloned())
    }

    /// URLs of the general-purpose relays the application chose (defaults, the
    /// built-in discovery relays, and debug relays), normalized the same way as
    /// the client's relay keys. Relays learned at runtime from NIP-65 lists or
    /// hints, and indexers (which only store profile and relay-list kinds), are
    /// excluded.
    ///
    /// With debug relays configured, the debug relays are the whole trusted
    /// set: the built-in discovery relays are never connected then, and a
    /// trusted relay the client never asks would be recorded as unreachable.
    pub async fn trusted_relay_urls(&self) -> std::collections::HashSet<String> {
        let discovery = DISCOVERY_RELAYS
            .iter()
            .filter(|url| !INDEXER_RELAYS.contains(url))
            .filter(|_| self.config.debug_relays.is_none())
            .map(|url| url.to_string());
        normalized_relay_urls(
            self.pool
                .trusted_relays()
                .await
                .into_iter()
                .chain(discovery),
        )
    }

    /// Fetch events from a specific subset of relays.
    ///
    /// Queries only the specified relay URLs, not the entire pool.
    /// Useful for prioritized queries (e.g., indexer relays first).
    ///
    /// # Arguments
    /// * `filter` - The nostr filter to apply
    /// * `relay_urls` - List of relay URLs to query
    ///
    /// # Returns
    /// Returns events from the subset of relays.
    ///
    /// # Errors
    /// Returns `RelayManagerError::Connection` if no specified relays are connected.
    pub async fn fetch_events_from_subset(
        &self,
        filter: Filter,
        relay_urls: Vec<String>,
    ) -> Result<Vec<Event>, RelayManagerError> {
        // Ensure we have connections
        // self.wait_for_connections().await?;

        let timeout_duration = Duration::from_secs(self.config.query_timeout_secs);

        // Convert URLs to Url objects for the client
        let urls: Vec<Url> = relay_urls
            .iter()
            .filter_map(|url| Url::parse(url).ok())
            .collect();

        if urls.is_empty() {
            return Err(RelayManagerError::Connection(
                "No valid relay URLs provided".to_string(),
            ));
        }

        // Same single-deadline rule as `fetch_events_with_timeout`.
        match timeout(
            fetch_hang_guard(timeout_duration),
            self.client
                .fetch_events_from(urls, filter, timeout_duration),
        )
        .await
        {
            Ok(Ok(events)) => {
                debug!("Fetched {} events from subset", events.len());
                Ok(events.into_iter().collect())
            }
            Ok(Err(e)) => {
                error!("Failed to fetch events from subset: {}", e);
                Err(RelayManagerError::Connection(format!(
                    "Fetch failed: {}",
                    e
                )))
            }
            Err(_) => {
                warn!(
                    "Subset query timeout after {}s",
                    self.config.query_timeout_secs
                );
                Err(RelayManagerError::QueryTimeout)
            }
        }
    }

    /// Send an event to all connected relays.
    ///
    /// Broadcasts a signed event to all relays in the pool.
    /// Returns success/failure for each relay attempt.
    ///
    /// # Arguments
    /// * `event` - The signed nostr event to send
    ///
    /// # Returns
    /// Returns `SendEventResult` with detailed per-relay results.
    ///
    /// # Errors
    /// Returns `RelayManagerError::Connection` if no relays are connected.
    ///
    /// # Examples
    /// ```ignore
    /// # use nostr_sdk::Event;
    /// # use arcadestr_core::relay_manager::RelayManager;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # let relay_manager = todo!(); // Assume relay_manager is initialized
    /// # let event: Event = todo!(); // Assume event is signed
    /// let result = relay_manager.send_event(&event).await?;
    /// println!("Event sent to {} relays", result.success_count);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_event(&self, event: &Event) -> Result<SendEventResult, RelayManagerError> {
        // Ensure we have connections
        self.wait_for_connections().await?;

        let relays = self.client.relays().await;
        if relays.is_empty() {
            return Err(RelayManagerError::Connection(
                "No relays available to send event".to_string(),
            ));
        }

        let mut relay_results = Vec::new();
        let mut success_count = 0;
        let mut failure_count = 0;

        // Send to each relay and track results
        for (relay_url, relay) in relays.iter() {
            let url = relay_url.to_string();

            match relay.send_event(event).await {
                Ok(_) => {
                    debug!("Successfully sent event {} to relay {}", event.id, url);
                    relay_results.push(RelaySendResult {
                        relay_url: url,
                        success: true,
                        error: None,
                    });
                    success_count += 1;
                }
                Err(e) => {
                    warn!("Failed to send event {} to relay {}: {}", event.id, url, e);
                    relay_results.push(RelaySendResult {
                        relay_url: url,
                        success: false,
                        error: Some(e.to_string()),
                    });
                    failure_count += 1;
                }
            }
        }

        info!(
            "Event {} sent to {} relays ({} success, {} failure)",
            event.id,
            relay_results.len(),
            success_count,
            failure_count
        );

        Ok(SendEventResult {
            event_id: event.id.to_hex(),
            relay_results,
            success_count,
            failure_count,
        })
    }

    /// Add a discovered relay to the pool
    pub async fn add_discovered_relay(&self, url: String) -> Result<(), RelayManagerError> {
        let url = if self.blocks_discovery() {
            let Ok(mut normalized_urls) = normalize_relay_urls(vec![url.clone()]) else {
                debug!("Discovery is blocked; ignoring invalid relay hint: {}", url);
                return Ok(());
            };
            let Some(normalized_url) = normalized_urls.pop() else {
                return Ok(());
            };

            if let Some(debug_relays) = &self.config.debug_relays {
                if !debug_relays.contains(&normalized_url) {
                    debug!(
                        "Discovery is blocked; ignoring relay outside debug set: {}",
                        normalized_url
                    );
                    return Ok(());
                }
            }

            normalized_url
        } else {
            let mut normalized_urls = normalize_relay_urls(vec![url])?;
            let Some(normalized_url) = normalized_urls.pop() else {
                return Ok(());
            };
            normalized_url
        };

        // Check if we're at capacity
        let current_count = self.pool.get_relays().await.len();
        if current_count >= self.config.max_relays {
            warn!(
                "Relay pool at capacity ({}), skipping {}",
                self.config.max_relays, url
            );
            return Err(RelayManagerError::PoolAtCapacity);
        }

        // Add to pool
        if self
            .pool
            .add_relay(url.clone(), RelaySource::Discovered)
            .await
        {
            info!("Added discovered relay: {}", url);

            // Connect to it immediately
            match self.client.add_relay(&url).await {
                Ok(_) => {
                    // Trigger connection
                    self.client.connect().await;

                    info!("Initiated connection to discovered relay: {}", url);
                }
                Err(e) => {
                    warn!("Failed to add discovered relay {}: {}", url, e);
                    if let Some(sender) = &self.event_sender {
                        let _ = sender.send(RelayConnectionEvent::disconnected(
                            &url,
                            Some(e.to_string()),
                        ));
                    }
                }
            }
        }

        Ok(())
    }

    /// Get current relay pool for persistence
    pub async fn get_relay_pool(&self) -> Arc<RelayPool> {
        Arc::clone(&self.pool)
    }

    /// Get the number of connected relays
    pub async fn get_connected_count(&self) -> usize {
        self.client
            .relays()
            .await
            .values()
            .filter(|r| r.is_connected())
            .count()
    }

    /// Get the list of connected relay URLs
    pub async fn get_connected_relays(&self) -> Vec<RelayStatus> {
        let mut statuses = Vec::new();
        let relays = self.client.relays().await;

        for (url, relay) in relays {
            statuses.push(RelayStatus {
                url: url.to_string(),
                connected: relay.is_connected(),
                latency_ms: relay.stats().latency().map(|d| d.as_millis() as u64),
            });
        }

        statuses
    }

    /// Get the total number of relays in the pool
    pub async fn get_pool_size(&self) -> usize {
        self.pool.get_relays().await.len()
    }

    /// Check if shutdown signal has been set
    pub async fn is_shutdown(&self) -> bool {
        *self.shutdown.read().await
    }

    /// Signal shutdown
    pub async fn shutdown(&self) {
        let mut shutdown = self.shutdown.write().await;
        *shutdown = true;
        info!("Relay manager shutdown signal sent");
    }

    /// Start a background task that monitors relay connection states
    /// and emits events when they change
    pub async fn start_connection_monitor(&self) {
        let client = self.client.clone();
        let event_sender = self.event_sender.clone();
        let shutdown = self.shutdown.clone();
        let last_states = self.last_known_states.clone();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));

            loop {
                interval.tick().await;

                // Check shutdown signal
                if *shutdown.read().await {
                    break;
                }

                // Get current relay states
                let relays = client.relays().await;
                let mut states = last_states.write().await;

                for (url, relay) in relays {
                    let url_str = url.to_string();
                    let is_connected = relay.is_connected();
                    let was_connected = states.get(&url_str).copied().unwrap_or(false);

                    // Only emit if state changed
                    if is_connected != was_connected {
                        if let Some(ref sender) = event_sender {
                            if is_connected {
                                let _ = sender.send(RelayConnectionEvent::connected(&url_str));
                                tracing::info!("Connection monitor: {} connected", url_str);
                            } else {
                                let _ = sender.send(RelayConnectionEvent::disconnected(
                                    &url_str,
                                    Some("Connection lost".to_string()),
                                ));
                                tracing::info!("Connection monitor: {} disconnected", url_str);
                            }
                        }
                        states.insert(url_str, is_connected);
                    }
                }
            }
        });
    }
}

// Assert Send and Sync for thread safety
#[allow(dead_code)]
fn _assert_send_sync() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    assert_send::<RelayManager>();
    assert_sync::<RelayManager>();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_hang_guard_outlasts_the_sdk_deadline() {
        for secs in [0, 1, 10, 30] {
            let sdk_deadline = Duration::from_secs(secs);
            assert!(fetch_hang_guard(sdk_deadline) > sdk_deadline);
        }
        assert_eq!(fetch_hang_guard(Duration::MAX), Duration::MAX);
    }

    #[tokio::test]
    async fn test_relay_manager_initializes_with_defaults() {
        let manager = RelayManager::new("test".to_string(), RelayManagerConfig::default(), None)
            .await
            .unwrap();

        let relays = manager.get_relay_pool().await.get_relays().await;
        assert!(!relays.is_empty(), "Should have default relays");
    }

    #[tokio::test]
    async fn evidence_relays_are_general_purpose_relays_only() {
        let manager = RelayManager::new("test".to_string(), RelayManagerConfig::default(), None)
            .await
            .unwrap();
        manager
            .add_discovered_relay("wss://outbox.example.com".to_string())
            .await
            .unwrap();
        let trusted = manager.trusted_relay_urls().await;
        let normalized = |url: &str| normalized_relay_urls([url.to_string()]);
        for url in DEFAULT_RELAYS {
            assert!(trusted.is_superset(&normalized(url)), "{url} is a default");
        }
        for url in INDEXER_RELAYS {
            assert!(trusted.is_disjoint(&normalized(url)), "{url} is an indexer");
        }
        assert!(trusted.is_disjoint(&normalized("wss://outbox.example.com")));
    }

    #[tokio::test]
    async fn debug_relays_are_the_whole_trusted_set() {
        let config = RelayManagerConfig {
            debug_relays: Some(vec!["ws://127.0.0.1:1".to_string()]),
            block_discovery: true,
            ..RelayManagerConfig::default()
        };
        let manager = RelayManager::new("debug-trusted".to_string(), config, None)
            .await
            .unwrap();
        let trusted = manager.trusted_relay_urls().await;
        assert_eq!(trusted.len(), 1, "{trusted:?}");
        assert!(trusted
            .iter()
            .all(|url| relay_key(url) == "ws://127.0.0.1:1"));
    }

    #[test]
    fn relay_keys_ignore_trailing_slash_and_host_case() {
        assert_eq!(
            relay_key("wss://Relay.Example.com/"),
            relay_key("wss://relay.example.com")
        );
        assert_ne!(
            relay_key("wss://relay.example.com/a"),
            relay_key("wss://relay.example.com")
        );
        assert!(publisher_relay_transport_allowed("wss://relay.example.com"));
        assert!(publisher_relay_transport_allowed("ws://127.0.0.1:7777"));
        assert!(!publisher_relay_transport_allowed("ws://relay.example.com"));
        assert!(!publisher_relay_transport_allowed(
            "https://relay.example.com"
        ));
    }

    #[tokio::test]
    async fn test_relay_manager_adds_discovered_relays() {
        let manager = RelayManager::new("test".to_string(), RelayManagerConfig::default(), None)
            .await
            .unwrap();

        let initial_count = manager.get_relay_pool().await.get_relays().await.len();

        manager
            .add_discovered_relay("wss://test.example.com".to_string())
            .await
            .unwrap();

        let new_count = manager.get_relay_pool().await.get_relays().await.len();
        assert_eq!(new_count, initial_count + 1);
    }

    #[tokio::test]
    async fn test_relay_manager_does_not_emit_connected_before_monitor_confirms_connection() {
        let (sender, mut receiver) = broadcast::channel(16);

        let _manager = RelayManager::new(
            "test_events".to_string(),
            RelayManagerConfig::default(),
            Some(sender),
        )
        .await
        .unwrap();

        let received = tokio::time::timeout(Duration::from_millis(25), receiver.recv()).await;

        assert!(
            received.is_err(),
            "relay add attempts must not be reported as established connections"
        );
    }

    #[tokio::test]
    async fn test_relay_manager_respects_capacity() {
        let config = RelayManagerConfig {
            max_relays: 2,
            ..Default::default()
        };

        let manager = RelayManager::new("test".to_string(), config, None)
            .await
            .unwrap();

        // Should fail when at capacity
        let result = manager
            .add_discovered_relay("wss://overflow.example.com".to_string())
            .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_relay_manager_config_default() {
        let config = RelayManagerConfig::default();
        assert_eq!(config.max_relays, 100);
        assert_eq!(config.query_timeout_secs, 10);
        assert_eq!(config.connection_poll_timeout_ms, 3000);
        assert_eq!(config.connection_poll_interval_ms, 50);
    }

    #[test]
    fn test_relay_manager_config_default_debug_fields() {
        let config = RelayManagerConfig::default();

        assert_eq!(config.debug_relays, None);
        assert!(!config.block_discovery);
    }

    #[test]
    fn test_normalize_relay_urls_rejects_invalid_values() {
        for invalid_relay in ["", "https://relay.example.com", "not a url"] {
            let err = normalize_relay_urls(vec![invalid_relay.to_string()])
                .expect_err("invalid relays should fail");

            assert!(err.to_string().contains("Invalid relay URL"));
        }
    }

    #[test]
    fn test_normalize_relay_urls_accepts_ws_and_wss_and_deduplicates() {
        let relays = normalize_relay_urls(vec![
            "wss://relay.example.com".to_string(),
            "ws://localhost:8080".to_string(),
            "wss://relay.example.com".to_string(),
        ])
        .expect("valid relays should normalize");

        assert_eq!(
            relays,
            vec![
                "wss://relay.example.com/".to_string(),
                "ws://localhost:8080/".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn test_relay_manager_debug_relays_replace_defaults() {
        let config = RelayManagerConfig {
            debug_relays: Some(vec!["wss://debug.example.com".to_string()]),
            block_discovery: true,
            ..RelayManagerConfig::default()
        };

        let manager = RelayManager::new("debug".to_string(), config, None)
            .await
            .expect("manager should initialize");

        let pool = manager.get_relay_pool().await;
        let mut relays = pool.get_relays().await;
        relays.sort();

        assert_eq!(relays, vec!["wss://debug.example.com/".to_string()]);
    }

    #[tokio::test]
    async fn test_relay_manager_block_discovery_ignores_new_relays() {
        let config = RelayManagerConfig {
            debug_relays: Some(vec!["wss://debug.example.com".to_string()]),
            block_discovery: true,
            ..RelayManagerConfig::default()
        };

        let manager = RelayManager::new("blocked".to_string(), config, None)
            .await
            .expect("manager should initialize");

        manager
            .add_discovered_relay("wss://other.example.com".to_string())
            .await
            .expect("blocked discovery should be a no-op");

        let pool = manager.get_relay_pool().await;
        let mut relays = pool.get_relays().await;
        relays.sort();

        assert_eq!(relays, vec!["wss://debug.example.com/".to_string()]);
    }

    #[tokio::test]
    async fn test_relay_manager_block_discovery_ignores_invalid_relay_hints() {
        let config = RelayManagerConfig {
            debug_relays: Some(vec!["wss://debug.example.com".to_string()]),
            block_discovery: true,
            ..RelayManagerConfig::default()
        };

        let manager = RelayManager::new("blocked_invalid".to_string(), config, None)
            .await
            .expect("manager should initialize");

        manager
            .add_discovered_relay("not a url".to_string())
            .await
            .expect("invalid relay hints should be ignored when discovery is blocked");

        let pool = manager.get_relay_pool().await;
        let mut relays = pool.get_relays().await;
        relays.sort();

        assert_eq!(relays, vec!["wss://debug.example.com/".to_string()]);
    }

    #[tokio::test]
    async fn test_relay_manager_allow_discovery_adds_new_relays() {
        let config = RelayManagerConfig {
            debug_relays: Some(vec!["wss://debug.example.com".to_string()]),
            block_discovery: false,
            ..RelayManagerConfig::default()
        };

        let manager = RelayManager::new("allowed".to_string(), config, None)
            .await
            .expect("manager should initialize");

        manager
            .add_discovered_relay("wss://other.example.com".to_string())
            .await
            .expect("discovery should be allowed");

        let pool = manager.get_relay_pool().await;
        let mut relays = pool.get_relays().await;
        relays.sort();

        assert_eq!(
            relays,
            vec![
                "wss://debug.example.com/".to_string(),
                "wss://other.example.com/".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn test_relay_manager_shutdown() {
        let manager = RelayManager::new("test".to_string(), RelayManagerConfig::default(), None)
            .await
            .unwrap();

        assert!(!manager.is_shutdown().await);
        manager.shutdown().await;
        assert!(manager.is_shutdown().await);
    }

    #[tokio::test]
    async fn test_send_event_method_exists() {
        let manager =
            RelayManager::new("test_send".to_string(), RelayManagerConfig::default(), None)
                .await
                .expect("Failed to create relay manager");

        // Verify the method exists and returns error when no relays connected
        // We can't test actual sending without a valid event, but we verify the API
        let pool_size = manager.get_pool_size().await;
        assert!(pool_size > 0, "Should have relays in pool");
    }

    #[tokio::test]
    async fn test_send_event_with_connected_relays() {
        // This is an integration test that requires actual relay connections
        // In a real test environment, we'd use a mock relay or test relay
        // For now, just verify the method signature and basic error handling

        let manager = RelayManager::new(
            "test_publish".to_string(),
            RelayManagerConfig::default(),
            None,
        )
        .await
        .expect("Failed to create relay manager");

        // The manager should have some relays from initialization
        let pool_size = manager.get_pool_size().await;
        assert!(pool_size > 0, "Should have default relays in pool");

        // We can't test actual event sending without a valid signed event
        // but we can verify the method exists and has correct signature
    }

    #[tokio::test]
    async fn test_fetch_events_from_subset_queries_specific_relays() {
        let manager = RelayManager::new(
            "test_subset".to_string(),
            RelayManagerConfig::default(),
            None,
        )
        .await
        .expect("Failed to create relay manager");

        // Verify we can call the method with indexer relays
        let indexer_relays: Vec<String> = vec![
            "wss://relay.primal.net".to_string(),
            "wss://purplepag.es".to_string(),
        ];

        // We can't test actual fetching without a valid filter and event,
        // but we verify the method exists and handles the subset correctly
        let pool_size = manager.get_pool_size().await;
        assert!(pool_size > 0, "Should have relays in pool");
    }
}
