//! # Shared circuit breaker (cluster P4)
//!
//! Every node keeps its local trip logic (own consecutive failures — its own
//! network problems surface fastest locally) but **announces** trips to the
//! cluster and **converges** on a shared dead-set:
//!
//! - `vote_dead(p)`: Lua `SADD` this node's vote + add `p` to the index +
//!   `PEXPIRE` the vote (30 s). Votes are **heartbeats**: the sync task
//!   re-votes while this node still considers `p` dead, so a vote lapses
//!   automatically (TTL) when the node stops believing it;
//! - `vote_alive(p)`: remove this node's vote (local probe / success);
//! - `publish_reset(p)` / `sync()`: a bounded reset tombstone lets an admin
//!   reset converge cluster-wide. Sync applies an unseen token once
//!   (`force_revive_local` + withdraw this node's vote), then heartbeats, then
//!   reads the vote index and applies the cluster view. A genuine new trip after
//!   the reset re-votes normally.
//!
//! **Keys** (same `{br}` hash tag → one slot): `hydra:{br}:dead:{p}` (host vote
//! set), `hydra:{br}:alldead` (host index), `hydra:{br}:v2:resets` (reset
//! index) and `hydra:{br}:v2:reset:{p}` (reset token, TTL 60 s). Single-key
//! ops; no SCAN. The legacy host vote keys are deliberately shared with older
//! nodes: a v1 provider-level vote means host-dead, which is the same meaning
//! new nodes assign.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use fred::clients::Pool;
use fred::prelude::*;

use crate::proxy::breaker_wrap::CircuitBreaker;
use crate::redis::RedisError;

/// Vote set key: `hydra:{br}:dead:{provider}` → set of voting node ids.
pub fn vote_key(provider: &str) -> String {
    format!("hydra:{{br}}:dead:{provider}")
}

/// Index set key: providers with ≥1 live vote.
pub const ALL_DEAD_KEY: &str = "hydra:{br}:alldead";

/// Reset tombstone index: providers with an active operator reset.
pub const RESET_INDEX_KEY: &str = "hydra:{br}:v2:resets";

/// Reset tombstone key for one provider: value is the publisher's unique
/// token, so every node applies a reset once and a later reset is new.
pub fn reset_key(provider: &str) -> String {
    format!("hydra:{{br}}:v2:reset:{provider}")
}

/// Vote TTL (ms): the sync task re-votes while the provider stays dead, so a
/// vote lapses 30 s after a node stops believing the provider is dead.
const VOTE_TTL_MS: u64 = 30_000;

/// Reset tombstone TTL (ms). Longer than a vote TTL so every node has a full
/// sync window to observe it; bounded so it cannot suppress a legitimate
/// re-trip forever.
const RESET_TTL_MS: u64 = 60_000;

/// Cluster-wide breaker coordination (votes + sync).
#[derive(Clone)]
pub struct SharedBreaker {
    pool: Pool,
    node_id: String,
    breaker: Arc<CircuitBreaker>,
    /// Minimum live votes for a provider to be cluster-dead (default 1).
    quorum: usize,
    /// Reset tokens this node has already applied, per provider. A reset is
    /// applied once per token; the token memory is pruned when the tombstone
    /// disappears.
    applied_resets: Arc<DashMap<String, String>>,
}

impl SharedBreaker {
    #[must_use]
    pub fn new(pool: Pool, node_id: String, breaker: Arc<CircuitBreaker>, quorum: usize) -> Self {
        Self {
            pool,
            node_id,
            breaker,
            quorum: quorum.max(1),
            applied_resets: Arc::new(DashMap::new()),
        }
    }

    /// Vote `provider` dead on behalf of this node (idempotent; extends the
    /// vote TTL so repeated calls act as a heartbeat).
    ///
    /// Three single-key commands (each topology-safe): SADD vote, SADD index,
    /// PEXPIRE vote. Not atomic — a crash in between may leave an index entry
    /// with no live vote; `sync()`'s lazy cleanup removes it on the next tick.
    pub async fn vote_dead(&self, provider: &str) -> Result<(), RedisError> {
        let _: i64 = self.pool.sadd(vote_key(provider), &self.node_id).await?;
        let _: i64 = self.pool.sadd(ALL_DEAD_KEY, provider).await?;
        let _: i64 = self
            .pool
            .pexpire(vote_key(provider), VOTE_TTL_MS as i64, None)
            .await?;
        Ok(())
    }

    /// Withdraw this node's vote (local revive). The index cleans itself
    /// lazily: if the vote set is empty the provider's index entry expires
    /// with it (the sync only counts live votes, and an empty vote set is
    /// skipped there too).
    pub async fn vote_alive(&self, provider: &str) -> Result<(), RedisError> {
        let _: i64 = self.pool.srem(vote_key(provider), &self.node_id).await?;
        Ok(())
    }

    /// One sync tick: (a) apply operator-reset tombstones and withdraw this
    /// node's vote; (b) re-vote (heartbeat) for providers still locally dead;
    /// (c) read cluster votes and apply the quorum view.
    ///
    /// Ordering matters: a reset applied in (a) clears local dead before (b),
    /// so this node does not immediately re-vote the provider it just reset.
    /// A later genuine failure can re-trip and re-vote normally — the reset is
    /// a clear, not a suppression window.
    pub async fn sync(&self) -> Result<(), RedisError> {
        let reset_index: Vec<String> = self.pool.smembers(RESET_INDEX_KEY).await?;
        for p in reset_index {
            let token: Option<String> = self.pool.get(reset_key(&p)).await?;
            match token {
                Some(token) => {
                    let already = self
                        .applied_resets
                        .get(&p)
                        .is_some_and(|v| v.value() == &token);
                    if !already {
                        let _ = self.breaker.force_revive_local(&p);
                        let _: i64 = self.pool.srem(vote_key(&p), &self.node_id).await?;
                        self.applied_resets.insert(p, token);
                    }
                }
                None => {
                    // Expired tombstone: lazily clean the index and forget the
                    // token so a future reset with a new token is applied.
                    let _: i64 = self.pool.srem(RESET_INDEX_KEY, &p).await?;
                    self.applied_resets.remove(&p);
                }
            }
        }
        for p in self.breaker.locally_dead_providers() {
            let _ = self.vote_dead(&p).await; // heartbeat; failures are tolerated
        }
        let index: Vec<String> = self.pool.smembers(ALL_DEAD_KEY).await?;
        let mut cluster_dead = HashSet::new();
        for p in index {
            let votes: Vec<String> = self.pool.smembers(vote_key(&p)).await?;
            if votes.len() >= self.quorum {
                cluster_dead.insert(p);
            } else if votes.is_empty() {
                // Lazy cleanup: an index entry with no live votes (crash
                // between the SADDs, or all votes expired) is stale.
                let _: i64 = self.pool.srem(ALL_DEAD_KEY, &p).await?;
            }
        }
        self.breaker.apply_cluster_dead(&cluster_dead);
        Ok(())
    }
}

/// Publish a cluster-wide operator reset tombstone for `provider`.
///
/// Any node syncing this key applies the reset once (clears local host/pair
/// state and withdraws its vote). The tombstone is bounded by `RESET_TTL_MS`
/// and does not suppress a legitimate new trip after the reset.
///
/// # Errors
/// A Redis command failure; the caller may still keep its LOCAL reset.
pub async fn publish_reset(pool: &Pool, node_id: &str, provider: &str) -> Result<(), RedisError> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let token = format!("{node_id}:{nanos:x}:{:x}", rand::random::<u64>());
    // SET the token BEFORE adding it to the index. If a peer syncs between the
    // two commands it must never see an index entry whose token is still absent
    // (that looks like an expired tombstone and the peer would SREM the index
    // just before the token lands, orphaning the reset). A crash between SET
    // and SADD leaves only a bounded, unindexed tombstone that expires.
    let _: () = pool
        .set(
            reset_key(provider),
            token,
            Some(Expiration::PX(RESET_TTL_MS as i64)),
            None,
            false,
        )
        .await?;
    let _: i64 = pool.sadd(RESET_INDEX_KEY, provider).await?;
    Ok(())
}

/// Spawn the periodic breaker sync (1 s default interval).
pub fn spawn_breaker_sync(shared: Arc<SharedBreaker>, interval: Duration) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if let Err(e) = shared.sync().await {
                tracing::warn!(error = %e, "breaker sync failed; local view retained");
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Tests against the in-process Redis double
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use hydra_core::breaker::BreakerConfig;

    /// A REAL Redis on its own database (dev-plan 铁律 2: no in-process mock).
    async fn pool() -> Pool {
        crate::redis::test_redis::isolated_pool().await
    }

    #[tokio::test]
    async fn vote_propagates_via_sync() {
        let pool = pool().await;
        // Node A trips locally and votes; node B (separate breaker, SAME
        // Redis) converges on the shared dead-set via sync.
        let breaker_a = Arc::new(CircuitBreaker::new(BreakerConfig::new(1)));
        let breaker_b = Arc::new(CircuitBreaker::new(BreakerConfig::new(1)));
        let a = SharedBreaker::new(pool.clone(), "a".into(), breaker_a.clone(), 1);
        let b = SharedBreaker::new(pool.clone(), "b".into(), breaker_b.clone(), 1);

        breaker_a.on_failure("p1"); // trips locally
        a.vote_dead("p1").await.expect("vote");

        // B has not tripped locally but the cluster view excludes p1.
        b.sync().await.expect("sync");
        assert!(breaker_b.is_dead("p1"), "cluster vote excludes p1 on B");

        // A revives (probe success) and withdraws its vote; B converges back.
        breaker_a.on_success("p1");
        a.vote_alive("p1").await.expect("unvote");
        b.sync().await.expect("sync2");
        assert!(
            !breaker_b.is_dead("p1"),
            "vote withdrawn → p1 live again on B"
        );
    }

    #[tokio::test]
    async fn quorum_requires_enough_votes() {
        let pool = pool().await;
        let breaker = Arc::new(CircuitBreaker::new(BreakerConfig::new(1)));
        let b = SharedBreaker::new(pool.clone(), "b".into(), breaker.clone(), 2);

        // One node votes → below quorum 2 → NOT cluster-dead.
        SharedBreaker::new(
            pool.clone(),
            "a".into(),
            Arc::new(CircuitBreaker::new(BreakerConfig::new(1))),
            2,
        )
        .vote_dead("p1")
        .await
        .expect("vote a");
        b.sync().await.expect("sync");
        assert!(!breaker.is_dead("p1"), "single vote below quorum 2");

        // Second node votes → quorum met.
        SharedBreaker::new(
            pool.clone(),
            "c".into(),
            Arc::new(CircuitBreaker::new(BreakerConfig::new(1))),
            2,
        )
        .vote_dead("p1")
        .await
        .expect("vote c");
        b.sync().await.expect("sync2");
        assert!(breaker.is_dead("p1"), "two votes meet quorum 2");
    }

    #[tokio::test]
    async fn reset_tombstone_clears_peer_and_stops_revote() {
        let pool = pool().await;
        let breaker_a = Arc::new(CircuitBreaker::new(BreakerConfig::new(1)));
        let breaker_b = Arc::new(CircuitBreaker::new(BreakerConfig::new(1)));
        let a = SharedBreaker::new(pool.clone(), "a".into(), breaker_a.clone(), 1);
        let b = SharedBreaker::new(pool.clone(), "b".into(), breaker_b.clone(), 1);

        breaker_a.on_failure("p_reset");
        breaker_b.on_failure("p_reset");
        a.vote_dead("p_reset").await.expect("vote a");
        b.vote_dead("p_reset").await.expect("vote b");
        b.sync().await.expect("sync before reset");
        assert!(breaker_b.is_dead("p_reset"));

        publish_reset(&pool, "a", "p_reset")
            .await
            .expect("publish reset");
        // The admin reset also clears the local node immediately.
        breaker_a.force_revive_local("p_reset");
        a.vote_alive("p_reset").await.expect("withdraw a");

        b.sync().await.expect("sync reset");
        assert!(
            !breaker_b.is_dead("p_reset"),
            "B applies the reset and withdraws its vote"
        );
        a.sync().await.expect("sync a");
        assert!(
            !breaker_a.is_dead("p_reset"),
            "the resetting node converges too"
        );
    }

    #[tokio::test]
    async fn reset_is_bounded_and_a_new_trip_revotes() {
        let pool = pool().await;
        let breaker_a = Arc::new(CircuitBreaker::new(BreakerConfig::new(1)));
        let breaker_b = Arc::new(CircuitBreaker::new(BreakerConfig::new(1)));
        let a = SharedBreaker::new(pool.clone(), "a".into(), breaker_a.clone(), 1);
        let b = SharedBreaker::new(pool.clone(), "b".into(), breaker_b.clone(), 1);

        breaker_b.on_failure("p_retrip");
        b.vote_dead("p_retrip").await.expect("vote");
        publish_reset(&pool, "a", "p_retrip").await.expect("reset");
        b.sync().await.expect("apply reset");
        assert!(!breaker_b.is_dead("p_retrip"));

        // A genuine new failure after the reset must re-trip and re-vote; the
        // tombstone is a clear, not a suppression window.
        breaker_b.on_failure("p_retrip");
        b.sync().await.expect("re-vote");
        a.sync().await.expect("converge");
        assert!(
            breaker_a.is_dead("p_retrip"),
            "new trip after reset is visible to peers"
        );
    }
}
