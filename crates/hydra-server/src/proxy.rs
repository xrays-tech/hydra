//! `HydraProxy`: the [`ProxyHttp`] impl running in **terminate-in-Pingora**
//! mode (design-change `terminate-mode`).
//!
//! ## Terminate mode (the current, validated mechanism)
//!
//! The whole gateway lifecycle happens inside [`ProxyHttp::request_filter`]:
//!
//! 1. Domain → tenant + tenant-enabled gate. `GET /v1/models` is answered
//!    locally as the tenant model catalog right after the enabled gate,
//!    WITH OR WITHOUT a presented api-key (no external auth on this exact
//!    path): anonymous ⇒ public 200 read; a presented key narrows the
//!    listing via key-prefix binding only; unknown domain ⇒ 404 / disabled
//!    tenant ⇒ 403 still apply.
//! 2. Mandatory client api-key parse + external auth (cache-first) for every
//!    other request (missing key ⇒ 401 `missing_api_key`). The key may arrive
//!    in any supported transport (Bearer / bare `Authorization` / `x-api-key` /
//!    `api-key` / `x-goog-api-key` / query param — `hydra_core::apikey`);
//!    disagreeing transports resolve to the highest-precedence value.
//! 3. **Read the full downstream body** (`read_request_body` loop → `Bytes`).
//! 4. `extract_model_field` over the *full* body (strict serde JSON parse — finds the
//!    root `model` at any position/schema, with string escapes decoded; the
//!    stream-through "first-chunk gamble" is gone).
//! 5. `router::resolve` + `swrr::order` → ordered candidate list.
//! 6. Pre-limit count gate.
//! 7. **Failover loop**: for each candidate, build the upstream request
//!    (swap key, `/v1` rewrite, Host) via [`ProviderClient`], send it, and on
//!    success stream the response back chunk-by-chunk through the downstream
//!    `Session`. On failure, `breaker.on_failure` + `continue` to the next
//!    candidate (the body is `Bytes` — O(1) clone per replay).
//! 8. `return Ok(true)` so Pingora **never dials an upstream itself**.
//!
//! `upstream_peer` is a mandatory trait method but returns a sentinel peer that
//! is never contacted.
//!
//! ## Why not stream-through anymore
//!
//! The previous zero-copy stream-through design fought Pingora's retry
//! machinery (the retry-buffer enablement hack, a `Vec<Bytes>` accumulator,
//! `set_retry`, the 64 KiB retry-buffer ceiling, a passthrough fallback) and only worked
//! when `"model"` sat in the *first* body chunk. Late-model clients (large
//! system/tools/history prefixes) broke routing. Terminating in Pingora makes
//! model extraction trivial and failover a plain `for` loop. See
//! `dev-docs/design-change-terminate-mode.md` (§1/§4.5) and `tests/terminate_mode.rs`.
//!
//! ## What this module does NOT do
//!
//! - It never mocks routing / SWRR / breaker / parsing — those W1 pure fns are
//!   called directly with real `ConfigData`.
//! - It never serialises/deserialises the request body — `Bytes` flows into
//!   reqwest untouched and response chunks flow back untouched (the
//!   "no JSON encode/decode on the hot path" claim is preserved).

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use hydra_core::apikey::{extract_client_key, ClientKeyInput, KeyExtraction};
use hydra_core::breaker::DeadTier;
use hydra_core::config::{resolve_policy, ConfigData};
use hydra_core::extract::{extract_model_field, ModelField};
use hydra_core::identity::{decide_api_key, AuthDecision};
use hydra_core::limit::MatchCtx;
use hydra_core::model::{Candidate, DeadCandidate, ExcludedCandidate, ExclusionReason, RouteError};
use hydra_core::rewrite::mask_key;
use hydra_core::router;
use hydra_core::swrr;
use pingora_core::upstreams::peer::HttpPeer;
use pingora_core::Error as PingoraError;
use pingora_core::Result as PingoraResult;
use pingora_http::ResponseHeader;
use pingora_proxy::{ProxyHttp, Session};
use rand::seq::SliceRandom;
use tracing::{debug, info, warn};

use crate::proxy::admission::{AdmissionControl, AdmissionError};
use crate::proxy::breaker_wrap::CircuitBreaker;
use crate::proxy::config::{BreakerScope, ProxyConfig};
use crate::proxy::ctx::RequestContext;
use crate::proxy::limiter::CountVerdict;
use crate::proxy::peer::parse_endpoint;
use crate::proxy::provider_client::ProviderClient;
use crate::store::ConfigStore;
use crate::usage::engine::UsageSink;

pub mod breaker_wrap;
pub mod config;
pub mod ctx;
pub mod limiter;
pub mod peer;
pub mod provider_client;

pub mod admission;

/// The currently-selected upstream route, written in the failover loop when a
/// candidate answers successfully and read by `logging`.
#[derive(Clone, Debug)]
pub struct SelectedRoute {
    pub provider_id: String,
    /// Parsed endpoint (host used for the usage record).
    pub endpoint: hydra_core::rewrite::EndpointUrl,
    /// The provider api-key chosen at random for this attempt (replaces the
    /// client's `Authorization`).
    pub upstream_api_key: String,
}

/// Shared, long-lived application state threaded through every request
/// (design §6.1 / §15.1). Cheap to `Arc`-clone per request task.
pub struct AppState {
    /// Hot-reload config centre (`ArcSwap<ConfigData>` + SWRR state map).
    pub store: ConfigStore,
    /// Concurrent circuit breaker (feeds `router::resolve` via `BreakerView`).
    pub breaker: Arc<CircuitBreaker>,
    /// Rate limiter (in-memory on single node; Redis-backed in cluster, P4).
    pub limiter: Arc<dyn crate::proxy::limiter::Limiter>,
    /// Per-provider bounded admission queue (design-admission-queue §3).
    /// The concurrency valve: `acquire` before send, RAII permit released on
    /// scope-exit. All-zero default policy ⇒ `Passthrough` (no-op for
    /// unconfigured providers).
    pub admission: AdmissionControl,
    /// Usage sink (fire-and-forget).
    pub sink: Arc<dyn UsageSink>,
    /// Proxy / failover / breaker policy.
    pub proxy: ProxyConfig,

    /// Tenant API runtime configuration. See [`crate::tenant_api`].
    #[cfg(feature = "proxy")]
    pub tenant_api: crate::tenant_api::TenantApiConfig,

    /// Admission control for the whole tenant API: the per-tenant success budget,
    /// the per-IP / per-token-digest failure budgets and the lockout state.
    /// State, not configuration.
    #[cfg(feature = "proxy")]
    pub tenant_api_limiter: Arc<crate::tenant_api::limit::TenantApiLimiter>,

    /// Cache-clearing fan-out and its convergence barrier (T6). `None` in a build
    /// without `cluster-redis`, where the local clear IS the complete answer: a
    /// Redis-backed cluster is refused at startup without that feature, so a
    /// feature-less build cannot be a cluster. Mirrors `AdminState`'s shape.
    #[cfg(feature = "cluster-redis")]
    pub invalidation: Option<crate::cluster::events::InvalidationStream>,
    /// Placeholder so single-node builds keep a uniform shape.
    #[cfg(not(feature = "cluster-redis"))]
    #[allow(dead_code)]
    pub invalidation: Option<()>,

    /// Usage read capability for `GET /usage` (T8), chosen from the configured
    /// sink kind. `None` means "this node has no usage store it can read", which
    /// the endpoint reports as 503 rather than answering a well-formed zero.
    #[cfg(feature = "db")]
    pub usage: Option<Arc<dyn crate::usage::query::UsageQuery>>,
    /// Placeholder so non-`db` builds keep a uniform shape.
    #[cfg(not(feature = "db"))]
    #[allow(dead_code)]
    pub usage: Option<()>,
}

#[cfg(feature = "proxy")]
impl AppState {
    /// Build shared state for tests.
    ///
    /// The twelve test construction sites used to spell out every field, so each
    /// new field broke all of them. This constructor makes adding a field a change
    /// in ONE place. Every parameter is required on purpose: the barrier tests
    /// need `invalidation: Some(..)` and the kill-switch test needs
    /// `enabled: false`, and a defaulted parameter would push them straight back
    /// to struct literals.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn for_tests(
        store: ConfigStore,
        breaker: Arc<CircuitBreaker>,
        limiter: Arc<dyn crate::proxy::limiter::Limiter>,
        sink: Arc<dyn UsageSink>,
        proxy: ProxyConfig,
        tenant_api: crate::tenant_api::TenantApiConfig,
    ) -> Arc<Self> {
        // NO reader by default: ADR-0002 D-3 retired the local SQLite usage store, and "which
        // store answers" is now a property of the configured backend rather than something a test
        // inherits from the node's own database. A test that needs `GET /usage` to answer injects
        // one through `for_tests_with_usage`.
        #[cfg(feature = "db")]
        let usage: Option<Arc<dyn crate::usage::query::UsageQuery>> = None;
        Self::for_tests_with_usage(
            store,
            breaker,
            limiter,
            sink,
            proxy,
            tenant_api,
            #[cfg(feature = "db")]
            usage,
        )
    }

    /// As [`Self::for_tests`], with the usage capability passed in **as the final
    /// value** instead of being derived from the store's pool.
    ///
    /// This is not a second selection path: callers get the reader from
    /// [`crate::usage::query::select`], the same function `main` uses, so a test
    /// cannot inject a combination the binary could not build. It exists because
    /// the ClickHouse cases need a reader pointed at a process-level double, and
    /// the store's pool is the wrong store for them.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn for_tests_with_usage(
        store: ConfigStore,
        breaker: Arc<CircuitBreaker>,
        limiter: Arc<dyn crate::proxy::limiter::Limiter>,
        sink: Arc<dyn UsageSink>,
        proxy: ProxyConfig,
        tenant_api: crate::tenant_api::TenantApiConfig,
        #[cfg(feature = "db")] usage: Option<Arc<dyn crate::usage::query::UsageQuery>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            breaker,
            limiter,
            admission: crate::proxy::admission::AdmissionControl::new(),
            sink,
            proxy,
            tenant_api,
            tenant_api_limiter: Arc::new(crate::tenant_api::limit::TenantApiLimiter::new()),
            #[cfg(feature = "cluster-redis")]
            invalidation: None,
            #[cfg(not(feature = "cluster-redis"))]
            invalidation: None,
            #[cfg(feature = "db")]
            usage,
            #[cfg(not(feature = "db"))]
            usage: None,
        })
    }
}

/// The `ProxyHttp` impl wiring the W1/W2/W3 pure functions to a terminate-mode
/// gateway that lives entirely in `request_filter`. One instance lives for the
/// whole server; per-request state lives in [`RequestContext`].
pub struct HydraProxy {
    pub state: Arc<AppState>,
    /// Long-lived upstream HTTP client (own connection pool, long timeout for
    /// SSE/LLM). Built once; cheap to hold.
    pub provider_client: ProviderClient,
}

impl HydraProxy {
    /// Build with the shared app state. The provider client is constructed here
    /// (see [`ProviderClient::with_connect_timeout`]); its builder can fail only
    /// if the TLS backend is unusable, which the caller reports as a boot error
    /// instead of panicking.
    pub fn new(state: Arc<AppState>) -> Result<Self, reqwest::Error> {
        let connect_timeout_secs = state.proxy.upstream_connect_timeout_secs;
        Ok(Self {
            state,
            provider_client: ProviderClient::with_connect_timeout(connect_timeout_secs)?,
        })
    }

    /// The domain used for tenant resolution.
    ///
    /// HTTP/1.1 carries it in `Host`; HTTP/2 carries it in `:authority`, which
    /// pingora keeps in the request URI and does NOT mirror into a `Host`
    /// header for downstream requests (it only synthesizes `Host` when talking
    /// to an h1 upstream). Reading only `Host` therefore resolved EVERY h2
    /// request to the empty domain — i.e. to the `localhost` tenant, or to a
    /// 404 `unknown_domain`. Fall back to the URI authority.
    ///
    /// The `Host` value is returned VERBATIM (it may carry a port);
    /// [`Self::resolve_tenant`] is what strips the port. The authority branch is
    /// already normalised here: `Authority::host()` drops the port, and the
    /// IPv6 brackets are trimmed so the domain key matches the config's
    /// spelling.
    fn request_host(req_header: &pingora_http::RequestHeader) -> String {
        let host = Self::host_header(req_header);
        if host.is_empty() {
            Self::authority_host(req_header)
        } else {
            host
        }
    }

    /// The raw `Host` header, empty when absent/blank. Returned VERBATIM: it may
    /// carry a port, and stripping is [`Self::resolve_tenant`]'s job.
    fn host_header(req_header: &pingora_http::RequestHeader) -> String {
        req_header
            .headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }

    /// Observe a `Host` / `:authority` disagreement — the ONE place that pairs
    /// the two extractors, so a test can drive exactly what the request path
    /// runs (a test that re-implemented the pairing could not catch a wiring bug
    /// such as handing this the RESOLVED host instead of the raw header).
    fn note_host_authority(req_header: &pingora_http::RequestHeader) {
        #[cfg(any(feature = "tls-boringssl", feature = "tls-openssl"))]
        crate::tls::note_host_authority_mismatch(
            &Self::host_header(req_header),
            &Self::authority_host(req_header),
        );
        #[cfg(not(any(feature = "tls-boringssl", feature = "tls-openssl")))]
        let _ = req_header;
    }

    /// The HTTP/2 `:authority` host, normalised: the port is dropped by
    /// `Authority::host()` and the IPv6 brackets are trimmed so the value can be
    /// compared with a `Host` header and used as a domain key.
    fn authority_host(req_header: &pingora_http::RequestHeader) -> String {
        req_header
            .uri
            .authority()
            .map(|a| {
                a.host()
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_ascii_lowercase()
            })
            .unwrap_or_default()
    }

    /// Resolve the tenant from the downstream `Host` header (design §6.3 §1).
    /// `localhost` / missing Host maps to the `localhost` tenant.
    fn resolve_tenant(cfg: &ConfigData, host: &str) -> Option<hydra_core::model::Tenant> {
        let domain = host.split(':').next().unwrap_or("").to_ascii_lowercase();
        let lookup = if domain.is_empty() || domain == "localhost" {
            "localhost"
        } else {
            domain.as_str()
        };
        cfg.tenants_by_domain.get(lookup).cloned()
    }

    /// Parse the client api-key from **every** supported transport, in the
    /// precedence order documented by `hydra_core::apikey` (design §6.3 §3).
    ///
    /// The shell owns header lookup (core carries no HTTP types). Values are
    /// handed over verbatim; normalisation and conflict detection live in the
    /// pure parser. The returned [`KeyExtraction`] carries the conflict list so
    /// the caller can log one warning — key values are never logged.
    fn extract_api_key(session: &Session) -> KeyExtraction {
        let header = session.req_header();
        let headers = &header.headers;
        let lookup = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        extract_client_key(&ClientKeyInput {
            authorization: lookup("authorization"),
            x_api_key: lookup("x-api-key"),
            api_key: lookup("api-key"),
            x_goog_api_key: lookup("x-goog-api-key"),
            query: header.uri.query(),
        })
    }

    /// The session id used as the AFFINITY key (T7b, plan §3.4 step 4), read
    /// from the first VALID header in the plan's precedence order:
    /// `X-Opencode-Session` → `Session-Id` → `x-conversation-id`.
    ///
    /// `HeaderMap` lookup is case-insensitive, so the spellings below record
    /// intent rather than matching rules. The value is used ONLY as a routing
    /// hint (a hash input for sticky selection) — never logged, never an
    /// authorization input — so a present-but-invalid value (empty after trim,
    /// or larger than 256 bytes) is IGNORED and the next transport is tried,
    /// rather than rejecting the request. The 256-byte cap exists because an
    /// unbounded client header must not become an unbounded hash input.
    fn extract_session_id(session: &Session) -> Option<String> {
        const MAX_SESSION_BYTES: usize = 256;
        let headers = &session.req_header().headers;
        for name in [
            "x-opencode-session".to_string(),
            "session-id".to_string(),
            "x-conversation-id".to_string(),
        ] {
            match headers.get(name.as_str()).and_then(|v| v.to_str().ok()) {
                None => {}
                Some(raw) => {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() && trimmed.len() <= MAX_SESSION_BYTES {
                        return Some(trimmed.to_string());
                    }
                }
            }
        }
        None
    }

    /// T3 internal api-key auth path against the pinned config snapshot.
    ///
    /// Returns `Ok(true)` when the request has been answered (denied), `Ok(false)`
    /// when it may proceed.
    #[allow(unused)]
    async fn enforce_auth(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
        tenant: &hydra_core::model::Tenant,
        api_key: &str,
    ) -> PingoraResult<bool> {
        let cfg_arc = match &ctx.cfg {
            Some(cfg) => Arc::clone(cfg),
            None => {
                let guard = self.state.store.snapshot();
                Arc::clone(&guard)
            }
        };
        let cfg: &ConfigData = cfg_arc.as_ref();

        let hash = hydra_core::auth::sha256_hex_string(api_key.as_bytes());
        let identity = cfg.users_by_api_key_hash.get(&hash);
        let now = now_iso8601();
        let decision = decide_api_key(&tenant.id, tenant.enabled, identity, &now);

        match decision {
            AuthDecision::Allow => {
                crate::admin::metrics::record_auth_decision(&tenant.id, "allowed", "internal");
                ctx.principal = identity.map(|id| id.principal.clone());
                Ok(false)
            }
            AuthDecision::InvalidKey => {
                crate::admin::metrics::record_auth_decision(&tenant.id, "invalid_key", "internal");
                return respond_auth_denial(session, 401, "invalid_api_key").await;
            }
            AuthDecision::UserDisabled => {
                crate::admin::metrics::record_auth_decision(
                    &tenant.id,
                    "user_disabled",
                    "internal",
                );
                return respond_auth_denial(session, 403, "user_disabled").await;
            }
            AuthDecision::GroupDisabled => {
                crate::admin::metrics::record_auth_decision(
                    &tenant.id,
                    "group_disabled",
                    "internal",
                );
                return respond_auth_denial(session, 403, "group_disabled").await;
            }
            AuthDecision::TenantDisabled => {
                crate::admin::metrics::record_auth_decision(
                    &tenant.id,
                    "tenant_disabled",
                    "internal",
                );
                return respond_auth_denial(session, 403, "tenant_disabled").await;
            }
            AuthDecision::Delinquent => {
                crate::admin::metrics::record_auth_decision(&tenant.id, "delinquent", "internal");
                let body = Bytes::from(
                    "{\"error\":{\"message\":\"user_delinquent\",\"type\":\"insufficient_quota\",\"code\":\"user_delinquent\"}}"
                );
                session.set_keepalive(None);
                session.respond_error_with_body(402, body).await?;
                Ok(true)
            }
        }
    }
}

#[async_trait::async_trait]
impl ProxyHttp for HydraProxy {
    type CTX = RequestContext;

    fn new_ctx(&self) -> Self::CTX {
        RequestContext::new()
    }

    // -----------------------------------------------------------------------
    // request_filter — the FULL terminate-mode gateway lifecycle.
    // -----------------------------------------------------------------------
    //
    // Steps (design-change §4.1; + tenant-model-catalog public-read revision,
    // round 2 — unconditionally public directory):
    //   (1) domain → tenant
    //   (2) tenant enabled gate
    //   (2.5) GET /v1/models — tenant model directory, BEFORE the mandatory
    //         key gate, readable with or without a presented api-key: no
    //         external auth on this exact path; a presented key only narrows
    //         the listing via key-prefix binding; answered fully locally,
    //         never proxied.
    //   (3) mandatory api-key parse for every other request (401 missing_api_key)
    //   (4) external auth (cache-first) + metrics
    //   (5) read the FULL downstream body (loop → Bytes)
    //   (6) extract_model_field over the full body (strict serde JSON parse — any
    //       position/schema, string escapes decoded)
    //   (7) pre-limit count gate (BEFORE routing: 429 even if routing would 503)
    //   (8) router::resolve + swrr::order  (+ passthrough fallback)
    //   (9) failover loop: build → send → stream-back, breaker on success/fail
    //       then return Ok(true)  ← Pingora never dials upstream itself
    //
    // On any short-circuit we write a structured error body and return Ok(true).
    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
    ) -> PingoraResult<bool>
    where
        Self::CTX: Send + Sync,
    {
        // (0) Tenant self-service API. Intercepted BEFORE Host→tenant (an IP or
        //     own-hostname call must not 404), before the client api-key
        //     extraction (`Authorization: Bearer` is ALSO a client api-key
        //     transport — a tenant token must never be forwarded to the retired external-auth surface
        //     or masked into a usage record), and before the `/v1/models`
        //     catalog intercept.
        //
        //     The PREFIX is what is reserved, not the three literal paths:
        //     gating on "did a route parse?" would let a near miss fall through
        //     into precisely the pipeline this comment forbids.
        //
        //     The prefix test borrows (zero allocation) and the path is copied
        //     only once a request is actually ours, so the hot path does not pay
        //     for the control plane.
        #[cfg(feature = "proxy")]
        if self.state.tenant_api.enabled {
            let is_ours = {
                let p = session.req_header().uri.path();
                // The bare `/tenant` counts as reserved too. Matching only
                // `/tenant/<…>` would leave that one spelling to fall through
                // into the pipeline — and a caller that mistypes the base URL
                // still presents its tenant token in `Authorization`, which the
                // pipeline would then read as a client api-key. There is no
                // legitimate way for the reserved name to reach an upstream.
                p == crate::tenant_api::RESERVED_PREFIX.trim_end_matches('/')
                    || p.starts_with(crate::tenant_api::RESERVED_PREFIX)
            };
            if is_ours {
                let path = session.req_header().uri.path().to_string();
                return crate::tenant_api::dispatch(&self.state, session, ctx, &path).await;
            }
        }

        let cfg_guard = self.state.store.snapshot();
        let cfg: &ConfigData = &cfg_guard;
        // Pin this request to ONE configuration generation: the usage-accounting gate runs in the
        // `logging` hook, after the upstream answered, and must match the roles/windows the gates
        // above used (see `RequestContext::cfg`).
        ctx.cfg = Some(Arc::clone(&cfg_guard));

        // (1) Domain → tenant (§6.3 §1). Missing/localhost → "localhost".
        let host = Self::request_host(session.req_header());
        // §12.3 SNI/Host mismatch observation (never blocks): the cert was
        // selected by TLS SNI; compare it against the Host-derived domain and
        // bump `hydra_sni_host_mismatch_total` on mismatch. Additive only.
        #[cfg(any(feature = "tls-boringssl", feature = "tls-openssl"))]
        crate::tls::observe_sni_host_mismatch(session, &host);
        // RFC 9113 §8.3.1 makes `:authority` normative for HTTP/2. `Host` stays
        // authoritative here (flipping the precedence would change existing h1
        // behaviour, which is a separate decision), but a disagreement between
        // the two is now observable instead of silent.
        Self::note_host_authority(session.req_header());
        let Some(tenant) = Self::resolve_tenant(cfg, &host) else {
            return short_circuit(session, 404, "unknown_domain").await;
        };

        // (2) Tenant enabled (§6.3 §2).
        if !tenant.enabled {
            ctx.tenant = Some(tenant);
            return short_circuit(session, 403, "tenant_disabled").await;
        }
        let tenant_id = tenant.id.clone();
        ctx.tenant = Some(tenant.clone());

        // (3) Client api-key parse (§6.3 §3). Mandatory for every non-catalog
        //     request; OPTIONAL for `GET /v1/models` — there a presented key
        //     is never validated, it only narrows the catalog (2.5 below).
        //     Every supported transport is accepted; when several transports
        //     disagree the highest-precedence one wins and we log ONE warning
        //     (labels only, never values) —
        //     dev-docs/aegis/plans/2026-09-10-inbound-credential-forms.md.
        let extraction = Self::extract_api_key(session);
        if !extraction.conflicts.is_empty() {
            warn!(
                trace_id = %ctx.trace_id,
                source = extraction.source.map_or("none", |s| s.label()),
                conflicting = ?extraction
                    .conflicts
                    .iter()
                    .map(|s| s.label())
                    .collect::<Vec<_>>(),
                "client presented differing api-key values in several transports; \
                 using the highest-precedence one"
            );
        }
        let api_key_opt = extraction.key;

        // (3.5) Session-affinity hint (T7b, plan §3.4 step 4). Read from the
        //       first VALID session header in the documented precedence
        //       (`X-Opencode-Session` → `Session-Id` → `x-conversation-id`),
        //       trimmed and capped at 256 bytes; anything present-but-invalid
        //       falls through to the next transport. Extracted BEFORE the
        //       catalog intercept and BEFORE routing so every later step sees
        //       the same value.
        ctx.session_id = Self::extract_session_id(session);

        // (2.5) Tenant model catalog (design-tenant-model-catalog §2.2, P0;
        //       public-read revision round 2 — dev-docs/aegis/plans/2026-09-08).
        //
        // Intercept `GET /v1/models` — the tenant model directory — BEFORE the
        // mandatory api-key gate and answer from the LOCAL union of this
        //     tenant's currently routable models (`router::accessible_models_*`,
        //       T7a principal-aware variant on the request path — design §2.1),
        //       serialised OpenAI-style:
        //   {"object":"list","data":[{"id":<model>,"object":"model"}, ...]}
        // Auth semantics for the directory:
        //   - the directory is unconditionally public for the tenant (resolved
        //     from Host, steps 1-2 above) — the external-auth boundary NEVER
        //     runs on this exact path, whether a key was presented or not;
        //   - a presented key is therefore not validated; since T7a it narrows
        //     the listing via the caller's PRINCIPAL and its Global Role rules
        //     (inside `accessible_models_with_principal`) — the role-narrowed
        //     view is a subset of the anonymous union, so presenting a key adds
        //     no information (pre-T7a the narrowing came from key-prefix binding
        //     inside `accessible_models`).
        //     Unknown domain (1) and disabled-tenant (2) short-circuits still
        //     apply unchanged.
        // Only method GET on the exact path `/v1/models` is intercepted (the
        // query string is ignored via `uri.path()`); HEAD `/v1/models`,
        // `/v1/models/{id}`, health checks and every other path keep their
        // existing behaviour (design §6 R11). The response is fully local — it
        // never reaches body-read / limit gate / routing / upstream dial (R8/R9:
        // the no_model_field strategy and the count quota are bypassed for this
        // precise path) — no usage record is emitted (logging only fires when a
        // provider was selected), and `record_catalog` fires exactly once per
        // SERVED directory request.
        let is_catalog_get = {
            let req_header = session.req_header();
            req_header.method.as_str() == "GET" && req_header.uri.path() == "/v1/models"
        };
        if is_catalog_get {
            // Round-2 semantics: no external auth on the directory. A presented
            // key is NEVER validated here — it is looked up in the identity
            // index ONLY to learn the PRINCIPAL behind it, so the listing can
            // come from the same Global Role rules the router will apply (T7a).
            // Looking the key up is not an auth decision: a revoked/expired key
            // still resolves to a principal, but this path never checks key
            // state, user/group enablement, billing or expiry, and never 401/402/403
            // from this lookup. An unknown key yields `principal = None` ⇒ the
            // anonymous union, exactly as an absent key.
            //
            // NOTE the narrowing rule CHANGED with T7a: key-prefix binding no
            // longer narrows the catalog (`accessible_models_with_principal`
            // has no raw-key argument); the caller's Global Role rules do —
            // still a subset of the anonymous union, so presenting a key still
            // adds no information an attacker could use.
            //
            // record_catalog fires once per served directory request.
            crate::admin::metrics::record_catalog(&tenant.id);
            let principal = api_key_opt.as_ref().and_then(|k| {
                cfg.users_by_api_key_hash
                    .get(&hydra_core::auth::sha256_hex_string(k.as_bytes()))
                    .map(|id| &id.principal)
            });
            let entries = router::accessible_models_with_principal(
                cfg,
                self.state.breaker.as_ref(),
                &tenant.id,
                principal,
            );
            return respond_catalog(session, ctx, &entries).await;
        }

        // (3') Mandatory api-key for every other request (§6.3 §3).
        let api_key = match api_key_opt {
            Some(k) => k,
            None => return short_circuit(session, 401, "missing_api_key").await,
        };
        ctx.client_api_key = Some(api_key.clone());

        // (4) Internal api-key auth (§6.3 §4 / §11): the identity index on the
        //     pinned config snapshot, via `decide_api_key`.
        if self.enforce_auth(session, ctx, &tenant, &api_key).await? {
            return Ok(true);
        }

        // (5) Read the FULL downstream body (terminate-mode §4.1 ④). Mirror the
        //     admin full-body read pattern (admin/handlers.rs read_body). The
        //     body is held as `Bytes` so failover replay across N candidates is
        //     an O(1) refcount clone per attempt.
        let req_header = session.req_header();
        let req_path = req_header.uri.path().to_string();
        // Reject paths that would escape the provider base path once the HTTP
        // client normalizes the URL — before body reads, limits, admission or
        // any breaker/usage side effect.
        if let Err(reject) = hydra_core::rewrite::validate_path(&req_path) {
            debug!(
                tenant = %tenant_id,
                path = %req_path,
                reason = reject.as_reason(),
                "rejecting an unsafe request path"
            );
            session.set_keepalive(None);
            return short_circuit(session, 400, reject.as_reason()).await;
        }
        let method = req_header.method.as_str();
        let is_v1_route = req_path.starts_with("/v1/");
        let has_body = method == "POST" || method == "PUT" || method == "PATCH";
        // Format-homogeneous pass-through (§9.4): the client's request path
        // selects the usage-parser family. /v1/messages → Anthropic schema
        // (input_tokens/output_tokens/cache_read_input_tokens); everything
        // else → Generic (OpenAI-compatible) — the safe default with ZERO
        // behaviour change for /v1/chat/completions.
        let api_kind = hydra_core::model::protocol_for_path(&req_path);
        ctx.scanner = hydra_core::sse::UsageScanner::new(api_kind);
        // Snapshot the original request header (method/path/headers) so
        // build_request can rebuild the upstream request from it later. The
        // immutable borrow of `session` ends here (NLL), allowing the mutable
        // `as_downstream_mut().read_request_body()` calls below.
        let original_header = req_header.clone();

        let body_bytes: Bytes = if has_body {
            // Read the whole body under ONE total deadline
            // (`HYDRA_REQUEST_BODY_TIMEOUT_SECS`). Without it a client could hold
            // this worker task (and its buffered body) open indefinitely:
            // Pingora bounds HTTP/1 body reads only per-read — each byte resets
            // that — and HTTP/2 has no read timeout at all, so neither an idle
            // timeout nor a per-read one bounds a dribbling client. It costs
            // nothing to reach this point (no valid api-key required), which is
            // what made it a cross-tenant availability hole.
            //
            // A read ERROR is also handled explicitly now: the old
            // `while let Ok(Some(chunk))` treated an error exactly like a clean
            // end-of-body, so a truncated body was forwarded upstream as if the
            // client had sent it. That is a silent-corruption path — fail closed
            // instead.
            enum BodyOutcome {
                Done,
                TooLarge,
                ReadError,
            }
            let mut buf = Vec::new();
            let budget = Duration::from_secs(self.state.proxy.request_body_timeout_secs);
            let read = async {
                loop {
                    match session.as_downstream_mut().read_request_body().await {
                        Ok(Some(chunk)) => {
                            buf.extend_from_slice(&chunk);
                            // Hard cap (§8.5): a body over the hard cap returns
                            // 413. The soft cap is gone (no replay buffer to
                            // disable), but the hard cap still protects the
                            // gateway from unbounded buffering.
                            if buf.len() as u64 > self.state.proxy.max_request_body_hard {
                                return BodyOutcome::TooLarge;
                            }
                        }
                        Ok(None) => return BodyOutcome::Done,
                        Err(_) => return BodyOutcome::ReadError,
                    }
                }
            };
            // Binding the result first ends the future's borrow of `session` and
            // `buf` at this statement, so the arms below may move `buf`.
            let read_result = tokio::time::timeout(budget, read).await;
            match read_result {
                Err(_elapsed) => {
                    // Do NOT try to drain: the whole point is that this client is
                    // not sending. Close.
                    session.set_keepalive(None);
                    warn!(
                        tenant = %tenant_id,
                        timeout_secs = self.state.proxy.request_body_timeout_secs,
                        "downstream request body did not finish within the deadline; 408 + close"
                    );
                    return short_circuit(session, 408, "request_body_timeout").await;
                }
                Ok(BodyOutcome::Done) => Bytes::from(buf),
                Ok(BodyOutcome::TooLarge) => {
                    // Close without draining: the read budget is already spent
                    // on an oversized/slow client, so draining here would pin
                    // the worker beyond the deadline.
                    session.set_keepalive(None);
                    return short_circuit(session, 413, "request_body_too_large").await;
                }
                Ok(BodyOutcome::ReadError) => {
                    session.set_keepalive(None);
                    warn!(
                        tenant = %tenant_id,
                        "downstream request body read failed; refusing to forward a truncated body"
                    );
                    return short_circuit(session, 400, "request_body_read_error").await;
                }
            }
        } else {
            Bytes::new()
        };

        // (6) Model extraction over the FULL body (terminate-mode §4.1 ④').
        //     A strict serde JSON stream-parse that finds the ROOT `model`
        //     member at any position/schema (the late-model fix) while ignoring
        //     decoys nested elsewhere — which matters because this value
        //     authorizes the request while the body goes upstream verbatim. The
        //     value's string escapes are decoded, matching what the provider's
        //     own parser reads from the same bytes.
        //
        // A BODIED request outside `/v1/` is not routable (design §9.4: Hydra
        // authorizes and forwards `/v1/…`). It used to fall through to `Absent`
        // → the model-less passthrough, which never consults the tenant model
        // whitelist, while the upstream could still resolve a model from the
        // body or from the path itself (`/v1beta/models/<model>:generateContent`)
        // — so dropping the `/v1` prefix skipped authorization, model routing
        // and the model dimension of the rate limits. Fail closed instead.
        if has_body && !is_v1_route {
            debug!(
                tenant = %tenant_id,
                path = %req_path,
                "rejecting a bodied request outside /v1/ (not routable)"
            );
            return short_circuit(session, 404, "path_not_routable").await;
        }
        // Only a bodied `/v1/…` request carries a model to authorize on. A
        // body-less request (GET/HEAD) keeps `Absent` — that is the documented
        // model-less path (e.g. the local GET /v1/models catalog is answered
        // before this point; other GETs pass through).
        let model_field = if has_body {
            extract_model_field(body_bytes.as_ref())
        } else {
            ModelField::Absent
        };
        // A root `model` that is not a string, whose member is AMBIGUOUS (a
        // duplicated top-level `model` key, or an escaped top-level key that
        // may alias `model`), or a body Hydra could not parse as one JSON
        // object (MALFORMED — trailing content, a rejected escape, a
        // non-object root, a truncated value) must NOT be treated as "no
        // model": that fell through to the model-less passthrough, which never
        // consults the tenant model whitelist. Reject it instead. The body is
        // still forwarded verbatim, so the upstream would otherwise read a
        // model Hydra never authorized (or a different one than the one it
        // authorized).
        //
        // `Absent` stays reserved for a well-formed JSON object with no `model`
        // member — the documented `NonRouteStrategy` case.
        if matches!(
            model_field,
            ModelField::NotAString | ModelField::Ambiguous | ModelField::Malformed
        ) {
            debug!(
                tenant = %tenant_id,
                "rejecting request: root model is not a string / is ambiguous / the body is not one JSON object"
            );
            return short_circuit(session, 400, "invalid_model_field").await;
        }
        // The model value is already a decoded, valid UTF-8 string (serde_json
        // validates/decodes it); `into_string` yields the owned value the
        // provider will read, so routing/whitelist match the upstream model.
        let model_opt: Option<String> = match model_field {
            ModelField::Value(v) => Some(v.into_string()),
            ModelField::Absent
            | ModelField::NotAString
            | ModelField::Ambiguous
            | ModelField::Malformed => None,
        };

        // (7) Pre-limit count gate (§6.3 §7 / §10.3). Runs BEFORE routing so a
        //     rate-limited request gets 429 even when routing would otherwise
        //     short-circuit (e.g. breaker-tripped → NoAvailableProvider → 503).
        //     The model dimension is the extracted `model_opt` (identical to
        //     what routing sets); provider is unknown until routing → `None`.
        let masked = mask_key(&api_key);
        let match_ctx = MatchCtx {
            // `api_key` (masked) drives the bucket; `api_key_raw` lets a role written with the
            // documented RAW client key match too (see `MatchCtx::api_key_raw`).
            api_key: Some(&masked),
            api_key_raw: Some(&api_key),
            model: model_opt.as_deref(),
            tenant: Some(&tenant_id),
            provider: None,
        };
        let now = Instant::now();
        if let CountVerdict::Denied {
            role_id,
            retry_after,
        } = self
            .state
            .limiter
            .check_count(&cfg.limit_roles, &match_ctx, now)
            .await
        {
            debug!(role = %role_id, tenant = %tenant_id, "rate-limited (count)");
            crate::admin::metrics::record_limit_rejected(&tenant_id, &role_id, "count");
            return short_circuit_rate_limited(
                session,
                "rate_limited",
                retry_after,
                &ctx.trace_id.clone(),
            )
            .await;
        }
        // (7b) Pre-limit TOKEN gate (§10.3). `limit_token` used to be
        //      write-only: `add_tokens` recorded the usage in the logging phase
        //      and nothing ever read it back, so a token quota was advertised,
        //      configurable, persisted — and enforced on nothing. The window is
        //      only known after the response, so this is the documented
        //      next-request semantics: the request that would exceed the quota
        //      is the one that gets the 429.
        //
        //      "Next" is exact once the charge has landed. The charge itself is
        //      written in the logging phase — after the response — so a
        //      follow-up that overtakes it is still admitted; that gap is real
        //      on a loaded host, which is why the cluster drill waits for the
        //      shared sample before asserting the cross-node refusal
        //      (integration/test_cluster_limits.py, C3).
        if let CountVerdict::Denied {
            role_id,
            retry_after,
        } = self
            .state
            .limiter
            .check_tokens(&cfg.limit_roles, &match_ctx, now)
            .await
        {
            debug!(role = %role_id, tenant = %tenant_id, "rate-limited (tokens)");
            crate::admin::metrics::record_limit_rejected(&tenant_id, &role_id, "tokens");
            return short_circuit_rate_limited(
                session,
                "rate_limited",
                retry_after,
                &ctx.trace_id.clone(),
            )
            .await;
        }

        // (8) Route (§6.3 §6 / §7): pure resolve + swrr.order, OR passthrough.
        let (candidates, dead_candidates, model_for_route) = match model_opt {
            Some(m) => {
                let model_key = m;
                // T7a: the route is decided from the request's PRINCIPAL, not the
                // raw api-key — `resolve_with_principal` applies the Global Role
                // candidate union (plan §3.4 step 2) and intersects it with the
                // model's serving providers and the live breaker. `ctx.principal`
                // is Some ONLY on the internal-auth Allow path (T3); an external-
                // auth verdict carries no principal, so those requests fall back
                // to the legacy `models_by_key ∩ tenant_providers` base INSIDE the
                // router — the behaviour before T7a, unchanged. The api-key string
                // argument is gone: the key's narrowing (key-prefix binding) lived
                // in the candidate SET, which the principal's role union now
                // supersedes.
                let outcome = match router::resolve_with_principal(
                    cfg,
                    self.state.breaker.as_ref(),
                    &tenant,
                    &model_key,
                    ctx.principal.as_ref(),
                ) {
                    Ok(o) => o,
                    Err(e) => {
                        ctx.route_error = Some(e);
                        ctx.model_key = Some(model_key.clone());
                        let status = route_error_status(e);
                        let reason = route_error_reason(e);
                        crate::admin::metrics::record_route_error(&tenant_id, reason);
                        return short_circuit(session, status, reason).await;
                    }
                };
                // Name the providers that WOULD have served this request but were
                // dropped while the candidate set was built (`breaker_dead` /
                // `no_key` / `invalid_weight`; a deliberate `soft_disabled` is
                // reported by `resolve_*` (both entry points share `resolve_impl`)
                // but not counted — see
                // `record_excluded_candidates`). Recorded on SUCCESSFUL requests too,
                // deliberately: that is the case that used to leave no trace — a
                // provider whose last api-key was deleted stops being chosen while
                // the tenant's other providers keep serving, so nothing fails and
                // `hydra_route_errors_total` (failures only, tenant-labelled) stays
                // flat. The request's own outcome is untouched by this.
                //
                // NOT recorded on the model-less passthrough path: it stops at the
                // first eligible provider, so "who else was excluded" is never
                // computed there and a partial answer would mislead.
                record_excluded_candidates(&outcome.excluded);
                if outcome.candidates.is_empty() && outcome.dead_candidates.is_empty() {
                    // Every candidate was dropped in step 4. Same answer as the
                    // historical `Err(NoAvailableProvider)` — but the counter above
                    // now names the providers that emptied the set. When only
                    // dead-but-eligible candidates remain, the canary below gets
                    // one chance before this same 503.
                    let e = RouteError::NoAvailableProvider;
                    ctx.route_error = Some(e);
                    ctx.model_key = Some(model_key.clone());
                    let status = route_error_status(e);
                    let reason = route_error_reason(e);
                    crate::admin::metrics::record_route_error(&tenant_id, reason);
                    return short_circuit(session, status, reason).await;
                }
                (outcome.candidates, outcome.dead_candidates, Some(model_key))
            }
            None => {
                // Non-routable: no `model` field. Apply the configured strategy
                // (§6.3a). In terminate mode "passthrough" is just a degenerate
                // single-candidate forward through the same failover loop.
                match self.state.proxy.non_route_strategy {
                    config::NonRouteStrategy::Reject => {
                        return short_circuit(session, 400, "no_model_field").await;
                    }
                    config::NonRouteStrategy::Passthrough => {
                        match passthrough_candidates(
                            cfg,
                            &tenant_id,
                            self.state.breaker.as_ref(),
                            self.state.proxy.breaker.scope,
                        ) {
                            Some(c) => (c, Vec::new(), None),
                            None => {
                                ctx.route_error = Some(RouteError::NoAvailableProvider);
                                crate::admin::metrics::record_route_error(
                                    &tenant_id,
                                    "no_available_provider",
                                );
                                return short_circuit(session, 503, "no_live_provider").await;
                            }
                        }
                    }
                }
            }
        };
        ctx.model_key = model_for_route.clone();

        // Candidate ORDER (T7b, plan §3.4 step 4). A passthrough request stays
        // unordered (a single candidate needs no ordering). A ROUTED request
        // gets one of two orders:
        //   STICKY  — affinity configured ON (`HYDRA_SESSION_AFFINITY`, default)
        //             AND a session header AND a resolved principal: the same
        //             (tenant, model, api-key, session) always selects the same
        //             provider (weighted rendezvous, ∝ weights), so the prompt
        //             cache a session warmed under one provider keeps being hit
        //             instead of being reshuffled per request.
        //   SWRR    — the default smooth-weighted order, threaded through the
        //             ConfigStore's per-(tenant,model) DashMap.
        //
        //             The STICKY path NEVER touches that SWRR state: the two
        //             orders must not contaminate each other's counters.
        //             `order_with_affinity` returns false when the sticky key
        //             selects nothing (the provider it pinned is no longer a
        //             candidate in this generation — breaker dead, key deleted,
        //             role changed); that request then falls back to plain SWRR,
        //             which is the correct answer once affinity has given up.
        let mut candidates = candidates;
        if let Some(model_key) = model_for_route.as_deref() {
            let mut sticky_ordered = false;
            if let (true, Some(session), Some(principal)) = (
                self.state.proxy.session_affinity,
                ctx.session_id.as_ref(),
                ctx.principal.as_ref(),
            ) {
                let key = hydra_core::affinity::sticky_key(
                    &tenant_id,
                    model_key,
                    &principal.api_key_id,
                    session,
                );
                sticky_ordered =
                    hydra_core::affinity::order_with_affinity(&mut candidates, Some(&key));
                if sticky_ordered {
                    crate::admin::metrics::record_sticky_hit();
                }
            }
            if !sticky_ordered {
                let key = (tenant_id.clone(), model_key.to_string());
                let mut guard = self.state.store.swrr().entry(key).or_default();
                swrr::order(&mut candidates, &mut guard);
            }
            // Real-traffic pair canary: at most one dead pair, after its
            // cool-down, is dialled FIRST so the failover loop actually reaches
            // it. A success revives only that pair via `on_success_for`. A 5xx
            // or connect-class failure falls through to the live siblings; a
            // post-send failure (first-byte timeout / reset after write)
            // short-circuits 502 by the non-replayable rule — the accepted,
            // bounded cost of real-traffic revival once per pair per interval.
            let canary = take_pair_canary_candidate(
                self.state.breaker.as_ref(),
                &dead_candidates,
                model_key,
            );
            if let Some(c) = &canary {
                debug!(
                    trace_id = %ctx.trace_id,
                    provider_id = %c.provider_id,
                    model = model_key,
                    "trying a dead provider/model pair as a real-traffic canary"
                );
            }
            candidates = canary_order(candidates, canary);
            if candidates.is_empty() {
                // Every authorized provider is dead and no pair is canary-
                // eligible yet (cool-down/interval): bounded 503, same shape as
                // the historical route error.
                let e = RouteError::NoAvailableProvider;
                ctx.route_error = Some(e);
                let status = route_error_status(e);
                let reason = route_error_reason(e);
                crate::admin::metrics::record_route_error(&tenant_id, reason);
                return short_circuit(session, status, reason).await;
            }
        }
        ctx.candidates = candidates.clone();

        // (9) Failover loop (terminate-mode §4.1 ⑦/⑧). Body is in hand as
        //     `Bytes`; each attempt is an O(1) clone. On a connect/HTTP error
        //     we breaker.on_failure + continue. On a 2xx response we stream it
        //     back chunk-by-chunk and break.
        //
        // KNOWN LIMITATION: once `write_response_header` + any
        // `write_response_body` chunk has been sent, failover is impossible —
        // the client already received a 200 + partial body. A mid-stream error
        // (provider reset, network drop) is logged and the connection is
        // closed; we do NOT retry. This is the same constraint as the prior
        // design's `upstream_bytes_seen > 0` rule (§8.2/§8.3) and is
        // unavoidable for any streaming gateway.
        let mut last_status: u16 = 502;
        let mut last_error: Option<String> = None;
        // Track whether the LAST candidate failure was an admission (capacity)
        // error vs a real upstream error. Design §6/§7: when ALL candidates
        // fail with admission errors, the post-loop path emits 503 +
        // Retry-After instead of the existing upstream-error behaviour.
        let mut last_failure_was_admission = false;
        // Minimum resolved queue_wait_timeout_ms across admission-failed
        // candidates — used for the Retry-After hint (design §6).
        let mut min_admission_wait_ms: Option<u64> = None;
        for cand in &candidates {
            let Some(provider) = cfg.providers.get(&cand.provider_id) else {
                crate::admin::metrics::record_candidate_skipped(
                    &cand.provider_id,
                    "missing_config",
                );
                warn!(provider_id = %cand.provider_id, "candidate provider missing from config");
                last_error = Some(format!("provider {} missing", cand.provider_id));
                last_failure_was_admission = false;
                continue;
            };
            let Some(endpoint) = parse_endpoint(&provider.endpoint) else {
                crate::admin::metrics::record_candidate_skipped(&cand.provider_id, "bad_endpoint");
                warn!(provider_id = %cand.provider_id, "candidate endpoint unparseable");
                last_error = Some(format!("provider {} bad endpoint", cand.provider_id));
                last_failure_was_admission = false;
                continue;
            };
            let Some(keys) = cfg.provider_keys.get(&cand.provider_id) else {
                crate::admin::metrics::record_candidate_skipped(&cand.provider_id, "no_key");
                warn!(provider_id = %cand.provider_id, "candidate has no api keys");
                last_error = Some(format!("provider {} no key", cand.provider_id));
                last_failure_was_admission = false;
                continue;
            };
            let Some(upstream_key) = keys.choose(&mut rand::thread_rng()) else {
                crate::admin::metrics::record_candidate_skipped(&cand.provider_id, "no_usable_key");
                last_failure_was_admission = false;
                continue;
            };

            // ── Admission control (design-admission-queue §6/§7) ──────────
            //
            // Acquire a concurrency permit BEFORE sending to the upstream.
            // This is the concurrency valve — it bounds in-flight requests to
            // `max_concurrency` per provider.
            //
            // ╔══════════════════════════════════════════════════════════════╗
            // ║ §7 BREAKER BOUNDARY (inviolable): admission errors          ║
            // ║ (QueueFull / WaitTimeout / Closed) are CAPACITY signals,    ║
            // ║ NOT upstream errors. They MUST NOT call breaker.on_failure. ║
            // ║ A busy provider is not a dead provider.                     ║
            // ╚══════════════════════════════════════════════════════════════╝
            //
            // The permit (`_permit`) is held in this loop-body scope through
            // build_request → send → stream_response, and drops on every
            // `continue` / `return` / end-of-iteration — releasing the slot
            // (RAII, risk #3).
            //
            // DEFAULT NO-OP: when the resolved policy has max_concurrency == 0
            // (the all-zero default for unconfigured providers), acquire
            // returns Permit::Passthrough instantly — no gate, no block, no
            // semaphore. This is the safe-rollout invariant.
            let policy = resolve_policy(
                provider.max_concurrency,
                provider.max_queue_depth,
                provider.queue_wait_timeout_ms,
                self.state.proxy.default_concurrency_policy,
            );
            let _permit = match self
                .state
                .admission
                .acquire(&cand.provider_id, policy)
                .await
            {
                Ok(p) => p,
                // ── Capacity exhausted — §7: do NOT trip the breaker ──────
                Err(AdmissionError::QueueFull)
                | Err(AdmissionError::WaitTimeout)
                | Err(AdmissionError::Closed) => {
                    last_failure_was_admission = true;
                    if policy.queue_wait_timeout_ms > 0 {
                        min_admission_wait_ms = Some(
                            min_admission_wait_ms.map_or(policy.queue_wait_timeout_ms, |m| {
                                m.min(policy.queue_wait_timeout_ms)
                            }),
                        );
                    }
                    last_error = Some(format!(
                        "provider {} admission denied (capacity)",
                        cand.provider_id
                    ));
                    debug!(
                        provider_id = %cand.provider_id,
                        "admission denied; trying next candidate (NO breaker trip — §7)"
                    );
                    continue;
                }
            };
            // Admission succeeded — reset the flag (this candidate reached the
            // upstream send path; any subsequent failure is a real upstream error).
            last_failure_was_admission = false;

            // Build + send (Oracle correction #10: start the TTFT timer before send).
            let req = match self.provider_client.build_request(
                &original_header,
                provider,
                upstream_key,
                &body_bytes,
                &ctx.trace_id,
            ) {
                Ok(req) => req,
                Err(reject) => {
                    warn!(
                        trace_id = %ctx.trace_id,
                        path = %original_header.uri.path(),
                        reason = reject.as_reason(),
                        "rejecting a request path that would escape the provider base path"
                    );
                    session.set_keepalive(None);
                    return short_circuit(session, 400, reject.as_reason()).await;
                }
            };
            // forward_latency_ms: Hydra's own overhead (auth + routing + body
            // read) = request start → just before the upstream send. Captured
            // once (first attempt): on failover the additional elapsed time is
            // upstream-connect failure, not Hydra overhead. (design §9.1.)
            if ctx.forward_latency_ms.is_none() {
                ctx.forward_latency_ms = Some(ctx.started_at.elapsed().as_millis() as u64);
            }
            ctx.upstream_started_at = Some(Instant::now());
            let send_result = self
                .provider_client
                .send(req, self.state.proxy.upstream_first_byte_timeout_secs)
                .await;

            match send_result {
                Ok(resp) => {
                    let status = resp.status();
                    let status_code = status.as_u16();
                    last_status = status_code;
                    if status.is_success() {
                        // ── Success: stream the response back to the client.
                        ctx.status_code = status_code;
                        ctx.selected = Some(SelectedRoute {
                            provider_id: cand.provider_id.clone(),
                            endpoint: endpoint.clone(),
                            upstream_api_key: upstream_key.clone(),
                        });
                        ctx.upstream_host = Some(endpoint.host.clone());
                        // Metrics (§17): upstream time-to-first-byte.
                        if let Some(model) = model_for_route.as_deref() {
                            if let Some(start) = ctx.upstream_started_at {
                                crate::admin::metrics::record_upstream_duration(
                                    &cand.provider_id,
                                    model,
                                    start.elapsed().as_secs_f64(),
                                );
                            }
                        }
                        // `on_success` is deliberately NOT called here, at the point
                        // the 2xx HEADERS arrive. The breaker counts CONSECUTIVE
                        // failures and a single success clears the counter (see
                        // `hydra_core::breaker`), so a success recorded at this line
                        // reset the count immediately before `stream_response`
                        // recorded the idle-cut failure a moment later — pinning the
                        // count at 1 forever. A provider that answered `200` and then
                        // went silent could therefore NEVER enter the dead-set, no
                        // matter how many truncated answers it produced, even though
                        // the idle bound exists for exactly that pathology and both
                        // `stream_response` and `ops.md` promise it feeds the breaker.
                        // 2026-09-29 (round 11): the evidence of health is a
                        // COMPLETED response, so the success is recorded below.
                        if let Err(e) = self
                            .stream_response(session, ctx, resp, &tenant_id, &cand.provider_id)
                            .await
                        {
                            // Mid-stream failure after the header/first chunk was
                            // already written: failover is impossible (client saw
                            // 200 + partial body). Log + close. Do NOT retry.
                            // P2-9: count it for observability.
                            //
                            // No `on_success` here: a failure — whether the upstream
                            // went silent (counted inside `stream_response`) or the
                            // CLIENT went away (deliberately not counted, so a client's
                            // own disconnect cannot mark a provider unhealthy) — never
                            // resets the provider's failure streak.
                            crate::admin::metrics::record_mid_stream_error(&cand.provider_id);
                            warn!(
                                trace_id = %ctx.trace_id,
                                provider_id = %cand.provider_id,
                                error = %e,
                                "mid-stream SSE failure after header sent; closing connection (no failover)"
                            );
                            return Ok(true);
                        }
                        // The body was delivered to the client in full: this is the
                        // provider-side health evidence the breaker wants. In pair
                        // scope a model-less passthrough has no pair and deliberately
                        // stays out of the breaker; in provider rollback scope it
                        // clears the host streak.
                        self.record_upstream_success(&cand.provider_id, model_for_route.as_deref());
                        return Ok(true);
                    } else {
                        // Non-2xx from the provider. Failover to the next
                        // candidate either way (the body is still in hand).
                        //
                        // But only a 5xx is evidence that the PROVIDER is
                        // unhealthy. A 4xx is the caller's error (bad schema,
                        // too many tokens, content filter, unknown model) and
                        // a 429 says the provider answered — it is alive and
                        // throttling. Both used to be recorded as breaker
                        // failures, and since the breaker is shared
                        // per-provider across ALL tenants, any authenticated
                        // tenant could trip it with five requests the upstream
                        // merely rejected, handing every OTHER tenant 503
                        // no_available_provider for that provider and
                        // re-tripping it on demand.
                        if (500..600).contains(&status_code) {
                            self.record_upstream_failure(
                                &cand.provider_id,
                                model_for_route.as_deref(),
                                false,
                            );
                        }
                        last_error = Some(format!(
                            "provider {} returned {}",
                            cand.provider_id, status_code
                        ));
                        debug!(
                            provider_id = %cand.provider_id,
                            status = status_code,
                            "provider returned non-2xx; trying next candidate"
                        );
                    }
                }
                Err(e) => {
                    let connect_failure = match &e {
                        crate::proxy::provider_client::SendError::Transport(re) => re.is_connect(),
                        crate::proxy::provider_client::SendError::FirstByteTimeout { .. } => false,
                    };
                    self.record_upstream_failure(
                        &cand.provider_id,
                        model_for_route.as_deref(),
                        connect_failure,
                    );
                    last_error = Some(format!("provider {}: {e}", cand.provider_id));

                    // A transport error is NOT automatically safe to retry.
                    // A completion request is non-idempotent: if it reached
                    // the upstream, the provider may have generated — and
                    // billed — it before the response was lost, so replaying it
                    // elsewhere bills the customer twice. ONLY a connect error
                    // proves the upstream never saw the request; anything else
                    // (a timeout, or a connection dropped after the request was
                    // written) is a post-send failure and is never failed over.
                    // This is fail-safe: we never replay a request that was
                    // already sent, which prevents double upstream billing.
                    // A FIRST-BYTE timeout is the opposite of a connect error —
                    // the request was written — so it takes this same path (and
                    // is NOT silently upgraded to "never reached").
                    let never_reached_upstream = match &e {
                        crate::proxy::provider_client::SendError::Transport(re) => re.is_connect(),
                        crate::proxy::provider_client::SendError::FirstByteTimeout { .. } => {
                            // Recorded HERE and now: this path can return early
                            // (see the 502 branch below), which used to mean a
                            // first-byte timeout incremented NOTHING — so an
                            // alert on it could never fire.
                            crate::admin::metrics::record_upstream_first_byte_timeout(
                                &cand.provider_id,
                            );
                            false
                        }
                    };
                    if !never_reached_upstream {
                        warn!(
                            trace_id = %ctx.trace_id,
                            provider_id = %cand.provider_id,
                            error = %e,
                            "upstream transport error after the request was sent; NOT failing over (double-billing risk)"
                        );
                        ctx.status_code = 502;
                        return short_circuit(session, 502, "upstream_transport_error").await;
                    }
                    debug!(
                        provider_id = %cand.provider_id,
                        error = %e,
                        never_reached_upstream,
                        "provider send failed; trying next candidate"
                    );
                }
            }

            // Record a failover retry for the candidates we fall through from
            // HERE (Oracle correction #5). NOT every one: the five early `continue`
            // paths above (provider missing its config, unparseable endpoint, no
            // api-key, `keys.choose` returning None) leave the loop without reaching
            // this line, and so does the 502 short-circuit. Those are "skipped
            // candidates", not "retried the request", which is why they are not
            // counted here — but the counter's documented meaning ("failover
            // retries") is therefore narrower than a reader would assume, and
            // whether the skips deserve their own counter is an open question
            // (batch 6).
            if let (Some(t), Some(m)) = (ctx.tenant.as_ref(), ctx.model_key.as_deref()) {
                crate::admin::metrics::record_retry(&t.id, m, "terminate_loop");
            } else if let Some(t) = ctx.tenant.as_ref() {
                crate::admin::metrics::record_retry(&t.id, "", "terminate_loop");
            }
        }

        // ── Post-loop: all candidates exhausted ──────────────────────────
        //
        // Design §6: if the LAST candidate failure was an admission (capacity)
        // error, respond 503 + `Retry-After` (a conservative hint that a retry
        // might find capacity). Otherwise (real upstream error), keep the
        // EXISTING behaviour (map last_status to a gateway response).
        if last_failure_was_admission {
            ctx.status_code = 503;
            // Retry-After = min queue_wait_timeout_ms / 1000 (at least 1s).
            let retry_after_secs = (min_admission_wait_ms.unwrap_or(2000) / 1000).max(1);
            info!(
                trace_id = %ctx.trace_id,
                retry_after = retry_after_secs,
                error = ?last_error,
                "all candidates exhausted on admission (capacity); 503 + Retry-After"
            );
            let body = Bytes::from(
                "{\"error\":{\"message\":\"admission_denied\",\
                 \"type\":\"proxy_error\",\"detail\":\"all providers at concurrency capacity\"}}",
            );
            session.set_keepalive(None);
            let mut resp_header = ResponseHeader::build(503, Some(3))?;
            resp_header.insert_header("Content-Type", "application/json")?;
            resp_header.insert_header("Retry-After", retry_after_secs.to_string())?;
            resp_header.insert_header("Content-Length", body.len().to_string())?;
            resp_header.insert_header("X-Hydra-Trace-Id", &ctx.trace_id)?;
            session
                .write_response_header(Box::new(resp_header), false)
                .await?;
            session.write_response_body(Some(body), true).await?;
            return Ok(true);
        }

        // All candidates exhausted (§4.1 final branch). Map the last status to
        // a gateway response: provider-surfaced errors are forwarded verbatim
        // when they carry a useful code (e.g. 404/401/429), otherwise 502.
        ctx.status_code = last_status;
        let reason = match last_status {
            400 | 401 | 403 | 404 | 409 | 413 | 422 => "provider_error",
            429 => "provider_rate_limited",
            _ => "all_proxies_failed",
        };
        info!(
            trace_id = %ctx.trace_id,
            status = last_status,
            error = ?last_error,
            "all candidates exhausted; returning last provider status"
        );
        // Forward a compact JSON error echoing the upstream code so clients see
        // a structured error rather than an empty gateway response.
        let body = Bytes::from(format!(
            "{{\"error\":{{\"message\":\"{reason}\",\"type\":\"proxy_error\",\"upstream_status\":{last_status}}}}}"
        ));
        session.set_keepalive(None);
        // respond_error_with_body maps non-standard codes onto its own; use the
        // explicit header writer when we must preserve a specific upstream code.
        if (400..=599).contains(&last_status) {
            let mut resp_header = ResponseHeader::build(last_status, Some(2))?;
            resp_header.insert_header("Content-Type", "application/json")?;
            resp_header.insert_header("Content-Length", body.len().to_string())?;
            resp_header.insert_header("X-Hydra-Trace-Id", &ctx.trace_id)?;
            session
                .write_response_header(Box::new(resp_header), false)
                .await?;
            session.write_response_body(Some(body), true).await?;
        } else {
            session.respond_error(502).await?;
        }
        Ok(true)
    }

    // -----------------------------------------------------------------------
    // upstream_peer — trait-mandatory sentinel. NEVER called: request_filter
    // returns Ok(true), so Pingora never reaches the upstream dial path.
    // -----------------------------------------------------------------------
    async fn upstream_peer(
        &self,
        _session: &mut Session,
        _ctx: &mut RequestContext,
    ) -> PingoraResult<Box<HttpPeer>> {
        // Oracle correction #9: a real (inert) peer, not unreachable!(), so an
        // accidental call never panics the worker.
        Ok(Box::new(HttpPeer::new("127.0.0.1:0", false, String::new())))
    }

    // -----------------------------------------------------------------------
    // logging — §6.6: latency/usage → UsageSink.record
    // -----------------------------------------------------------------------
    // KEPT UNCHANGED from the stream-through design: it finalises ctx.scanner
    // (populated during the stream-back loop in request_filter) into ctx.usage,
    // then emits metrics + the usage record + token-window accounting.
    async fn logging(
        &self,
        session: &mut Session,
        _e: Option<&PingoraError>,
        ctx: &mut RequestContext,
    ) where
        Self::CTX: Send + Sync,
    {
        let latency_ms = ctx.started_at.elapsed().as_millis() as u64;
        let status = if ctx.status_code > 0 {
            ctx.status_code
        } else {
            session.response_written().map_or(0, |r| r.status.as_u16())
        };
        // Finalise the usage scanner (populated during the SSE stream-back).
        let usage = std::mem::replace(
            &mut ctx.scanner,
            hydra_core::sse::UsageScanner::new(hydra_core::model::ProviderKind::Generic),
        )
        .finalize();
        ctx.usage = usage.clone();

        // Metrics (§17): request counter + latency histogram + token usage.
        //
        // One sample per proxied request that resolved to a tenant — including
        // failure paths (all candidates failed, routing error, timeout, capacity
        // exhausted) where no provider was selected. When no provider was
        // selected the `provider` label is the empty string `""`, keeping the
        // label cardinality unchanged.
        //
        // Two categories are NOT recorded:
        // - `tenant=None` (auth / tenant-resolution failure): the request never
        //   became a "proxied" request from the tenant's perspective.
        // - Tenant-API requests (`tenant_api_endpoint` is Some): they set
        //   `ctx.tenant` for attribution but deliberately leave `ctx.selected`
        //   unset (see `tenant_api::dispatch`); a tenant's own control-plane
        //   call must not be billed to it.
        if ctx.tenant_api_endpoint.is_none() {
            if let Some(tenant) = ctx.tenant.as_ref() {
                let model = ctx.model_key.clone().unwrap_or_default();
                let provider = ctx.selected.as_ref().map_or("", |s| s.provider_id.as_str());
                let elapsed = ctx.started_at.elapsed().as_secs_f64();

                crate::admin::metrics::record_request(&tenant.id, provider, &model, status);
                crate::admin::metrics::record_request_duration(
                    &tenant.id, provider, &model, elapsed,
                );

                // Token usage + TTFT are only meaningful when a provider was
                // actually selected (i.e. the upstream answered with a streamable
                // response).
                if let Some(sel) = ctx.selected.as_ref() {
                    if let Some(u) = usage.as_ref() {
                        if let Some(p) = u.tokens_in {
                            crate::admin::metrics::record_tokens(
                                &tenant.id,
                                &sel.provider_id,
                                &model,
                                "prompt",
                                p,
                            );
                        }
                        if let Some(c) = u.tokens_out {
                            crate::admin::metrics::record_tokens(
                                &tenant.id,
                                &sel.provider_id,
                                &model,
                                "completion",
                                c,
                            );
                        }
                        if let Some(cached) = u.cache_hit_tokens {
                            crate::admin::metrics::record_cached_tokens(
                                &tenant.id,
                                &sel.provider_id,
                                &model,
                                cached,
                            );
                        }
                    }
                    // TTFT histogram (only when a first chunk was observed).
                    if let Some(ttft_ms) = ctx.ttft_ms {
                        crate::admin::metrics::record_ttft(
                            &tenant.id,
                            &sel.provider_id,
                            &model,
                            ttft_ms as f64 / 1000.0,
                        );
                    }
                }
            }
        }

        // Record into the sink (fire-and-forget). Only when we actually
        // selected a provider (i.e. forwarded something).
        //
        // ORDER — this call stays AFTER the token charge above, and the swap was
        // tried and WITHDRAWN (2026-10-05). The theory was that a quota decision
        // must not queue behind an analytics write, since CI had shown the shared
        // token sample still absent 100 ms+ after the response (that is how
        // `integration/test_cluster_limits.py` C3 went red while the
        // admission-time count legs passed). The theory is REFUTED by the code
        // contract — `usage::engine`'s `UsageSink::record` "MUST return
        // immediately: implementations buffer internally and flush
        // asynchronously, never blocking the caller" — and by measurement: with
        // the charge on EITHER side of this call the drill reads the same 0.4 ms
        // (C3 now reports that number on every run, through
        // `keys_matching_fast`; the 0.10 s an earlier comment quoted was the
        // drill helper's own 2×50 ms sleeps, not the product). The cause of that
        // CI gap is therefore still UNKNOWN — a starved `logging` phase under
        // load and a lost Redis write are both still open, and the second is now
        // visible as a `token-usage record failed` warning.
        if let (Some(tenant), Some(sel)) = (ctx.tenant.as_ref(), ctx.selected.as_ref()) {
            let model = ctx.model_key.clone().unwrap_or_default();
            let masked = ctx.client_api_key.as_ref().map(|k| mask_key(k));
            // Attribution for the usage row: the USER hierarchy behind the
            // request, taken from the principal the INTERNAL api-key path already
            // resolved (`ctx.principal`) — never re-derived from the masked key,
            // and never invented: a request this path did not resolve (an
            // unknown/revoked key answered earlier, or a path that carries no
            // principal) lands with all three dimensions NULL. The three levels
            // are stored side by side so `/usage?group_by=user|user_group|api_key`
            // can bucket on any of them without a join.
            let (user_id, user_group_id, api_key_id) = match ctx.principal.as_ref() {
                Some(p) => (
                    Some(p.user_id.clone()),
                    Some(p.user_group_id.clone()),
                    Some(p.api_key_id.clone()),
                ),
                None => (None, None, None),
            };
            let now_iso = now_iso8601();
            let record = hydra_core::model::UsageRecord {
                tenant_id: tenant.id.clone(),
                provider_id: sel.provider_id.clone(),
                model_key: model,
                client_api_key_masked: masked,
                user_id,
                user_group_id,
                api_key_id,
                status_code: status,
                // Preserve None (→ NULL): a provider that does not report a
                // dimension must not masquerade as a zero count.
                tokens_in: usage.as_ref().and_then(|u| u.tokens_in),
                tokens_out: usage.as_ref().and_then(|u| u.tokens_out),
                cache_hit_tokens: usage.as_ref().and_then(|u| u.cache_hit_tokens),
                latency_ms,
                // Passed through as `Option`: "not measured" must stay NULL. The token
                // fields below already follow that rule ("a provider that does not
                // report a dimension must not masquerade as a zero count"), and writing
                // 0 here made a NON-streaming 2xx indistinguishable from a first byte
                // that arrived in under a millisecond.
                forward_latency_ms: ctx.forward_latency_ms,
                ttft_ms: ctx.ttft_ms,
                upstream_host: ctx.upstream_host.clone(),
                error: _e.map(|e| e.to_string()),
                trace_id: ctx.trace_id.clone(),
                created_at: now_iso,
            };
            // Fire-and-forget; the sink buffers internally.
            let _ = self.state.sink.record(record).await;
        }

        // Token-window accounting in the logging phase (§10.3). It lands AFTER
        // the response, so it is the charge — never the decision — that a
        // follow-up arriving within a few milliseconds can overtake: the drill
        // measures that gap on every run (`integration/test_cluster_limits.py`
        // C3, 0.4 ms on an idle machine) instead of assuming it is zero.
        // The limiter needs a single total-token quantity; derive it locally from
        // the neutral fields (the metering record stores no derived total).
        // `saturating_add`, not `+`: both operands are u64 straight out of the
        // upstream's own JSON, and there is no `[profile]` setting
        // `overflow-checks` in this workspace, so a release build WRAPS. An
        // upstream (or a rewritten OpenAI-compatible gateway) reporting
        // `tokens_in: u64::MAX` would then make the total come out near zero and
        // the request would consume almost no token budget — quota and billing
        // bypassed, in the fail-open direction. Saturation instead charges the
        // whole budget, which is the safe side.
        let total = usage
            .as_ref()
            .map(|u| {
                u.tokens_in
                    .unwrap_or(0)
                    .saturating_add(u.tokens_out.unwrap_or(0))
            })
            .unwrap_or(0);
        if total > 0 {
            if let (Some(tenant), Some(sel), Some(model)) = (
                ctx.tenant.as_ref(),
                ctx.selected.as_ref(),
                ctx.model_key.as_deref(),
            ) {
                let masked = ctx.client_api_key.as_ref().map(|k| mask_key(k));
                let match_ctx = MatchCtx {
                    api_key: masked.as_deref(),
                    api_key_raw: ctx.client_api_key.as_deref(),
                    model: Some(model),
                    tenant: Some(&tenant.id),
                    provider: Some(&sel.provider_id),
                };
                // The generation the GATES used, not whatever is current now. Falls back to the
                // fresh snapshot only for callers that never pinned one (none in the request path).
                let cfg_now;
                let roles: &[hydra_core::model::LimitRole] = match ctx.cfg.as_deref() {
                    Some(pinned) => &pinned.limit_roles,
                    None => {
                        cfg_now = self.state.store.snapshot();
                        &cfg_now.limit_roles
                    }
                };
                self.state
                    .limiter
                    .add_tokens(roles, &match_ctx, total, Instant::now())
                    .await;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// HydraProxy helpers
// ---------------------------------------------------------------------------

impl HydraProxy {
    /// Attribute a provider-side failure to the host or pair scope. Model-less
    /// passthrough requests never touch the breaker.
    fn record_upstream_failure(&self, provider_id: &str, model_key: Option<&str>, host: bool) {
        let model = model_key.filter(|m| !m.is_empty());
        let use_host = host || self.state.proxy.breaker.scope == BreakerScope::Provider;
        if use_host {
            self.state.breaker.on_failure(provider_id);
        } else if let Some(model) = model {
            self.state.breaker.on_pair_failure(provider_id, model);
        }
        // Pair scope + model-less passthrough: no pair exists, so no event.
    }

    /// Record a completed real response for the attempted `(provider, model)`
    /// pair (and reset the host streak). In provider-rollback scope a
    /// model-less passthrough success clears the HOST streak; in pair scope it
    /// has no pair to clear and deliberately stays out of the breaker.
    fn record_upstream_success(&self, provider_id: &str, model_key: Option<&str>) {
        if let Some(model) = model_key.filter(|m| !m.is_empty()) {
            self.state.breaker.on_success_for(provider_id, model);
        } else if self.state.proxy.breaker.scope == BreakerScope::Provider {
            self.state.breaker.on_host_success(provider_id);
        }
    }

    /// Stream a successful provider response back to the downstream `Session`
    /// chunk-by-chunk, scanning each chunk for SSE usage with `ctx.scanner`
    /// (terminate-mode §4.1 ⑧). Keeps the connection from being reused for
    /// keep-alive (SSE/LLM responses are long-lived) and writes a terminal EOS.
    ///
    /// Returns an error if any downstream write fails — the caller treats that
    /// as a non-retryable mid-stream failure (the header was already sent).
    async fn stream_response(
        &self,
        session: &mut Session,
        ctx: &mut RequestContext,
        mut resp: reqwest::Response,
        _tenant_id: &str,
        provider_id: &str,
    ) -> PingoraResult<()> {
        // Build the downstream response header from the upstream status.
        let status = resp.status().as_u16();
        // Forward content-type + a small set of useful headers, collected as
        // owned `(String, String)` pairs first so the immutable borrow of
        // `resp` ends before the mutable `resp.chunk()` loop. Strip provider
        // fingerprints (server/via) like the old upstream_response_filter did,
        // plus hop-by-hop / encoding headers that must not be echoed.
        const SKIP: &[&str] = &[
            "server",
            "via",
            "transfer-encoding",
            "content-length",
            "connection",
            // reqwest/hyper already decoded any content-encoding; we ship raw
            // bytes downstream, so do not echo it.
            "content-encoding",
        ];
        let forwarded: Vec<(String, String)> = resp
            .headers()
            .iter()
            .filter(|(name, _)| !SKIP.iter().any(|s| name.as_str().eq_ignore_ascii_case(s)))
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|v| (name.as_str().to_string(), v.to_string()))
            })
            .collect();
        let mut resp_header = ResponseHeader::build(status, Some(8))?;
        for (name, value) in forwarded {
            let _ = resp_header.append_header(name, value);
        }
        let _ = resp_header.insert_header("X-Hydra-Trace-Id", &ctx.trace_id);
        // Body framing (HYDRA-SSE-001): `transfer-encoding` and `content-length`
        // are stripped above (reqwest already decoded the upstream chunks), so
        // without re-declaring chunked Pingora's `init_body_writer_comm` falls
        // back to close-delimited framing. That ends the body only on TCP close;
        // an HTTP proxy that keeps the client connection alive never delivers
        // that close, and the SSE client hangs until its own timeout.
        //
        // Only HTTP/1.1 can carry a transfer coding: h2 frames the body itself
        // (Pingora also strips the header on h2), and an HTTP/1.0 client must
        // stay close-delimited. 204/304 have no body (RFC 9112 §6.1 forbids TE
        // on 204); Pingora forces length-0 framing for them anyway.
        if session.req_header().version == http::Version::HTTP_11 && !matches!(status, 204 | 304) {
            let _ = resp_header.insert_header("Transfer-Encoding", "chunked");
        }

        // Long-lived response — disable keep-alive reuse (Oracle correction #6).
        // `Transfer-Encoding: chunked` and `Connection: close` are legal together:
        // the former delimits the body, the latter forbids reuse.
        session.as_downstream_mut().set_keepalive(None);
        session
            .write_response_header(Box::new(resp_header), false)
            .await?;

        // Stream body chunks: scan for usage (memchr) + write downstream.
        // TTFT (Time To First Token): elapsed from request start → the first
        // response chunk received from the provider. Captured once on the first
        // chunk (design §9.1).
        //
        // Every read is wrapped in the body IDLE bound. This is the replacement
        // for the upstream client's former 300 s *total* deadline, which cut
        // every generation longer than 300 s in half (HTTP 200 + partial SSE,
        // billed in full). An idle window cannot do that: a stream that keeps
        // producing tokens resets it on each chunk, while an upstream that goes
        // silent mid-answer is cut after the window instead of holding a worker
        // forever.
        let idle = Duration::from_secs(self.state.proxy.upstream_stream_idle_timeout_secs);
        let mut first_chunk = true;
        loop {
            let chunk = match tokio::time::timeout(idle, resp.chunk()).await {
                Ok(Ok(Some(chunk))) => chunk,
                // Clean end of body.
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    return Err(pingora_err(format!("upstream stream read error: {e}")));
                }
                Err(_elapsed) => {
                    crate::admin::metrics::record_upstream_stream_idle_timeout(provider_id);
                    // This IS provider-side evidence: the upstream accepted the
                    // request, started answering and then went silent for the whole
                    // window. (The generic mid-stream path below deliberately does
                    // NOT feed the breaker — a downstream write failure usually
                    // means the CLIENT went away, which must not mark a provider
                    // unhealthy. Silence from the upstream has no such ambiguity.)
                    self.record_upstream_failure(provider_id, ctx.model_key.as_deref(), false);
                    return Err(pingora_err(format!(
                        "upstream sent no body byte for {}s mid-stream; closing",
                        self.state.proxy.upstream_stream_idle_timeout_secs
                    )));
                }
            };
            if first_chunk {
                first_chunk = false;
                ctx.ttft_ms = Some(ctx.started_at.elapsed().as_millis() as u64);
            }
            // memchr usage scan over the chunk (zero-alloc common path).
            let _ = ctx.scanner.scan_chunk(chunk.as_ref());
            session.write_response_body(Some(chunk), false).await?;
        }
        // Terminal EOS.
        session.write_response_body(None, true).await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

/// Serialise a tenant model catalog as the OpenAI-compatible directory body
/// (design-tenant-model-catalog §2.2 response example):
/// `{"object":"list","data":[{"id":<model>,"object":"model"}, ...]}`
/// in the deterministic order returned by [`router::accessible_models`] (model
/// asc — the catalog entry order is preserved; only the `id` is exposed to the
/// tenant, never the internal provider topology, design §2.0).
fn catalog_json(entries: &[router::CatalogEntry]) -> Result<Bytes, serde_json::Error> {
    let mut body = String::from("{\"object\":\"list\",\"data\":[");
    for (i, e) in entries.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        body.push_str("{\"id\":");
        // A String always serialises — yields a fully escaped JSON string
        // literal (quotes included), so model keys with special characters
        // cannot corrupt the envelope. `?` propagates the (in practice
        // unreachable) serialisation error instead of panicking.
        body.push_str(&serde_json::to_string(&e.model)?);
        body.push_str(",\"object\":\"model\"}");
    }
    body.push_str("]}");
    Ok(Bytes::from(body))
}

/// Write the local `GET /v1/models` 200 response (design-tenant-model-catalog
/// §2.2, P0). Short-response conventions aligned with `short_circuit` /
/// `stream_response`: keep-alive disabled, explicit response header (Content-
/// Type: application/json + `X-Hydra-Trace-Id`) then body with terminal EOS.
/// Records the status into `ctx.status_code` (defaults to 0, `ctx.rs`) so the
/// logging phase does not fall back to `response_written`. Returns `Ok(true)`
/// so the caller short-circuits the Pingora pipeline — Pingora never dials an
/// upstream itself.
async fn respond_catalog(
    session: &mut Session,
    ctx: &mut RequestContext,
    entries: &[router::CatalogEntry],
) -> PingoraResult<bool> {
    let body = catalog_json(entries)
        .map_err(|e| pingora_err(format!("catalog JSON serialisation: {e}")))?;
    ctx.status_code = 200;
    session.set_keepalive(None);
    let mut resp_header = ResponseHeader::build(200, Some(4))?;
    resp_header.insert_header("Content-Type", "application/json")?;
    resp_header.insert_header("Content-Length", body.len().to_string())?;
    resp_header.insert_header("X-Hydra-Trace-Id", &ctx.trace_id)?;
    session
        .write_response_header(Box::new(resp_header), false)
        .await?;
    session.write_response_body(Some(body), true).await?;
    Ok(true)
}

/// Write a short error response and return `Ok(true)` (short-circuit the
/// pipeline). Mirrors the gateway example's `respond_error_with_body` pattern
/// with a tiny JSON body so clients see a structured error.
async fn short_circuit(session: &mut Session, status: u16, reason: &str) -> PingoraResult<bool> {
    let body = Bytes::from(format!(
        "{{\"error\":{{\"message\":\"{reason}\",\"type\":\"proxy_error\"}}}}"
    ));
    session.set_keepalive(None);
    session.respond_error_with_body(status, body).await?;
    Ok(true)
}

async fn respond_auth_denial(
    session: &mut Session,
    status: u16,
    reason: &str,
) -> PingoraResult<bool> {
    let body = Bytes::from(format!(
        "{{\"error\":{{\"message\":\"{reason}\",\"type\":\"auth_error\"}}}}"
    ));
    session.set_keepalive(None);
    session.respond_error_with_body(status, body).await?;
    Ok(true)
}

/// Like [`short_circuit`], but with the `Retry-After` header `ops.md` §4.2 promises on a
/// `limit_roles` 429: "A `429` returns `Retry-After` reflecting the remainder of the
/// current window". Measured 2026-09-30: the header was missing entirely, so a client
/// following the document had nothing to sleep on and would retry straight into another
/// 429. `wait` is the denying window's remaining time (already computed by the limiter).
async fn short_circuit_rate_limited(
    session: &mut Session,
    reason: &str,
    wait: Option<Duration>,
    trace_id: &str,
) -> PingoraResult<bool> {
    let body = Bytes::from(format!(
        "{{\"error\":{{\"message\":\"{reason}\",\"type\":\"proxy_error\"}}}}"
    ));
    session.set_keepalive(None);
    // Round UP to whole seconds and never send 0: `Retry-After: 0` invites an immediate
    // retry, which is exactly the stampede the window exists to stop.
    let secs = wait.map(|w| w.as_secs().max(1)).unwrap_or(1);
    let mut resp_header = ResponseHeader::build(429, Some(4))?;
    resp_header.insert_header("Content-Type", "application/json")?;
    resp_header.insert_header("Retry-After", secs.to_string())?;
    resp_header.insert_header("Content-Length", body.len().to_string())?;
    resp_header.insert_header("X-Hydra-Trace-Id", trace_id)?;
    session
        .write_response_header(Box::new(resp_header), false)
        .await?;
    session.write_response_body(Some(body), true).await?;
    Ok(true)
}

/// Build a degenerate single-candidate list for **passthrough** requests (no
/// `model` field, `NonRouteStrategy::Passthrough`): the tenant's first live,
/// non-dead provider with weight > 0 and at least one api-key. In terminate
/// mode passthrough is just a one-element failover loop — no upstream_peer /
/// retry-buffer machinery.
///
/// Host-dead exclusion applies in `provider` rollback scope only (where
/// model-less failures are host-accounted); pair scope stays breaker-blind for
/// model-less passthrough because no `(provider, model)` pair exists.
///
/// Returns `None` when no live provider exists (caller maps to 503).
fn passthrough_candidates(
    cfg: &ConfigData,
    tenant_id: &str,
    breaker: &CircuitBreaker,
    scope: BreakerScope,
) -> Option<Vec<Candidate>> {
    let providers = cfg.tenant_providers.get(tenant_id)?;
    let mut pids: Vec<&String> = providers.iter().collect();
    pids.sort(); // deterministic ordering
    for pid in pids {
        if scope == BreakerScope::Provider && breaker.is_host_dead(pid) {
            continue;
        }
        let Some(provider) = cfg.providers.get(pid) else {
            continue;
        };
        // `<= 0`: a deliberate soft-disable (`0`) or an invalid weight (`< 0`) —
        // both unroutable; this path stops at the first eligible provider and does
        // not attribute the drops (see `record_excluded_candidates`).
        if provider.weight <= 0 {
            continue;
        }
        let Some(keys) = cfg.provider_keys.get(pid) else {
            continue;
        };
        if keys.is_empty() {
            continue;
        }
        return Some(vec![Candidate {
            provider_id: pid.clone(),
            endpoint: provider.endpoint.clone(),
            weight: provider.weight,
        }]);
    }
    None
}

/// Take at most one dead pair canary slot for this request. Host-dead
/// providers are revived by the background host probe, not by request traffic;
/// only `DeadTier::Pair` is considered here.
fn take_pair_canary_candidate(
    breaker: &CircuitBreaker,
    dead_candidates: &[DeadCandidate],
    model_key: &str,
) -> Option<Candidate> {
    for d in dead_candidates {
        if d.tier != DeadTier::Pair {
            continue;
        }
        if breaker.canary_take_pair(&d.candidate.provider_id, model_key) {
            return Some(d.candidate.clone());
        }
    }
    None
}

/// Compose the failover order: the canary (when a token was granted) goes
/// FIRST; live SWRR-ordered candidates keep their relative order.
fn canary_order(live: Vec<Candidate>, canary: Option<Candidate>) -> Vec<Candidate> {
    match canary {
        None => live,
        Some(c) => {
            let mut out = Vec::with_capacity(live.len() + 1);
            out.push(c);
            out.extend(live);
            out
        }
    }
}

/// Record one `hydra_candidate_skipped_total` per provider that candidate
/// resolution dropped, so "which provider went quiet" is answerable.
///
/// The reasons are the selection family (`breaker_dead` | `no_key` |
/// `invalid_weight` — `soft_disabled` is deliberately skipped, below); the
/// failover loop records its own, defensive reasons on the same counter (see
/// `admin::metrics::record_candidate_skipped`).
fn record_excluded_candidates(excluded: &[ExcludedCandidate]) {
    for ex in excluded {
        // `soft_disabled` (weight == 0) is a SUPPORTED, deliberate action — the
        // configuration is kept and routing is stopped on purpose (`ops.md`
        // documents it). Counting it per request would make this series track
        // TRAFFIC rather than degradation, and an `increase(...) > 0` rule would
        // fire forever on a fleet configured exactly as intended. So it is
        // deliberately not counted; `invalid_weight` (weight < 0), which
        // `config::validate` already warns can never be selected, is.
        if ex.reason == ExclusionReason::SoftDisabled {
            continue;
        }
        crate::admin::metrics::record_candidate_skipped(&ex.provider_id, ex.reason.as_str());
    }
}

/// Map a [`RouteError`] to its HTTP status (design §7.3).
fn route_error_status(e: RouteError) -> u16 {
    match e {
        RouteError::ModelNotAllowed => 403,
        RouteError::ModelNotFound => 404,
        RouteError::TenantForbidden => 403,
        RouteError::NoAvailableProvider | RouteError::NoAvailableKey => 503,
    }
}

/// Map a [`RouteError`] to a stable reason slug.
fn route_error_reason(e: RouteError) -> &'static str {
    match e {
        RouteError::ModelNotAllowed => "model_not_allowed",
        RouteError::ModelNotFound => "model_not_found",
        RouteError::TenantForbidden => "tenant_forbidden",
        RouteError::NoAvailableProvider => "no_available_provider",
        RouteError::NoAvailableKey => "no_available_key",
    }
}

/// Wrap a plain string into a boxed Pingora [`Error`] (internal-error variant).
fn pingora_err<S: Into<String>>(msg: S) -> Box<PingoraError> {
    use pingora_core::ErrorType::InternalError;
    PingoraError::explain(InternalError, msg.into())
}

/// Current time as an RFC 3339 UTC string (e.g. `2026-08-09T12:34:56Z`).
///
/// `chrono` is available under the `runtime` feature (which `proxy` implies);
/// the sink column is text, so we format here rather than in the pure core
/// (which has no chrono dependency). Second precision matches the sink schema.
fn now_iso8601() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

// ---------------------------------------------------------------------------
// T3 / audit G4 — the downstream domain for tenant resolution.
//
// `request_host` and `resolve_tenant` are PRIVATE, so these tests live here:
// an integration test links `hydra_server` as an external crate and could not
// call them (that is why the plan drops the earlier `tests/h2_authority.rs`).
// `RequestHeader::build`/`set_uri` are public API, so no live h2 connection is
// needed.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use hydra_core::model::Tenant;

    fn tenant(domain: &str) -> Tenant {
        Tenant {
            id: domain.to_string(),
            name: domain.to_string(),
            domain: domain.to_string(),
            cert_key: None,
            cert_file: None,
            enabled: true,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn cfg_with(domains: &[&str]) -> ConfigData {
        let mut cfg = ConfigData::default();
        for d in domains {
            cfg.tenants_by_domain.insert((*d).to_string(), tenant(d));
        }
        cfg
    }

    /// A request header with an optional `Host` and an optional URI.
    fn header(host: Option<&str>, uri: Option<&str>) -> pingora_http::RequestHeader {
        let mut h = pingora_http::RequestHeader::build("GET", b"/v1/chat/completions", None)
            .expect("build request header");
        if let Some(host) = host {
            h.insert_header("host", host).expect("insert host");
        }
        if let Some(uri) = uri.filter(|u| !u.is_empty()) {
            h.set_uri(uri.parse().expect("parse uri"));
        }
        h
    }

    /// The domain actually used for resolution (what `request_filter` computes).
    fn resolved_host(host: Option<&str>, uri: Option<&str>) -> String {
        HydraProxy::request_host(&header(host, uri))
    }

    #[test]
    fn host_header_wins_and_is_kept_verbatim() {
        // h1 behaviour must not change: the raw header value is used, port
        // included (stripping is `resolve_tenant`'s job).
        assert_eq!(
            resolved_host(Some("acme.com"), Some("http://other.com/v1/x")),
            "acme.com"
        );
        // O17 regression guard: the port must survive `request_host` (and be
        // stripped downstream) — simplifying this to "use the value as-is" in
        // `resolve_tenant` would 404 a `Host: acme.com:8443` request.
        assert_eq!(resolved_host(Some("acme.com:8443"), None), "acme.com:8443");
        assert_eq!(
            HydraProxy::resolve_tenant(&cfg_with(&["acme.com"]), "acme.com:8443").map(|t| t.id),
            Some("acme.com".to_string()),
            "the port is stripped before the config lookup"
        );
    }

    #[test]
    fn falls_back_to_the_uri_authority_without_a_host_header() {
        // THE DIAGNOSTIC REPRODUCTION: an h2 request has no `Host` and the
        // domain only in `:authority` (which pingora stores in the URI). Before
        // T3 this resolved to "" ⇒ localhost tenant or 404 unknown_domain.
        assert_eq!(
            resolved_host(None, Some("https://acme.com/v1/chat/completions")),
            "acme.com"
        );
        assert_eq!(
            HydraProxy::resolve_tenant(
                &cfg_with(&["acme.com"]),
                &resolved_host(None, Some("https://acme.com/v1/chat/completions"))
            )
            .map(|t| t.id),
            Some("acme.com".to_string()),
            "the h2 request now reaches its tenant"
        );
        // A port in the authority is dropped by `Authority::host()`.
        assert_eq!(
            resolved_host(None, Some("http://acme.com:8443/v1/x")),
            "acme.com"
        );
        // Case is normalised (config keys are lowercase).
        assert_eq!(
            resolved_host(None, Some("https://ACME.com/v1/x")),
            "acme.com"
        );
    }

    #[test]
    fn ipv6_authority_is_unbracketed_and_falls_back_to_localhost() {
        let host = resolved_host(None, Some("http://[::1]:8080/v1/x"));
        assert_eq!(host, "::1", "brackets must be trimmed, got {host:?}");
        assert!(!host.contains('['), "no bracket may leak into the lookup");

        // `::1` is not a configured domain: it reaches the documented
        // `localhost` fallback rather than producing a garbage domain key. (The
        // port-strip inside `resolve_tenant` splits at the first `:`, which for
        // an IPv6 literal is the empty leading label — the same "no host" path
        // a missing `Host` takes. `localhost` is designed to be permissive, so
        // the fallback is the correct outcome here.)
        assert_eq!(
            HydraProxy::resolve_tenant(&cfg_with(&["localhost"]), &host).map(|t| t.id),
            Some("localhost".to_string()),
            "an IPv6 literal lands on the documented `localhost` fallback"
        );
        assert!(
            HydraProxy::resolve_tenant(&cfg_with(&["::1"]), &host).is_none(),
            "...and it is never matched against a configured domain as-is"
        );
    }

    #[test]
    fn neither_host_nor_authority_yields_the_empty_domain() {
        assert_eq!(resolved_host(None, None), "", "empty ⇒ localhost fallback");
        assert_eq!(
            resolved_host(Some(""), Some("")),
            "",
            "an empty Host is treated as absent"
        );
        // An origin-form URI (h1 request line `/v1/x`) carries no authority.
        assert_eq!(resolved_host(None, Some("http://acme.com")), "acme.com");
    }

    /// Drive the PRODUCTION wiring function (`note_host_authority`) — the exact
    /// one `request_filter` calls. Re-implementing the pairing here would hide a
    /// wiring regression: if the first argument were switched to the RESOLVED
    /// host (`request_host`, which returns `Host` whenever it is present), the
    /// counter would never increment and a copy-based test would still pass.
    // Gated exactly like the test it serves: without a TLS backend there is no
    // `tls.rs` counter to drive, so this helper would be dead code — and under
    // the CI style (`-D warnings`) dead code is an ERROR. Gating the test but not
    // its helper made `--features hydra-server/proxy` fail to lint.
    #[cfg(any(feature = "tls-boringssl", feature = "tls-openssl"))]
    fn note_for(host: Option<&str>, uri: Option<&str>) {
        HydraProxy::note_host_authority(&header(host, uri));
    }

    // The wiring is `#[cfg]`-gated on a TLS backend (the counter lives in
    // `tls.rs`), so the increment assertions below only hold in those builds.
    #[cfg(any(feature = "tls-boringssl", feature = "tls-openssl"))]
    #[test]
    fn host_authority_mismatch_is_counted_but_host_still_wins() {
        // Both present and different: Host wins (the existing priority is
        // preserved)...
        let host = resolved_host(Some("a.com"), Some("http://b.com/v1/x"));
        assert_eq!(host, "a.com", "Host stays authoritative");

        // ...and the disagreement is observable. Read the counter before/after
        // because lib tests share one process-wide registry.
        let before = crate::tls::host_authority_mismatch_count();
        note_for(Some("a.com"), Some("http://a.com/v1/x"));
        assert_eq!(
            crate::tls::host_authority_mismatch_count(),
            before,
            "Host and :authority naming the same domain is NOT a mismatch"
        );
        note_for(Some("a.com"), None);
        assert_eq!(
            crate::tls::host_authority_mismatch_count(),
            before,
            "h1 (no :authority) is not a mismatch"
        );
        note_for(None, Some("http://b.com/v1/x"));
        assert_eq!(
            crate::tls::host_authority_mismatch_count(),
            before,
            "an h2 request without `Host` is not a mismatch either"
        );
        note_for(Some("a.com"), Some("http://b.com/v1/x"));
        assert_eq!(
            crate::tls::host_authority_mismatch_count(),
            before + 1,
            "a real two-source disagreement increments \
             hydra_host_authority_mismatch_total"
        );
        // Case-only differences are not disagreements…
        note_for(Some("acme.com"), Some("http://ACME.com/v1/x"));
        assert_eq!(crate::tls::host_authority_mismatch_count(), before + 1);
        // …and neither is a port on the Host side (the authority never has one,
        // `Authority::host()` drops it): the domain is what must agree.
        note_for(Some("acme.com:8443"), Some("http://acme.com/v1/x"));
        assert_eq!(
            crate::tls::host_authority_mismatch_count(),
            before + 1,
            "`acme.com:8443` vs `acme.com` name the same domain"
        );
        // An IPv6 Host literal vs its (unbracketed) authority is the same host:
        // the authority side arrives as `::1`, and splitting THAT at the first
        // `:` would truncate it to the empty string and count a phantom
        // mismatch.
        note_for(Some("[::1]:8080"), Some("http://[::1]:8080/v1/x"));
        assert_eq!(crate::tls::host_authority_mismatch_count(), before + 1);
    }

    fn cand(id: &str) -> Candidate {
        Candidate {
            provider_id: id.to_string(),
            endpoint: format!("http://{id}"),
            weight: 1,
        }
    }

    #[test]
    fn canary_takes_the_front_slot() {
        let order = canary_order(vec![cand("3")], Some(cand("4")));
        let ids: Vec<&str> = order.iter().map(|c| c.provider_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["4", "3"],
            "the failover loop breaks on first success; the canary must be dialled first"
        );
    }

    #[test]
    fn no_token_leaves_only_live_candidates() {
        let order = canary_order(vec![cand("3")], None);
        let ids: Vec<&str> = order.iter().map(|c| c.provider_id.as_str()).collect();
        assert_eq!(ids, vec!["3"]);
    }

    #[test]
    fn pair_canary_is_single_flight_and_ignores_host_tier() {
        let b = CircuitBreaker::new(hydra_core::breaker::BreakerConfig::new(1))
            .with_canary_tuning(Duration::ZERO, Duration::from_secs(60));
        b.on_pair_failure("p_pair", "m1");
        let dead = vec![
            DeadCandidate {
                candidate: cand("p_host"),
                tier: DeadTier::Host,
            },
            DeadCandidate {
                candidate: cand("p_pair"),
                tier: DeadTier::Pair,
            },
        ];
        let taken = take_pair_canary_candidate(&b, &dead, "m1").expect("pair canary");
        assert_eq!(taken.provider_id, "p_pair");
        assert!(
            take_pair_canary_candidate(&b, &dead, "m1").is_none(),
            "second request inside the interval gets no pair token"
        );
    }
}
