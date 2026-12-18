//! Concurrent circuit-breaker shell over the host / `(provider, model)` dead
//! scopes (design §8.4 / wave-4 §1).
//!
//! [`CircuitBreaker`] keeps lock-free host and pair dead-sets plus separate
//! consecutive-failure counters. It implements [`hydra_core::breaker::BreakerView`]
//! so the pure router can call `dead_tier` without depending on `dashmap`.
//!
//! A background [`probe_task`] periodically revives **host-dead** providers by
//! issuing a real HTTP `GET {endpoint}/v1/models` (any status below 500 proves
//! the host answers); only a connect-class non-timeout error may use the bounded
//! TCP fallback. Both are real I/O — never a mock of our own logic. Pair scopes
//! are never cleared by the probe: after a 30 s cool-down, one single-flight
//! real-traffic canary per pair is dialled at the front of the failover order.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use dashmap::DashSet;
use hydra_core::breaker::{BreakerConfig, BreakerView, DeadTier};
use tracing::{debug, info, warn};

/// Cluster-vote hook type (P4): fired on local trip / revive.
pub type ClusterHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Result of an operator-triggered force revive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReviveOutcome {
    pub was_local_dead: bool,
    pub was_cluster_dead: bool,
    pub was_pair_dead: bool,
}

/// Concurrent circuit-breaker: lock-free dead scopes + consecutive failure
/// counters. Host death excludes every model of a provider; pair death excludes
/// only one `(provider, model)` pair.
pub struct CircuitBreaker {
    /// Locally-tripped host scopes (this node's own consecutive failures).
    dead: DashSet<String>,
    /// Cluster-wide host scopes (shared votes, synced from Redis, P4).
    cluster_dead: DashSet<String>,
    /// Locally-tripped `(provider -> models)` pair scopes.
    pair_dead: DashMap<String, DashSet<String>>,
    fails: DashMap<String, u32>,
    pair_fails: DashMap<(String, String), u32>,
    threshold: u32,
    /// Optional hook fired when a provider enters the local host dead-set.
    on_trip: Option<ClusterHook>,
    /// Optional hook fired when a provider is revived locally (vote withdraw).
    on_revive: Option<ClusterHook>,
    /// When each pair entered the local dead-set (canary cool-down gate).
    pair_trip_since: DashMap<(String, String), Instant>,
    /// Last real-traffic canary attempt per pair (single-flight gate).
    pair_last_canary: DashMap<(String, String), Instant>,
    /// A dead pair is canary-eligible only after this long.
    canary_cooldown: Duration,
    /// At most one pair canary attempt per pair per interval.
    canary_interval: Duration,
}

impl CircuitBreaker {
    /// Build a breaker from a [`BreakerConfig`] (the threshold is the only
    /// timing-independent parameter; probe interval / cooldown are owned by the
    /// shell's probe task, §8.4).
    #[must_use]
    pub fn new(cfg: BreakerConfig) -> Self {
        Self {
            dead: DashSet::new(),
            cluster_dead: DashSet::new(),
            pair_dead: DashMap::new(),
            fails: DashMap::new(),
            pair_fails: DashMap::new(),
            threshold: cfg.threshold,
            on_trip: None,
            on_revive: None,
            pair_trip_since: DashMap::new(),
            pair_last_canary: DashMap::new(),
            canary_cooldown: Duration::from_secs(30),
            canary_interval: Duration::from_secs(10),
        }
    }

    /// Override the pair-canary timing (tests / focused drills). Production
    /// keeps the documented 30 s cool-down and 10 s single-flight interval.
    #[must_use]
    pub fn with_canary_tuning(mut self, cooldown: Duration, interval: Duration) -> Self {
        self.canary_cooldown = cooldown;
        self.canary_interval = interval;
        self
    }

    /// Whether the HOST scope is dead (local or cluster) for `provider_id`.
    #[must_use]
    pub fn is_host_dead(&self, provider_id: &str) -> bool {
        self.dead.contains(provider_id) || self.cluster_dead.contains(provider_id)
    }

    /// Try to take this request's single-flight pair-canary slot.
    ///
    /// A token is granted only after the pair has been dead for
    /// `canary_cooldown`, and at most once per `canary_interval` per pair.
    /// The read-modify-write happens inside one DashMap entry, so concurrent
    /// requests cannot both take the slot.
    #[must_use]
    pub fn canary_take_pair(&self, provider_id: &str, model_key: &str) -> bool {
        let key = (provider_id.to_string(), model_key.to_string());
        let Some(since) = self.pair_trip_since.get(&key).map(|v| *v) else {
            return false;
        };
        if since.elapsed() < self.canary_cooldown {
            return false;
        }
        match self.pair_last_canary.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(mut e) => {
                if e.get().elapsed() < self.canary_interval {
                    false
                } else {
                    e.insert(Instant::now());
                    crate::admin::metrics::record_canary_granted();
                    true
                }
            }
            dashmap::mapref::entry::Entry::Vacant(e) => {
                e.insert(Instant::now());
                crate::admin::metrics::record_canary_granted();
                true
            }
        }
    }

    /// Wire the cluster vote hooks (P4): fired on local trip / revive.
    pub fn set_cluster_hooks(
        &mut self,
        on_trip: Option<ClusterHook>,
        on_revive: Option<ClusterHook>,
    ) {
        self.on_trip = on_trip;
        self.on_revive = on_revive;
    }

    /// Recompute the aggregate `hydra_breaker_dead{provider}` gauge.
    fn refresh_provider_gauges(&self, provider_id: &str) {
        let host = self.dead.contains(provider_id) || self.cluster_dead.contains(provider_id);
        let pair = self
            .pair_dead
            .get(provider_id)
            .is_some_and(|set| !set.is_empty());
        crate::admin::metrics::record_breaker_dead(provider_id, i64::from(host || pair));
    }

    /// Reconcile the cluster-wide host dead set from the shared votes (P4).
    pub fn apply_cluster_dead(&self, providers: &std::collections::HashSet<String>) {
        let mut removed = Vec::new();
        self.cluster_dead.retain(|p| {
            let keep = providers.contains(p);
            if !keep {
                removed.push(p.clone());
            }
            keep
        });
        for p in removed {
            self.refresh_provider_gauges(&p);
        }
        for p in providers {
            if !self.cluster_dead.contains(p) {
                self.cluster_dead.insert(p.clone());
                self.refresh_provider_gauges(p);
            }
        }
    }

    /// Number of consecutive host failures recorded for `provider_id` (0 if unseen).
    #[must_use]
    pub fn fail_count(&self, provider_id: &str) -> u32 {
        self.fails.get(provider_id).map(|v| *v).unwrap_or(0)
    }

    /// Number of consecutive pair failures recorded for `(provider, model)`.
    #[must_use]
    pub fn pair_fail_count(&self, provider_id: &str, model_key: &str) -> u32 {
        self.pair_fails
            .get(&(provider_id.to_string(), model_key.to_string()))
            .map(|v| *v)
            .unwrap_or(0)
    }

    /// Record a host-scope failure (connect-class/DNS/TCP/TLS). Once the
    /// consecutive count reaches the threshold the whole provider enters the
    /// dead-set (§8.4).
    pub fn on_failure(&self, provider_id: &str) {
        let mut entry = self.fails.entry(provider_id.to_string()).or_insert(0);
        *entry += 1;
        let count = *entry;
        drop(entry);
        if count >= self.threshold {
            if !self.dead.contains(provider_id) {
                self.dead.insert(provider_id.to_string());
                self.refresh_provider_gauges(provider_id);
                crate::admin::metrics::record_breaker_transition(provider_id, "dead");
                warn!(
                    provider = provider_id,
                    consecutive_failures = count,
                    threshold = self.threshold,
                    "circuit breaker OPENED for provider host"
                );
                if let Some(hook) = &self.on_trip {
                    hook(provider_id);
                }
            }
        } else {
            debug!(
                provider = provider_id,
                consecutive_failures = count,
                "breaker host failure recorded"
            );
        }
    }

    /// Record a pair-scope failure (HTTP 5xx / upstream transient failure for one
    /// model). Only this `(provider, model)` pair is excluded.
    pub fn on_pair_failure(&self, provider_id: &str, model_key: &str) {
        let key = (provider_id.to_string(), model_key.to_string());
        let count = {
            let mut entry = self.pair_fails.entry(key.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        if count >= self.threshold {
            let newly = self
                .pair_dead
                .entry(provider_id.to_string())
                .or_default()
                .insert(model_key.to_string());
            if newly {
                self.pair_trip_since.insert(key.clone(), Instant::now());
                crate::admin::metrics::record_breaker_pair_dead(provider_id, model_key, 1);
                self.refresh_provider_gauges(provider_id);
                crate::admin::metrics::record_breaker_transition(provider_id, "dead");
                crate::admin::metrics::record_breaker_pair_transition(
                    provider_id,
                    model_key,
                    "dead",
                );
                warn!(
                    provider = provider_id,
                    model = model_key,
                    consecutive_failures = count,
                    threshold = self.threshold,
                    "circuit breaker OPENED for provider/model pair"
                );
            }
        } else {
            debug!(
                provider = provider_id,
                model = model_key,
                consecutive_failures = count,
                "breaker pair failure recorded"
            );
        }
    }

    /// Record a completed successful response for `(provider, model)`: clear
    /// the pair streak and the host streak; revive the local host if it was dead.
    pub fn on_success_for(&self, provider_id: &str, model_key: &str) {
        self.fails.remove(provider_id);
        let was_local = self.dead.remove(provider_id).is_some();
        let pair_key = (provider_id.to_string(), model_key.to_string());
        self.pair_fails.remove(&pair_key);
        let pair_removed = self
            .pair_dead
            .get(provider_id)
            .is_some_and(|set| set.remove(model_key).is_some());
        if pair_removed {
            crate::admin::metrics::record_breaker_pair_dead(provider_id, model_key, 0);
            crate::admin::metrics::record_breaker_pair_transition(provider_id, model_key, "alive");
            self.pair_trip_since.remove(&pair_key);
            self.pair_last_canary.remove(&pair_key);
        }
        // The aggregate gauge changes only when a host or pair scope actually
        // left the dead-set. Refreshing on every successful response was hot-path
        // metric churn and opened a lost-update window against other scopes.
        if was_local || pair_removed {
            self.refresh_provider_gauges(provider_id);
        }
        if was_local {
            crate::admin::metrics::record_breaker_transition(provider_id, "alive");
            info!(
                provider = provider_id,
                "circuit breaker CLOSED (provider host revived)"
            );
            if let Some(hook) = &self.on_revive {
                hook(provider_id);
            }
        }
    }

    /// Record a success for the whole provider (probe success): clears only the
    /// LOCAL HOST scope. Pair scopes have their own model-level evidence and
    /// must not be wiped by an unauthenticated `/v1/models` probe.
    pub fn on_host_success(&self, provider_id: &str) {
        self.fails.remove(provider_id);
        let was_local = self.dead.remove(provider_id).is_some();
        if was_local {
            self.refresh_provider_gauges(provider_id);
            crate::admin::metrics::record_breaker_transition(provider_id, "alive");
            info!(
                provider = provider_id,
                "circuit breaker CLOSED (provider host revived)"
            );
            if let Some(hook) = &self.on_revive {
                hook(provider_id);
            }
        }
    }

    /// Legacy alias for a whole-provider success. Kept host-only on purpose:
    /// production probe code and older callers must never clear pair scopes.
    pub fn on_success(&self, provider_id: &str) {
        self.on_host_success(provider_id);
    }

    /// Operator reset: clear local host dead, cluster dead, every pair and all
    /// counters. Fires the revive hook unconditionally (vote withdrawal is
    /// idempotent) so a cluster-only dead provider also withdraws this node's
    /// stale vote.
    pub fn force_revive(&self, provider_id: &str) -> ReviveOutcome {
        self.revive_provider(provider_id, true)
    }

    /// Apply a cluster-wide admin reset locally: same clearing as
    /// [`Self::force_revive`] but WITHOUT firing the revive hook (the sync
    /// task already withdraws this node's vote directly to avoid recursive
    /// heartbeats or duplicate hook work).
    pub fn force_revive_local(&self, provider_id: &str) -> ReviveOutcome {
        self.revive_provider(provider_id, false)
    }

    fn revive_provider(&self, provider_id: &str, fire_hook: bool) -> ReviveOutcome {
        let was_local_dead = self.dead.remove(provider_id).is_some();
        let was_cluster_dead = self.cluster_dead.remove(provider_id).is_some();
        let mut was_pair_dead = false;
        if let Some((_, set)) = self.pair_dead.remove(provider_id) {
            for m in set.iter() {
                was_pair_dead = true;
                crate::admin::metrics::record_breaker_pair_dead(provider_id, &m, 0);
                crate::admin::metrics::record_breaker_pair_transition(provider_id, &m, "alive");
            }
        }
        self.fails.remove(provider_id);
        self.pair_fails
            .retain(|(p, _), _| p.as_str() != provider_id);
        self.pair_trip_since
            .retain(|(p, _), _| p.as_str() != provider_id);
        self.pair_last_canary
            .retain(|(p, _), _| p.as_str() != provider_id);
        self.refresh_provider_gauges(provider_id);
        if was_local_dead || was_cluster_dead || was_pair_dead {
            crate::admin::metrics::record_breaker_transition(provider_id, "alive");
        }
        if fire_hook {
            if let Some(hook) = &self.on_revive {
                hook(provider_id);
            }
        }
        ReviveOutcome {
            was_local_dead,
            was_cluster_dead,
            was_pair_dead,
        }
    }

    /// Which scope excludes `(provider_id, model_key)`. Host dominates pair.
    #[must_use]
    pub fn dead_tier(&self, provider_id: &str, model_key: &str) -> Option<DeadTier> {
        if self.dead.contains(provider_id) || self.cluster_dead.contains(provider_id) {
            return Some(DeadTier::Host);
        }
        if self
            .pair_dead
            .get(provider_id)
            .is_some_and(|set| set.contains(model_key))
        {
            return Some(DeadTier::Pair);
        }
        None
    }

    /// Whether `provider_id` has any dead scope (host or any pair). This is the
    /// provider-level aggregate used by admin/health/probe code; routing uses
    /// [`Self::dead_tier`].
    #[must_use]
    pub fn is_dead(&self, provider_id: &str) -> bool {
        self.dead.contains(provider_id)
            || self.cluster_dead.contains(provider_id)
            || self
                .pair_dead
                .get(provider_id)
                .is_some_and(|set| !set.is_empty())
    }

    /// The LOCALLY-tripped host providers only (the node's own votes; the
    /// cluster heartbeat re-votes based on this, not on the cluster view — else
    /// a single vote would keep itself alive forever). Pair state is node-local
    /// and never voted.
    #[must_use]
    pub fn locally_dead_providers(&self) -> Vec<String> {
        let mut out: Vec<String> = self.dead.iter().map(|v| v.clone()).collect();
        out.sort();
        out
    }

    /// Host-dead providers (local ∪ cluster), sorted.
    #[must_use]
    pub fn host_dead_providers(&self) -> Vec<String> {
        let mut out: Vec<String> = self.dead.iter().map(|v| v.clone()).collect();
        for p in self.cluster_dead.iter() {
            if !out.contains(&*p) {
                out.push(p.clone());
            }
        }
        out.sort();
        out
    }

    /// Every dead `(provider, model)` pair, sorted.
    #[must_use]
    pub fn dead_pairs(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for entry in self.pair_dead.iter() {
            for model in entry.value().iter() {
                out.push((entry.key().clone(), model.clone()));
            }
        }
        out.sort();
        out
    }

    /// Snapshot of the aggregate dead-set (host local ∪ cluster ∪ providers with
    /// any dead pair), sorted.
    #[must_use]
    pub fn dead_providers(&self) -> Vec<String> {
        let mut out = self.host_dead_providers();
        for entry in self.pair_dead.iter() {
            if !entry.value().is_empty() && !out.contains(entry.key()) {
                out.push(entry.key().clone());
            }
        }
        out.sort();
        out
    }

    /// Remove breaker entries for providers/models no longer in the config
    /// (called on every snapshot swap, §8.4), lowering the affected gauges.
    pub fn prune_to(
        &self,
        live_provider_ids: &std::collections::HashSet<String>,
        live_pairs: Option<&std::collections::HashSet<(String, String)>>,
    ) {
        let mut touched = std::collections::HashSet::new();
        let prune_host =
            |set: &DashSet<String>, touched: &mut std::collections::HashSet<String>| {
                let removed: Vec<String> = set
                    .iter()
                    .filter(|p| !live_provider_ids.contains(p.as_str()))
                    .map(|p| p.clone())
                    .collect();
                for p in removed {
                    set.remove(&p);
                    touched.insert(p);
                }
            };
        prune_host(&self.dead, &mut touched);
        prune_host(&self.cluster_dead, &mut touched);
        self.fails
            .retain(|p, _| live_provider_ids.contains(p.as_str()));

        // Pair scopes of deleted providers always go; individual pairs are
        // pruned when the caller has the full live pair set.
        let dead_providers: Vec<String> = self.pair_dead.iter().map(|e| e.key().clone()).collect();
        for p in dead_providers {
            if !live_provider_ids.contains(&p) {
                if let Some((_, set)) = self.pair_dead.remove(&p) {
                    for m in set.iter() {
                        crate::admin::metrics::record_breaker_pair_dead(&p, &m, 0);
                    }
                }
                self.pair_fails.retain(|(pid, _), _| pid != &p);
                touched.insert(p);
                continue;
            }
            if let Some(pairs) = live_pairs {
                let mut removed = Vec::new();
                if let Some(set) = self.pair_dead.get(&p) {
                    set.retain(|m| {
                        let keep = pairs.contains(&(p.clone(), m.clone()));
                        if !keep {
                            removed.push(m.clone());
                        }
                        keep
                    });
                }
                for m in removed {
                    crate::admin::metrics::record_breaker_pair_dead(&p, &m, 0);
                    touched.insert(p.clone());
                }
            }
        }
        if let Some(pairs) = live_pairs {
            self.pair_fails.retain(|(p, m), _| {
                live_provider_ids.contains(p) && pairs.contains(&(p.clone(), m.clone()))
            });
            self.pair_trip_since.retain(|(p, m), _| {
                live_provider_ids.contains(p) && pairs.contains(&(p.clone(), m.clone()))
            });
            self.pair_last_canary.retain(|(p, m), _| {
                live_provider_ids.contains(p) && pairs.contains(&(p.clone(), m.clone()))
            });
        } else {
            self.pair_fails
                .retain(|(p, _), _| live_provider_ids.contains(p));
            self.pair_trip_since
                .retain(|(p, _), _| live_provider_ids.contains(p));
            self.pair_last_canary
                .retain(|(p, _), _| live_provider_ids.contains(p));
        }
        for p in touched {
            self.refresh_provider_gauges(&p);
        }
    }
}

impl BreakerView for CircuitBreaker {
    fn dead_tier(&self, provider_id: &str, model_key: &str) -> Option<DeadTier> {
        CircuitBreaker::dead_tier(self, provider_id, model_key)
    }
}

// Note: we intentionally do NOT implement `BreakerView for Arc<CircuitBreaker>`
// here (orphan rule — both the trait and the type would be foreign). Callers
// pass `breaker.as_ref()` to `router::resolve`, which derefs the Arc.

// ---------------------------------------------------------------------------
// Background probe task (design §8.4)
// ---------------------------------------------------------------------------

/// Spawn a background task that periodically probes **host-dead** providers and
/// revives the host scope when one responds. Uses a real HTTP
/// `GET {endpoint}/v1/models` with a short timeout, with a bounded plain TCP
/// connect fallback only for a connect-class non-timeout HTTP error. The
/// endpoint map is read from the snapshot each tick so reloads take effect
/// without restarting the task. Pair scopes are intentionally untouched.
///
/// Returns immediately; the task runs until the runtime shuts down.
pub fn spawn_probe_task(
    breaker: Arc<CircuitBreaker>,
    snapshot_provider: Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    probe_interval: Duration,
) {
    tokio::spawn(probe_task(breaker, snapshot_provider, probe_interval));
}

/// The probe loop body, factored out so it is testable as a plain future.
///
/// `snapshot_provider` returns the current `(provider_id, endpoint)` pairs for
/// dead providers (the closure filters the live config snapshot to dead
/// providers); a fresh reqwest client is built once.
pub async fn probe_task(
    breaker: Arc<CircuitBreaker>,
    snapshot_provider: Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>,
    probe_interval: Duration,
) {
    // Build the probe client once. A short connect+read timeout so a dead host
    // is confirmed quickly without blocking the task.
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_millis(1500))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "failed to build probe reqwest client; probe task exiting");
            return;
        }
    };

    let mut ticker = tokio::time::interval(probe_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Skip the immediate first tick so we don't probe before the server has
    // even finished booting up the first snapshot.
    ticker.tick().await;

    loop {
        ticker.tick().await;
        // Probes revive only the HOST scope. Pair-dead providers recover via a
        // real-traffic pair canary; letting an unauthenticated /v1/models probe
        // clear pairs made the pair breaker a ~10 s dampener.
        let dead = breaker.host_dead_providers();
        if dead.is_empty() {
            continue;
        }
        let candidates = snapshot_provider();
        for (pid, endpoint) in candidates {
            if !breaker.is_host_dead(&pid) {
                continue;
            }
            if probe_one(&client, &endpoint).await {
                breaker.on_host_success(&pid);
            }
        }
    }
}

/// One probe: `GET {endpoint}/v1/models`, success on any HTTP response whose
/// status is below 500. A timeout is NOT a revive: the upstream accepted the
/// HTTP request but did not answer, so a bare TCP connect succeeding proves
/// nothing. Only a connect-class error may use the bounded TCP fallback.
async fn probe_one(client: &reqwest::Client, endpoint: &str) -> bool {
    let url = format!("{}/v1/models", endpoint.trim_end_matches('/'));
    match client.get(&url).send().await {
        Ok(resp) => resp.status().as_u16() < 500,
        Err(e) if e.is_connect() && !e.is_timeout() => tcp_probe(endpoint).await,
        Err(_) => false,
    }
}

/// Bare TCP connect probe: parse host:port out of the endpoint and try to open
/// a connection, bounded so a SYN-blackholed host cannot stall the single probe
/// task. Real socket I/O.
async fn tcp_probe(endpoint: &str) -> bool {
    let stripped = endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://"))
        .unwrap_or(endpoint);
    let authority = stripped.split(['/', '?', '#']).next().unwrap_or(stripped);
    let addr = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() => format!("{h}:{p}"),
        _ => {
            let scheme_https = endpoint.starts_with("https://");
            let port = if scheme_https { "443" } else { "80" };
            format!("{authority}:{port}")
        }
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(1), tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_dead_after_threshold() {
        let b = CircuitBreaker::new(BreakerConfig::new(3));
        assert!(!b.is_dead("p1"));
        b.on_failure("p1");
        b.on_failure("p1");
        assert!(!b.is_dead("p1"));
        b.on_failure("p1");
        assert!(b.is_dead("p1"));
    }

    #[test]
    fn on_success_revives() {
        let b = CircuitBreaker::new(BreakerConfig::new(2));
        b.on_failure("p1");
        b.on_failure("p1");
        assert!(b.is_dead("p1"));
        b.on_success("p1");
        assert!(!b.is_dead("p1"));
        assert_eq!(b.fail_count("p1"), 0);
    }

    #[test]
    fn success_resets_streak() {
        let b = CircuitBreaker::new(BreakerConfig::new(3));
        b.on_failure("p1");
        b.on_failure("p1");
        b.on_success("p1");
        b.on_failure("p1");
        b.on_failure("p1");
        assert!(!b.is_dead("p1"), "streak reset means 2 < 3");
    }

    #[test]
    fn breaker_view_for_arc() {
        let b = Arc::new(CircuitBreaker::new(BreakerConfig::new(1)));
        b.on_failure("p1");
        let view: &dyn BreakerView = b.as_ref();
        assert_eq!(view.dead_tier("p1", "m"), Some(DeadTier::Host));
        assert_eq!(view.dead_tier("p2", "m"), None);
    }

    #[test]
    fn prune_to_removes_unknown() {
        use std::collections::HashSet;
        let b = CircuitBreaker::new(BreakerConfig::new(1));
        b.on_failure("gone");
        b.on_failure("live");
        let mut live = HashSet::new();
        live.insert("live".to_string());
        b.prune_to(&live, None);
        assert!(b.fail_count("gone") == 0);
        assert!(b.fail_count("live") == 1);
    }

    #[test]
    fn pair_failure_isolates_sibling_models() {
        let b = CircuitBreaker::new(BreakerConfig::new(1));
        b.on_pair_failure("p1", "m1");
        assert_eq!(b.dead_tier("p1", "m1"), Some(DeadTier::Pair));
        assert_eq!(b.dead_tier("p1", "m2"), None);
        assert!(
            b.is_dead("p1"),
            "aggregate provider view sees the dead pair"
        );
        assert!(b.locally_dead_providers().is_empty(), "pair is not voted");
        assert_eq!(b.dead_pairs(), vec![("p1".to_string(), "m1".to_string())]);
        b.on_success_for("p1", "m1");
        assert_eq!(b.dead_tier("p1", "m1"), None);
        assert!(!b.is_dead("p1"));
    }

    #[test]
    fn host_failure_dominates_every_model() {
        let b = CircuitBreaker::new(BreakerConfig::new(1));
        b.on_failure("p1");
        assert_eq!(b.dead_tier("p1", "m1"), Some(DeadTier::Host));
        assert_eq!(b.dead_tier("p1", "m2"), Some(DeadTier::Host));
        assert_eq!(
            b.locally_dead_providers(),
            vec!["p1".to_string()],
            "host death is the only scope voted to the cluster"
        );
    }

    #[test]
    fn force_revive_clears_host_cluster_and_pairs() {
        let b = CircuitBreaker::new(BreakerConfig::new(1));
        b.on_failure("p1");
        b.on_pair_failure("p1", "m1");
        b.apply_cluster_dead(&std::collections::HashSet::from(["p1".to_string()]));
        let out = b.force_revive("p1");
        assert!(out.was_local_dead);
        assert!(out.was_cluster_dead);
        assert!(out.was_pair_dead);
        assert_eq!(b.dead_tier("p1", "m1"), None);
        assert!(!b.is_dead("p1"));
        assert_eq!(b.fail_count("p1"), 0);
        assert_eq!(b.pair_fail_count("p1", "m1"), 0);
    }

    #[test]
    fn prune_removes_deleted_models_and_providers() {
        use std::collections::HashSet;
        let b = CircuitBreaker::new(BreakerConfig::new(1));
        b.on_pair_failure("p1", "m1");
        b.on_pair_failure("p1", "m2");
        let live_providers = HashSet::from(["p1".to_string()]);
        let live_pairs = HashSet::from([("p1".to_string(), "m2".to_string())]);
        b.prune_to(&live_providers, Some(&live_pairs));
        assert_eq!(b.dead_tier("p1", "m1"), None);
        assert_eq!(b.dead_tier("p1", "m2"), Some(DeadTier::Pair));
        let none = HashSet::new();
        b.prune_to(&none, Some(&HashSet::new()));
        assert!(!b.is_dead("p1"));
    }

    #[tokio::test]
    async fn probe_timeout_does_not_revive_and_does_not_tcp_fallback() {
        let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
            return;
        };
        let Ok(addr) = listener.local_addr() else {
            return;
        };
        let task = tokio::spawn(async move {
            let Ok((_sock, _)) = listener.accept().await else {
                return;
            };
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_millis(100))
            .build()
        else {
            return;
        };
        assert!(
            !probe_one(&client, &format!("http://{addr}")).await,
            "an HTTP timeout must not be turned into a TCP-connect revive"
        );
        task.abort();
    }

    #[tokio::test]
    async fn probe_healthy_upstream_revives_but_5xx_does_not() {
        for (status, expected) in [
            ("200 OK", true),
            ("401 Unauthorized", true),
            ("404 Not Found", true),
            ("500 Internal Server Error", false),
        ] {
            let Ok(listener) = tokio::net::TcpListener::bind("127.0.0.1:0").await else {
                return;
            };
            let Ok(addr) = listener.local_addr() else {
                return;
            };
            let body = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
            let task = tokio::spawn(async move {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                use tokio::io::AsyncWriteExt as _;
                let _ = sock.write_all(body.as_bytes()).await;
            });
            let Ok(client) = reqwest::Client::builder()
                .timeout(Duration::from_secs(1))
                .build()
            else {
                return;
            };
            assert_eq!(
                probe_one(&client, &format!("http://{addr}")).await,
                expected,
                "status {status}"
            );
            let _ = task.await;
        }
    }

    #[tokio::test]
    async fn force_revive_cluster_only_fires_the_vote_withdrawal_hook() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut b = CircuitBreaker::new(BreakerConfig::new(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        b.set_cluster_hooks(
            None,
            Some(Arc::new(move |_: &str| {
                c.fetch_add(1, Ordering::SeqCst);
            })),
        );
        let providers = std::collections::HashSet::from(["p_cluster_only".to_string()]);
        b.apply_cluster_dead(&providers);
        let out = b.force_revive("p_cluster_only");
        assert!(out.was_cluster_dead);
        assert!(!out.was_local_dead);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "vote withdrawal must fire");
        assert!(!b.is_dead("p_cluster_only"));
    }

    #[test]
    fn breaker_gauges_return_to_zero_on_every_removal_path() {
        let _ = crate::admin::metrics::render();
        let b = CircuitBreaker::new(BreakerConfig::new(1));

        b.on_pair_failure("p_gauge_pair", "m1");
        assert_eq!(
            crate::admin::metrics::breaker_pair_dead_value("p_gauge_pair", "m1"),
            1
        );
        assert_eq!(crate::admin::metrics::breaker_dead_value("p_gauge_pair"), 1);
        b.on_success_for("p_gauge_pair", "m1");
        assert_eq!(
            crate::admin::metrics::breaker_pair_dead_value("p_gauge_pair", "m1"),
            0
        );
        assert_eq!(crate::admin::metrics::breaker_dead_value("p_gauge_pair"), 0);

        b.on_failure("p_gauge_host");
        assert_eq!(crate::admin::metrics::breaker_dead_value("p_gauge_host"), 1);
        b.on_success("p_gauge_host");
        assert_eq!(crate::admin::metrics::breaker_dead_value("p_gauge_host"), 0);

        b.apply_cluster_dead(&std::collections::HashSet::from([
            "p_gauge_cluster".to_string()
        ]));
        assert_eq!(
            crate::admin::metrics::breaker_dead_value("p_gauge_cluster"),
            1
        );
        b.apply_cluster_dead(&std::collections::HashSet::new());
        assert_eq!(
            crate::admin::metrics::breaker_dead_value("p_gauge_cluster"),
            0
        );
    }

    #[test]
    fn host_success_revives_host_only_and_preserves_pairs() {
        let b = CircuitBreaker::new(BreakerConfig::new(1));
        b.on_failure("p1");
        b.on_pair_failure("p1", "m1");
        assert_eq!(b.dead_tier("p1", "m1"), Some(DeadTier::Host));
        b.on_host_success("p1");
        assert_eq!(b.dead_tier("p1", "m1"), Some(DeadTier::Pair));

        // The legacy alias is host-only too: an unauthenticated probe must
        // never wipe pair state.
        b.on_failure("p1");
        b.on_success("p1");
        assert_eq!(b.dead_tier("p1", "m1"), Some(DeadTier::Pair));
    }

    #[test]
    fn pair_canary_requires_cooldown_and_is_single_flight() {
        let b = CircuitBreaker::new(BreakerConfig::new(1))
            .with_canary_tuning(Duration::from_millis(30), Duration::from_millis(60));
        b.on_pair_failure("p1", "m1");
        assert!(!b.canary_take_pair("p1", "m1"), "cool-down not reached");
        std::thread::sleep(Duration::from_millis(40));
        assert!(b.canary_take_pair("p1", "m1"), "one token after cool-down");
        assert!(
            !b.canary_take_pair("p1", "m1"),
            "second request inside interval gets no token"
        );
        std::thread::sleep(Duration::from_millis(70));
        assert!(
            b.canary_take_pair("p1", "m1"),
            "interval elapsed ⇒ next canary"
        );
    }

    #[test]
    fn pair_success_revives_only_that_pair_and_clears_its_timings() {
        let b = CircuitBreaker::new(BreakerConfig::new(1))
            .with_canary_tuning(Duration::ZERO, Duration::ZERO);
        b.on_pair_failure("p1", "m1");
        b.on_pair_failure("p1", "m2");
        b.on_success_for("p1", "m1");
        assert_eq!(b.dead_tier("p1", "m1"), None);
        assert_eq!(b.dead_tier("p1", "m2"), Some(DeadTier::Pair));
        assert!(
            !b.canary_take_pair("p1", "m1"),
            "revived pair is no longer canary-eligible"
        );
        assert!(b.canary_take_pair("p1", "m2"), "sibling keeps its own slot");
    }

    #[test]
    fn force_revive_clears_canary_and_trip_timings() {
        let b = CircuitBreaker::new(BreakerConfig::new(1))
            .with_canary_tuning(Duration::ZERO, Duration::ZERO);
        b.on_pair_failure("p1", "m1");
        assert!(b.canary_take_pair("p1", "m1"));
        let out = b.force_revive_local("p1");
        assert!(out.was_pair_dead);
        assert!(!b.canary_take_pair("p1", "m1"));
        assert_eq!(b.dead_tier("p1", "m1"), None);
    }
}
