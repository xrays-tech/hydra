//! `AdminService` — a Pingora `ServeHttp` app exposing the management REST API
//! + self-hosted `/metrics` (design §13, §17) and the embedded `/admin/*` UI
//! (design §14). Runs as a second `Service` on its own plain-TCP port
//! (`[admin] addr`), sharing the same Tokio runtime as the proxy (design §13.1
//! — no axum, no second runtime).
//!
//! ## Architecture
//!
//! - **Lightweight router**: method + path-segment match, no framework. All
//!   `/api/v1/*` routes are admin-token-gated (design §13.3); `/metrics` is
//!   served from the prometheus default registry; `/admin/*` serves the
//!   embedded static UI **without** the token gate (the HTML/CSS/JS have no
//!   secrets — `app.js` collects the admin token and attaches
//!   `Authorization: Bearer` on every `/api/v1/*` fetch).
//! - **No internal mocking**: every handler drives the real `db::repo`,
//!   `ConfigStore`, `AuthChecker`, `CircuitBreaker` and `HydraCertStore`.
//! - **Write-after consistency**: every successful config write calls a
//!   `ConfigStore` reload entry point (design §13.2). The reload lock lives in
//!   the store; the admin route holds it across the DB write + reload for
//!   mutations and calls the locked entry point. Cert re-resolution is no longer
//!   the admin service's job: the cert store follows every config snapshot swap
//!   through the `ConfigStore` snapshot-change hook registered in `main`
//!   (design §12.1 / W4b).
//! - **Database-authoritative writes**: every admin mutation writes the shared
//!   relational database directly. There is no leader, lease or forwarding path.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::db::{AdminAudit, Pool};
use async_trait::async_trait;
use pingora_core::apps::http_app::ServeHttp;
use pingora_core::protocols::http::ServerSession;
use tracing::warn;

use crate::crypto::KeyProvider;
use crate::proxy::admission::AdmissionControl;
use crate::proxy::breaker_wrap::CircuitBreaker;
use crate::store::{ConfigStore, ReloadGuard};

/// Everything a mutation handler needs from the router: the reload guard the
/// router holds across the DB write + reload, and the request's trace id.
///
/// The guard is built ONCE per mutation by the router. Handlers pass this one
/// value through instead of threading `Option<&ReloadGuard>` and `trace_id`
/// separately, so a write handler cannot accidentally reload without the guard
/// or answer an error with the wrong trace id.
pub(crate) struct WriteCtx<'a> {
    pub(crate) guard: Option<&'a ReloadGuard<'a>>,
    pub(crate) trace_id: &'a str,
}

pub mod cluster_api;
pub mod handlers;
pub mod metrics;
mod static_files;
// Re-export the metrics module publicly so the proxy / breaker / tls can reach
// the `record_*` call-sites and the `/metrics` renderer.
pub use metrics as metrics_export;

use handlers::Resp;

/// Shared state for the admin service (design §13.1: a subset of `AppState`).
/// Cheap to `Arc`-clone so tests can inspect it after requests.
/// Per-IP budget for FAILED admin-token attempts, per minute
/// (`HYDRA_ADMIN_AUTH_FAIL_LIMIT_PER_MIN`, default 10; `0`/garbage falls back).
///
/// The admin token is the single secret gating every tenant/provider/api-key
/// mutation, and the tenant-plane gate next door has had a per-IP failure budget
/// since 2026-09-17 — the admin gate had none, so a brute-force run was neither
/// slowed down, nor counted, nor logged above `debug!` (which the shipped
/// `RUST_LOG=info` filters out).
fn admin_auth_fail_limit_per_min_from_env() -> u32 {
    std::env::var("HYDRA_ADMIN_AUTH_FAIL_LIMIT_PER_MIN")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(10)
}

/// The peer address of an admin request, with the PORT DROPPED: every request
/// arrives on a new ephemeral port, so keying a failure budget on the full socket
/// address would give each connection its own bucket and the limit would never
/// trip (the same trap the tenant-plane limiter documents).
///
/// `X-Forwarded-For` is deliberately NOT consulted: it is caller-controlled, and
/// honouring it here would let an attacker rotate buckets to brute-force the one
/// token that gates every provider key. The conservative direction is a shared
/// bucket behind a load balancer.
fn peer_ip(session: &ServerSession) -> String {
    match session.client_addr() {
        Some(a) => match a.as_inet() {
            Some(s) => throttle_bucket(s.ip()),
            None => a.to_string(),
        },
        // An in-process harness (or a unix peer) has no IP: one shared bucket.
        None => "unknown".to_string(),
    }
}

/// True for the (path, method) pairs the admin router audits as mutation
/// attempts.
///
/// `/metrics` is deliberately excluded: it is an observability endpoint, not an
/// `/api/v1/*` mutation, and the method-strictness guard answers a non-GET/HEAD
/// with `405` rather than treating it as a mutation attempt to record.
fn is_audited_method(path: &str, method: &str) -> bool {
    path != "/metrics" && matches!(method, "POST" | "PUT" | "DELETE" | "PATCH")
}

/// The first `/api/v1/<segment>` path segment, for the audit row's optional
/// `entity_type`. `None` for `/metrics` or a path outside the API prefix.
fn audit_entity_type(path: &str) -> Option<&str> {
    path.strip_prefix("/api/v1/")
        .and_then(|rest| rest.split('/').next())
        .filter(|segment| !segment.is_empty())
}

/// Log the FIRST admin-audit insert failure only; the metric carries the rate.
///
/// A broken audit schema would otherwise log on every mutation, drowning the
/// alertable counter. The process-wide latch is deliberately one-way: recovery
/// is visible in `hydra_admin_audit_write_total{result="ok"}`.
fn note_admin_audit_failure(error: &sqlx::Error) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        tracing::error!(
            target: "hydra::admin",
            error = %error,
            "admin_audit insert failed: audit trail is DEGRADED, but mutation responses are unaffected (see hydra_admin_audit_write_total)"
        );
    }
}

/// Insert one audit row **best-effort**: never returns an error to a caller and
/// never changes a mutation response.
///
/// Shared by the admin router and the tenant self-service API so both surfaces
/// have exactly one degradation contract:
///
/// * `hydra_admin_audit_write_total{result}` counts every outcome;
/// * only the FIRST failure per process is logged (`note_admin_audit_failure`),
///   because a broken schema would otherwise log once per request and drown the
///   alertable counter.
///
/// `pub(crate)` so `tenant_api` (also gated on `proxy`) can reuse it without
/// reaching into `AdminService`.
pub(crate) async fn record_admin_audit(pool: &Pool, entry: &AdminAudit<'_>) {
    match crate::db::insert_admin_audit(pool, entry).await {
        Ok(()) => crate::admin::metrics::record_admin_audit_write("ok"),
        Err(error) => {
            crate::admin::metrics::record_admin_audit_write("error");
            note_admin_audit_failure(&error);
        }
    }
}

/// The failure-budget bucket for one peer address.
///
/// IPv6 is folded to its /64: a single client is normally delegated a /64 and
/// holds 2^64 addresses inside it, so keying the budget on the full address let
/// it rotate buckets and multiply its budget by 2^64 — the budget became
/// decorative against the exact attacker it exists for. Folding at /64 throttles
/// the whole customer instead (the conservative direction: a shared bucket can
/// only throttle sooner).
///
/// An IPv4-MAPPED IPv6 address (`::ffff:a.b.c.d`, what a dual-stack listener
/// reports for IPv4 peers) must be unwrapped FIRST — otherwise every IPv4 client
/// on the machine folds into the single `::/64` bucket and ten bad tokens from
/// one of them would throttle all of them.
fn throttle_bucket(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let mut seg = v6.segments();
                for s in seg.iter_mut().skip(4) {
                    *s = 0;
                }
                std::net::Ipv6Addr::from(seg).to_string()
            }
        },
    }
}

impl AdminService {
    /// Count, throttle and answer a FAILED credential check on one of this port's
    /// two gates.
    ///
    /// The two gates differ ONLY in the token they compare and the message they
    /// answer with, so the bookkeeping lives in one place. It did not, once: the
    /// cluster-token gate compared its token and returned 401 with NO counter, NO
    /// throttle and NO log line while guarding the control plane (fleet config
    /// snapshots, cross-tenant sub-tenant/route writes) — one secret, unlimited
    /// free guesses, and nothing in the metrics or the logs to notice it with.
    ///
    /// `gate` qualifies every signal (`admin_denied` / `cluster_throttled` / …) so
    /// either gate can be alerted on independently.
    ///
    /// The peer budget is SHARED between the two gates — one key, one window. A
    /// peer that burns attempts on one token has spent them on this port, which
    /// can only throttle sooner, never later. The budget is never consulted for a
    /// SUCCESSFUL check (callers reach here only after a failed comparison), so
    /// this cannot lock an operator out of their own gateway. It is a per-process
    /// counter (`tenant_api::throttle`), so N reachable admin ports still mean N
    /// times the budget: a speed bump, not a cluster-wide quota.
    fn refuse_bad_credential(
        &self,
        session: &ServerSession,
        path: &str,
        trace_id: &str,
        gate: &str,
        message: &str,
    ) -> http::Response<Vec<u8>> {
        let key = peer_ip(session);
        let now = std::time::Instant::now();
        let window = std::time::Duration::from_secs(60);
        if !self
            .state
            .auth_fail_throttle
            .allow(&key, self.state.auth_fail_per_min, window, now)
        {
            let label = format!("{gate}_throttled");
            crate::admin::metrics::record_admin_auth_failure(&label);
            let retry_after = self
                .state
                .auth_fail_throttle
                .retry_after_secs(&key, window, now);
            warn!(
                target: "hydra::admin",
                gate = %gate,
                path = %path,
                peer = %key,
                "failed credential attempts from this peer exceed \
                 HYDRA_ADMIN_AUTH_FAIL_LIMIT_PER_MIN; answering 429"
            );
            return handlers::err_json_throttled(
                429,
                "too_many_failed_attempts",
                "too many failed attempts from this address",
                retry_after,
                trace_id,
            );
        }
        let label = format!("{gate}_denied");
        crate::admin::metrics::record_admin_auth_failure(&label);
        warn!(
            target: "hydra::admin",
            gate = %gate,
            path = %path,
            peer = %key,
            "credential denied (bad or missing token)"
        );
        handlers::err_json(401, "unauthorized", message, trace_id)
    }
}

pub struct AdminState {
    /// The node's relational-database pool (PostgreSQL or MySQL). Not an `Option`: every node has
    /// one (ADR-0001 D-2 retired the `edge` role that used to be the `None` case), so the `/health`
    /// probe and `db()` no longer have a
    /// "no local database" answer to give — `/health` no longer reports `db: "n/a"` and `db()` no
    /// longer carries an `expect` that could only fire on a node that cannot exist.
    pub pool: Pool,
    pub store: ConfigStore,
    pub breaker: Arc<CircuitBreaker>,
    /// Master-key provider for sealing/opening provider upstream api-keys
    /// (design §16.2). Every `db::insert/get/list_provider_key[s]` call threads
    /// `key_provider.as_ref()` through the encrypt-on-write / decrypt-on-read
    /// boundary.
    pub key_provider: Arc<dyn KeyProvider>,
    /// Single admin bearer token (design §13.3). Read once at startup from
    /// `HYDRA_ADMIN_TOKEN` (in `main`); held here so there is no per-request env
    /// read (avoids races under parallel tests). `None` ⇒ fail-closed (deny all).
    pub admin_token: Option<String>,
    /// Shared admission controller (design §3 / §13.2). Cloned from the same
    /// `Arc<DashMap>` backing the proxy's `AppState.admission` — the
    /// `GET /api/v1/concurrency` endpoint reads live gate state from here.
    pub admission: AdmissionControl,
    /// The default concurrency policy (from `ProxyConfig`), needed to resolve a
    /// provider's CONFIGURED limits the same way the request path does
    /// (`hydra_core::config::resolve_policy`) so `GET /api/v1/concurrency` can report
    /// configured-vs-enforced and flag a change that needs a restart (plan §2bi / D-14).
    /// Injected via [`Self::with_default_concurrency_policy`]; the zero default keeps
    /// every existing call site behaving exactly as before, and it IS the value the
    /// request path uses: `ProxyConfig::default().default_concurrency_policy` is a
    /// compile-time constant with no environment reader (`main.rs` builds `ProxyConfig`
    /// as three env-driven timeouts plus `..Default::default()`), so there is nothing to
    /// thread through. If that ever gains an env knob, wire the real value here — a unit
    /// test in `admin/mod.rs` asserts the two defaults still agree.
    pub default_concurrency_policy: hydra_core::config::ConcurrencyPolicy,

    /// This node's role, reported by `GET /api/v1/cluster/status`. `All` for
    /// a single-node deployment and `Cluster` when a Redis data plane is
    /// configured. Injected by `main` via [`Self::with_cluster_identity`].
    pub role: crate::cluster::NodeRole,
    /// This node's identity, reported by `GET /api/v1/cluster/status`.
    pub node_id: String,
    /// Per-IP budget for FAILED admin-token attempts (fixed window, in-process).
    /// Keyed on the PEER address only — `X-Forwarded-For` is deliberately not
    /// consulted here, so a spoofing client cannot rotate buckets; behind a load
    /// balancer every admin caller shares the LB's bucket, which can only
    /// throttle more, never less.
    pub auth_fail_throttle: Arc<crate::tenant_api::throttle::Throttle>,
    /// See [`admin_auth_fail_limit_per_min_from_env`].
    pub auth_fail_per_min: u32,
    /// Invalidation-stream publisher (cluster P4): publishes cache invalidations
    /// cluster-wide instead of only affecting local state. `None` off-cluster /
    /// on the single-node build.
    #[cfg(feature = "cluster-redis")]
    pub invalidation: Option<crate::cluster::events::InvalidationStream>,
    /// Placeholder so single-node builds keep a uniform shape.
    #[cfg(not(feature = "cluster-redis"))]
    #[allow(dead_code)]
    pub invalidation: Option<()>,
    /// The shared cluster Redis backend, for the bounded `redis_reachable`
    /// probe in `GET /api/v1/cluster/status`. `main` injects the SAME backend
    /// the rest of the node uses (one pool, one command timeout), not a second
    /// probe client. `None` on a single-node build.
    #[cfg(feature = "cluster-redis")]
    pub redis: Option<Arc<crate::redis::RedisBackend>>,
    /// The ids of the LIVE data-plane nodes, or `None` when this process did
    /// not inject them. Used by invalidation/fleet reporting to WAIT for the
    /// fleet to confirm an invalidation instead of reporting a boolean that
    /// could not be false.
    ///
    /// A closure rather than the registry itself, for the same reason
    /// `tenant_api::TenantApiConfig::live_nodes` is one: reading the registry is
    /// async, the handler is not, and a dead row must not hold a decision
    /// hostage. `main` injects the SAME refreshed view it gives the tenant API,
    /// so the operator's report and a tenant's report cannot disagree.
    #[cfg(feature = "cluster-redis")]
    pub live_nodes: Option<Arc<dyn Fn() -> Vec<String> + Send + Sync>>,
    /// How long invalidation/fleet reporting waits for confirmation.
    #[cfg(feature = "cluster-redis")]
    pub converge_timeout: std::time::Duration,
}

/// The default admission policy the concurrency endpoint resolves providers against.
///
/// It must equal `ProxyConfig::default().default_concurrency_policy` — the value the
/// REQUEST path uses when a provider sets no limits (all-zero = passthrough, no gate).
/// `ProxyConfig` builds that field with no environment reader, so the constant is the
/// single authority for both sides today; the unit test below fails if they ever drift.
pub const DEFAULT_CONCURRENCY_POLICY: hydra_core::config::ConcurrencyPolicy =
    hydra_core::config::ConcurrencyPolicy {
        max_concurrency: 0,
        max_queue_depth: 0,
        queue_wait_timeout_ms: 0,
    };

impl AdminState {
    /// Build admin state from the shared components. Cert re-resolution is not
    /// wired here: `ConfigStore`'s snapshot-change hook notifies the cert store
    /// after every swap (see the module docs).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pool: Pool,
        store: ConfigStore,
        breaker: Arc<CircuitBreaker>,
        key_provider: Arc<dyn KeyProvider>,
        admin_token: Option<String>,
        admission: AdmissionControl,
    ) -> Self {
        Self {
            pool,
            store,
            breaker,
            key_provider,
            admin_token,
            admission,
            default_concurrency_policy: DEFAULT_CONCURRENCY_POLICY,
            role: crate::cluster::NodeRole::All,
            node_id: String::new(),
            auth_fail_throttle: Arc::new(crate::tenant_api::throttle::Throttle::new()),
            auth_fail_per_min: admin_auth_fail_limit_per_min_from_env(),
            #[cfg(feature = "cluster-redis")]
            invalidation: None,
            #[cfg(not(feature = "cluster-redis"))]
            invalidation: None,
            #[cfg(feature = "cluster-redis")]
            redis: None,
            #[cfg(feature = "cluster-redis")]
            live_nodes: None,
            #[cfg(feature = "cluster-redis")]
            converge_timeout: std::time::Duration::from_millis(2_000),
        }
    }

    /// Inject this node's role and identity for `GET /api/v1/cluster/status`.
    #[must_use]
    pub fn with_cluster_identity(
        mut self,
        node_id: String,
        role: crate::cluster::NodeRole,
    ) -> Self {
        self.node_id = node_id;
        self.role = role;
        self
    }

    /// Inject the shared Redis backend used by `GET /api/v1/cluster/status`.
    ///
    /// `main` passes the SAME backend the data plane uses, so the status probe
    /// shares its pool and command timeout. A single-node build has no such
    /// backend and keeps the default `None`.
    #[cfg(feature = "cluster-redis")]
    #[must_use]
    pub fn with_redis_backend(mut self, redis: Option<Arc<crate::redis::RedisBackend>>) -> Self {
        self.redis = redis;
        self
    }

    /// Inject the live-node view and the convergence budget for the admin
    /// service's fleet-confirmed writes (cluster mode).
    #[cfg(feature = "cluster-redis")]
    #[must_use]
    pub fn with_fleet(
        mut self,
        live_nodes: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        converge_timeout: std::time::Duration,
    ) -> Self {
        self.live_nodes = Some(live_nodes);
        self.converge_timeout = converge_timeout;
        self
    }

    /// Inject the default concurrency policy so the concurrency endpoint can resolve a
    /// provider's configured limits exactly as the request path does (plan §2bi / D-14).
    #[must_use]
    pub fn with_default_concurrency_policy(
        mut self,
        policy: hydra_core::config::ConcurrencyPolicy,
    ) -> Self {
        self.default_concurrency_policy = policy;
        self
    }

    /// The node's relational-database pool, for the CRUD handlers.
    #[must_use]
    pub fn db(&self) -> &Pool {
        &self.pool
    }
}

/// The Pingora `ServeHttp` app: dispatches admin requests after the token gate.
pub struct AdminService {
    state: Arc<AdminState>,
}

impl AdminService {
    /// Build with the shared admin state.
    #[must_use]
    pub fn new(state: Arc<AdminState>) -> Self {
        Self { state }
    }

    /// Minimum accepted length for `HYDRA_ADMIN_TOKEN`, enforced at startup.
    ///
    /// The token is one shared secret gating the entire admin API (tenant,
    /// model, provider and `provider-key` CRUD, i.e. every upstream api-key and
    /// the ability to rotate them) and the gate has no rate limit or lockout, so
    /// a short or human-chosen token is brute-forceable. `main` refuses to boot
    /// with one. Generate with `openssl rand -hex 32`.
    pub const MIN_ADMIN_TOKEN_LEN: usize = 16;

    #[must_use]
    pub fn token_from_env() -> Option<String> {
        std::env::var("HYDRA_ADMIN_TOKEN")
            .ok()
            .filter(|t| !t.is_empty())
    }

    /// Extract the `Authorization: Bearer <token>` value, if present.
    fn bearer_token(session: &ServerSession) -> Option<&str> {
        session
            .req_header()
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| {
                s.strip_prefix("Bearer ")
                    .or_else(|| s.strip_prefix("bearer "))
            })
    }

    /// Token gate (design §13.3): require `Authorization: Bearer <token>` to
    /// match the configured token. Fail-closed when no token is configured.
    fn check_auth(&self, session: &ServerSession) -> bool {
        let Some(token) = &self.state.admin_token else {
            return false;
        };
        // Constant-time, like the cluster-token gate below and the tenant
        // access-token path in handlers: == on &str stops at the first
        // differing byte, which is a (weak, remote, no-lockout) timing oracle
        // over the admin token. Audit section 4.
        match Self::bearer_token(session) {
            Some(presented) => handlers::constant_time_eq(presented, token),
            None => false,
        }
    }

    /// The lightweight router (method + path-segment match, design §13.1).
    /// Every non-`/metrics` route is under `/api/v1/`.
    ///
    /// Audits every AUTHENTICATED mutation attempt after the handler returns.
    /// Best-effort: the handler's response is authoritative and is never changed
    /// by an audit failure (see [`Self::write_admin_audit`]).
    async fn route(
        &self,
        method: &str,
        path: &str,
        query: Option<&str>,
        session: &mut ServerSession,
        trace_id: &str,
    ) -> Resp {
        let response = self
            .route_inner(method, path, query, session, trace_id)
            .await;
        if is_audited_method(path, method) {
            self.write_admin_audit(method, path, trace_id).await;
        }
        response
    }

    /// Append exactly one redacted audit row for a mutation attempt.
    ///
    /// Deliberately pool-level and best-effort, NOT part of the config-write
    /// transaction: an audit-schema problem must not roll back or fail the
    /// mutation. The first failure logs once per process (the metric is the
    /// durable signal, so a broken audit table cannot spam every request).
    async fn write_admin_audit(&self, method: &str, path: &str, trace_id: &str) {
        let action = method.to_ascii_lowercase();
        let entry = AdminAudit {
            actor: "admin",
            action: &action,
            method,
            path,
            entity_type: audit_entity_type(path),
            request_id: Some(trace_id),
            tenant_id: None,
        };
        record_admin_audit(self.state.db(), &entry).await;
    }

    async fn route_inner(
        &self,
        method: &str,
        path: &str,
        query: Option<&str>,
        session: &mut ServerSession,
        trace_id: &str,
    ) -> Resp {
        // /metrics — self-hosted exposition (§17). GET and HEAD only: a HEAD is
        // answered with the GET `Content-Length` and an EMPTY body, and any other
        // method is a `405` (the route is observable, not a mutation surface, so
        // it is also excluded from the audit wrapper in `route`).
        if path == "/metrics" {
            return match method {
                "GET" | "HEAD" => handlers::metrics_endpoint(&self.state, method),
                _ => handlers::err_json(
                    405,
                    "method_not_allowed",
                    "/metrics accepts GET and HEAD only",
                    trace_id,
                ),
            };
        }

        // ONE admin mutation at a time, from BEFORE the handler's DB write
        // through reload+publish. The (now-retired) replica materializer/GC used
        // the same lock; it remains because without it a reload that applies an
        // older snapshot can wipe a role/token/tenant that the handler already
        // committed but has not published (measured: 2000 role creates left 1808
        // rows).
        let _write_guard = if matches!(method, "POST" | "PUT" | "DELETE" | "PATCH") {
            Some(self.state.store.reload_guard().await)
        } else {
            None
        };
        // One packed context for every mutation-capable handler below: the
        // router holds the guard from BEFORE the DB write through reload+publish.
        let ctx = WriteCtx {
            guard: _write_guard.as_ref(),
            trace_id,
        };
        let Some(rest) = path.strip_prefix("/api/v1/") else {
            return handlers::err_json(404, "not_found", "unknown path", trace_id);
        };
        let parts: Vec<&str> = rest.split('/').collect();

        // System routes.
        if parts == ["health"] {
            return handlers::health(&self.state, trace_id).await;
        }
        if parts == ["reload"] && method == "POST" {
            // `?force=1` is a SAFETY-RELEVANT ops override, so it is PARSED as a
            // parameter, never substring-matched: `q.contains("force=1")` would
            // also fire on `?x=force=1` and on `?noforce=1`.
            let force = query
                .map(|q| {
                    q.split('&').any(|kv| {
                        let mut it = kv.splitn(2, '=');
                        matches!((it.next(), it.next()), (Some("force"), Some("1")))
                    })
                })
                .unwrap_or(false);
            return cluster_api::reload(&self.state, &ctx, force).await;
        }
        // Auth cache invalidation was HERE (`DELETE /api/v1/auth/cache`). It is retired with
        // the external auth-cache surface, so requests to that path now fall through to the
        // unknown-path 404 below.
        // Breaker inspect / reset.
        if parts == ["breaker"] && method == "GET" {
            return handlers::breaker_list(&self.state);
        }
        if parts.len() == 2 && parts[0] == "breaker" && method == "DELETE" {
            return handlers::breaker_reset(&self.state, parts[1]).await;
        }
        // Concurrency admission snapshot (design §10 / §13.2).
        if parts == ["concurrency"] && method == "GET" {
            return handlers::concurrency_collection(&self.state);
        }
        // Usage statistics (design §17): token totals + request counts by
        // tenant and by provider, for the Admin UI Stats page.
        if parts == ["stats", "usage"] && method == "GET" {
            return handlers::stats_usage();
        }
        // There is no internal control channel: config authority is the shared
        // database, so there is no snapshot to hand out and no internal write
        // face to authenticate. Such paths fall through to the unknown-path 404.
        // Cluster status: this node's role/identity and database health.
        if parts == ["cluster", "status"] && method == "GET" {
            return cluster_api::cluster_status(&self.state, trace_id).await;
        }
        // The tenant auth-url probe used to be served here. It was retired with
        // the external auth surface (T10 Stage B), and the stored tenant field went with it in Stage D.
        // Tenant model catalog (design-tenant-model-catalog §2.3, P1): GET
        // /api/v1/tenants/{tenant_id}/models — read-only aggregate over the
        // config snapshot (static full-set view with per-provider online
        // flags; see the handler). Registered BEFORE the parts.len() > 2
        // deep-path rejection below (this path is exactly 3 segments); GET
        // only — any other method falls through to the depth rejection.
        if method == "GET" && parts.len() == 3 && parts[0] == "tenants" && parts[2] == "models" {
            return handlers::tenant_model_catalog(&self.state, parts[1], trace_id).await;
        }
        // Tenant access tokens (plan §3.2 / T1 + T4a): MULTIPLE named tokens per
        // tenant, managed UNDER the tenant's OWN path —
        //   GET    /api/v1/tenants/{tenant_id}/access-tokens   (list; display atoms
        //         only, NEVER the hash or the plaintext)
        //   POST   /api/v1/tenants/{tenant_id}/access-tokens   (mint; plaintext ONCE)
        //   DELETE /api/v1/tenants/{tenant_id}/access-tokens/{token_id}
        // Registered BEFORE the `parts.len() > 2` rejection below, exactly like the
        // model-catalog path above (these paths are 3 and 4 segments). The handlers
        // decide the METHOD (list/create on the collection, delete on the item), so
        // an unsupported method answers 405 rather than 404; a 5th segment matches
        // NOTHING here and falls through to the unknown-path 404.
        if parts.len() >= 3
            && parts.len() <= 4
            && parts[0] == "tenants"
            && parts[2] == "access-tokens"
        {
            let tenant_id = parts[1].to_string();
            if parts.len() == 3 {
                return handlers::tenant_access_token_collection(
                    &self.state,
                    &ctx,
                    session,
                    method,
                    &tenant_id,
                )
                .await;
            }
            return handlers::tenant_access_token_item(
                &self.state,
                &ctx,
                method,
                &tenant_id,
                parts[3],
            )
            .await;
        }

        // REST CRUD resources.
        let resource = parts.first().copied().unwrap_or("");
        let id = parts.get(1).copied();
        // Bulk Global Role upsert: `/global-roles/bulk` would otherwise be read
        // as the item id `bulk` by the generic match below.
        if resource == "global-roles" && id == Some("bulk") && method == "PUT" {
            return handlers::global_role_bulk(&self.state, &ctx, session).await;
        }
        // Reject paths deeper than resource[/id].
        if parts.len() > 2 {
            return handlers::err_json(404, "not_found", "unknown path", trace_id);
        }
        let state = &self.state;
        match (resource, id) {
            ("providers", None) => {
                handlers::provider_collection(state, &ctx, session, method).await
            }
            ("providers", Some(id)) => {
                handlers::provider_item(state, &ctx, session, method, id).await
            }
            ("provider-models", None) => {
                handlers::provider_model_collection(state, &ctx, session, method).await
            }
            ("provider-models", Some(id)) => {
                handlers::provider_model_item(state, &ctx, session, method, id).await
            }
            ("provider-keys", None) => {
                handlers::provider_key_collection(state, &ctx, session, method, query).await
            }
            ("provider-keys", Some(id)) => {
                handlers::provider_key_item(state, &ctx, session, method, id).await
            }
            ("tenants", None) => handlers::tenant_collection(state, &ctx, session, method).await,
            ("tenants", Some(id)) => handlers::tenant_item(state, &ctx, session, method, id).await,
            ("tenant-providers", None) => {
                handlers::tenant_provider_collection(state, &ctx, session, method).await
            }
            ("tenant-providers", Some(id)) => {
                handlers::tenant_provider_item(state, &ctx, method, id).await
            }
            ("tenant-models", None) => {
                handlers::tenant_model_collection(state, &ctx, session, method).await
            }
            ("tenant-models", Some(id)) => {
                handlers::tenant_model_item(state, &ctx, method, id).await
            }
            ("limit-roles", None) => {
                handlers::limit_role_collection(state, &ctx, session, method).await
            }
            ("limit-roles", Some(id)) => {
                handlers::limit_role_item(state, &ctx, session, method, id).await
            }
            // Global Roles (plan §3.4): GET answers every rule incl. the DISABLED
            // ones, PUT create-or-replaces the rule AND its provider set in ONE
            // transaction, DELETE removes it (`ON DELETE CASCADE` drops the provider
            // child rows). See `handlers::global_role_collection` for the write order.
            ("global-roles", None) => {
                handlers::global_role_collection(state, &ctx, session, method).await
            }
            ("global-roles", Some(id)) => {
                handlers::global_role_item(state, &ctx, session, method, id).await
            }
            // The user hierarchy, READ (plan §3.5). The cascading global-role UI
            // needs to render `role → users → keys`, and without these three paths
            // it cannot tell a cascade that fired from one it merely expected.
            // READ-ONLY: the WRITE half of this surface is the tenant self-service
            // API, which carries the tenant's own scoping rules. `?tenant_id=`
            // filters node-wide rows down to one tenant; `user-api-keys` is ALWAYS
            // masked (no `key_hash`) — see `handlers::UserApiKeyView`.
            ("user-groups", None) => {
                handlers::user_group_collection(state, method, query, trace_id).await
            }
            ("users", None) => handlers::user_collection(state, method, query, trace_id).await,
            ("user-api-keys", None) => {
                handlers::user_api_key_collection(state, method, query, trace_id).await
            }
            _ => handlers::err_json(404, "not_found", "unknown path", trace_id),
        }
    }
}

/// Longest relayed trace id we accept. Local ids are ~30 chars; 64 leaves room
/// for a peer's own format without letting a caller push a novel into the logs.
const MAX_RELAYED_TRACE_ID: usize = 64;

/// The trace id a forwarding peer put in `x-hydra-trace-id`, if it is usable.
///
/// Shape-checked on purpose: the value is read before authentication and ends up
/// in operator-visible logs and response bodies, so only a short
/// `[A-Za-z0-9._:-]` token is accepted. Anything else (empty, oversized, spaces,
/// control characters, ANSI escapes) returns `None` and the caller mints a local
/// id instead. See the call site for why a valid one is adopted rather than
/// merely recorded.
fn relayed_trace_id(session: &ServerSession) -> Option<String> {
    let raw = session
        .req_header()
        .headers
        .get("x-hydra-trace-id")?
        .to_str()
        .ok()?;
    if raw.is_empty() || raw.len() > MAX_RELAYED_TRACE_ID {
        return None;
    }
    raw.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
        .then(|| raw.to_string())
}

#[async_trait]
impl ServeHttp for AdminService {
    async fn response(&self, session: &mut ServerSession) -> http::Response<Vec<u8>> {
        // A caller may supply the TENANT-VISIBLE trace id in `x-hydra-trace-id`;
        // adopting it keeps the id in the audit record, in error bodies and in
        // the tenant's response header consistent. The value is shape-checked
        // first — this line runs BEFORE any gate, so an unauthenticated caller
        // reaching this port could otherwise push a newline- or ANSI-bearing
        // novel, or an unbounded string, into operator-visible logs and response
        // bodies.
        let trace_id = relayed_trace_id(session).unwrap_or_else(crate::trace_id::new_trace_id);
        let method = session.req_header().method.as_str().to_string();
        let path = session.req_header().uri.path().to_string();
        let query = session.req_header().uri.query().map(str::to_string);

        // The edge role's token-free PROBE block used to sit here: an edge served
        // `/healthz` and `/readyz` without a token so an LB could probe it without
        // holding a secret. `edge` is retired (ADR-0001 D-2) and **both routes are
        // gone with it** — measured 2026-10-05 on a live node: `/healthz` and
        // `/readyz` answer **404** (401 without a token, because the admin gate runs
        // first) on BOTH the admin and the data port, on every kind of node. A probe
        // must use `/api/v1/health` with the admin token (`scripts/check_compose_health.cjs`
        // enforces exactly that). `/metrics` was token-free here too and is not any
        // more: the series carry tenant/provider/model labels, and publishing them to
        // anyone who can reach the port made the exposure depend on the node's role.

        // The `/api/v1/internal/*` gate used to sit here: it compared the Bearer header against
        // `HYDRA_CLUSTER_TOKEN` and dispatched to `route()`. BOTH members of that family are
        // retired — `GET /api/v1/internal/control` with the snapshot channel (T4.1) and
        // `/api/v1/internal/tenant-config/*` with the forwarded management write (T3.5, D-6) — so
        // the gate could only ever answer 401 to a prefix with no routes. It is deleted along with
        // the token it guarded (2026-10-05, user ruling: the deployment contract is not
        // unbreakable). A request to that prefix is now an ordinary 404 for an authenticated
        // caller, which is the honest answer for "there is nothing here".

        // Embedded UI (design §14): serve `/admin/*` WITHOUT the admin token
        // gate. The static HTML/CSS/JS contain no secrets; `app.js` collects
        // the admin token in-memory and attaches `Authorization: Bearer` to
        // every `/api/v1/*` fetch. Only GET is allowed for the UI.
        if method == "GET" {
            if let Some(resp) = static_files::try_serve_admin(&path) {
                return resp;
            }
        }

        // Admin-token gate (design §13.3) — every request to the admin port.
        if !self.check_auth(session) {
            return self.refuse_bad_credential(
                session,
                &path,
                &trace_id,
                "admin",
                "missing or invalid admin token",
            );
        }

        // Every admin mutation writes the shared database directly; there is no
        // leader gate or forwarding layer.
        self.route(&method, &path, query.as_deref(), session, &trace_id)
            .await
    }
}

#[cfg(test)]
mod tests {
    /// The concurrency endpoint resolves a provider's CONFIGURED limits with
    /// `DEFAULT_CONCURRENCY_POLICY`, while the request path resolves them with
    /// `ProxyConfig::default().default_concurrency_policy`. If those two ever drift, the
    /// endpoint would compare the enforced limits against the WRONG configured side and
    /// `limits_stale` would lie (plan §2bi / D-14).
    #[test]
    fn the_endpoint_default_policy_matches_proxyconfig() {
        assert_eq!(
            super::DEFAULT_CONCURRENCY_POLICY,
            crate::proxy::config::ProxyConfig::default().default_concurrency_policy,
            "AdminState's default admission policy drifted from ProxyConfig's"
        );
    }

    use super::throttle_bucket;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    /// IPv4 peers keep their own bucket. No aggregation is delegated in practice,
    /// and folding them would let one client throttle every other.
    #[test]
    fn an_ipv4_peer_keeps_its_own_bucket() {
        assert_eq!(
            throttle_bucket(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7))),
            "203.0.113.7"
        );
    }

    /// Every address inside one /64 shares a bucket. A client delegated a /64 holds
    /// 2^64 addresses, so keying the failure budget on the full address let it
    /// rotate buckets and multiply its budget by 2^64 — against the very attacker
    /// the budget exists for.
    #[test]
    fn an_ipv6_peer_is_bucketed_by_its_slash_64() {
        let a: Ipv6Addr = "2001:db8:1:2:aaaa:bbbb:cccc:dddd".parse().expect("addr");
        let same_64: Ipv6Addr = "2001:db8:1:2:1111:2222:3333:4444".parse().expect("addr");
        let other_64: Ipv6Addr = "2001:db8:1:3:aaaa:bbbb:cccc:dddd".parse().expect("addr");
        assert_eq!(
            throttle_bucket(IpAddr::V6(a)),
            throttle_bucket(IpAddr::V6(same_64)),
            "two addresses in one /64 must share a bucket"
        );
        assert_ne!(
            throttle_bucket(IpAddr::V6(a)),
            throttle_bucket(IpAddr::V6(other_64)),
            "a different /64 is a different peer"
        );
        assert_eq!(throttle_bucket(IpAddr::V6(a)), "2001:db8:1:2::");
    }

    /// An IPv4-MAPPED address must not fold into `::/64`: a dual-stack listener
    /// reports IPv4 peers that way, so collapsing them would put EVERY IPv4 caller
    /// in one bucket — ten bad tokens from one of them would throttle all of them.
    #[test]
    fn an_ipv4_mapped_peer_is_unwrapped_instead_of_folded() {
        let mapped: Ipv6Addr = "::ffff:203.0.113.7".parse().expect("addr");
        let other: Ipv6Addr = "::ffff:203.0.113.8".parse().expect("addr");
        assert_eq!(throttle_bucket(IpAddr::V6(mapped)), "203.0.113.7");
        assert_ne!(
            throttle_bucket(IpAddr::V6(mapped)),
            throttle_bucket(IpAddr::V6(other)),
            "two mapped IPv4 peers are two peers, not one `::/64`"
        );
    }
}
