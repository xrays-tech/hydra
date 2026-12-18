//! Self-hosted `/metrics` registry + `record_*` helpers (design §17).
//!
//! All metrics are registered on the `prometheus` **default registry** and
//! rendered by the [`crate::admin::AdminService`] `/metrics` handler. They are
//! initialised once (process-wide `OnceLock`); a registration conflict
//! downgrades the whole set to no-ops rather than panicking — the same
//! conflict-tolerant philosophy as the W4b `tls::mismatch_counter`.
//!
//! ## Catalogue (design §17 — ALL implemented)
//!
//! | metric | type | labels | recorded where |
//! |--------|------|--------|----------------|
//! | `hydra_requests_total` | counter | tenant, provider, model, status | proxy `logging` |
//! | `hydra_request_duration_seconds` | histogram | tenant, provider, model | proxy `logging` |
//! | `hydra_upstream_duration_seconds` | histogram | provider, model | proxy `upstream_response_filter` |
//! | `hydra_retries_total` | counter | tenant, model, stage | proxy `fail_to_connect`/`error_while_proxy` |
//! | `hydra_tokens_total` | counter | tenant, provider, model, kind | proxy `logging` |
//! | `hydra_auth_decisions_total` | counter | tenant, verdict, source | proxy `request_filter` |
//! | `hydra_tenant_api_usage_query_total` | counter | source, group_by, result | `tenant_api::handlers::usage` |
//! | `hydra_tenant_api_usage_query_seconds` | histogram | source | `tenant_api::handlers::usage` |
//! | `hydra_tenant_api_requests_total` | counter | endpoint, status | `tenant_api` response writers |
//! | `hydra_tenant_api_auth_failures_total` | counter | reason | `tenant_api::dispatch` gate |
//! | `hydra_tenant_api_auth_latency_seconds` | histogram | — | `tenant_api::dispatch` gate |
//! | `hydra_tenant_api_throttled_total` | counter | scope | `tenant_api::limit` |
//! | `hydra_invalidation_consumer_applied_id` | gauge | node | `cluster::events` consumer |
//! | `hydra_invalidation_consumer_lag_events` | gauge | node | `cluster::events` consumer |
//! | `hydra_invalidation_consumer_stalled_seconds` | gauge | node | `cluster::events` consumer (**the alerting signal**) |
//! | `hydra_breaker_dead` | gauge | provider | aggregate host-or-pair dead |
//! | `hydra_breaker_pair_dead` | gauge | provider, model | `(provider, model)` pair dead |
//! | `hydra_breaker_state_transitions_total` | counter | provider, to | aggregate breaker `on_failure`/`on_success` |
//! | `hydra_breaker_pair_state_transitions_total` | counter | provider, model, to | pair trip/revive (dead/alive) |
//! | `hydra_canary_attempts_total` | counter | outcome | real-traffic pair canary grants (outcome=granted) |
//! | `hydra_limit_rejected_total` | counter | tenant, role, dim | proxy `request_filter` (429). **`dim` is `count` or `tokens`** (measured 2026-09-30: the plural is the real value, so a rule written on `dim="token"` would never fire) |
//! | `hydra_sni_host_mismatch_total` | counter | — | `tls::note_sni_host_mismatch` (W4b) |
//! | `hydra_route_errors_total` | counter | tenant, reason | proxy `request_filter` (route err) |
//! | `hydra_sticky_hit_total` | counter | — | proxy candidate ordering (session affinity pinned the provider; T7b) |
//! | `hydra_ttft_seconds` | histogram | tenant, provider, model | proxy `logging` (time to first token) |
//! | `hydra_cached_tokens_total` | counter | tenant, provider, model | proxy `logging` (prompt-cache hits) |
//! | `hydra_permit_inflight` | gauge | provider | admission module (set on acquire/release) |
//! | `hydra_permit_available` | gauge | provider | admission module (capacity − inflight) |
//! | `hydra_queue_depth` | gauge | provider | admission module (current waiters) |
//! | `hydra_queue_wait_seconds` | histogram | provider | admission module (permit-acquired) |
//! | `hydra_queue_drops_total` | counter | provider, reason | admission module (denied acquire) |
//! | `hydra_admission_decisions_total` | counter | provider, outcome | admission module |
//! | `hydra_admission_resizes_total` | counter | provider | admission module (hot-reload generations swapped, decision item D-14 — implemented 2026-10-09) |
//! | `hydra_config_snapshot_stale` | gauge | — | `ConfigStore` reload outcome (1 = last reload failed, snapshot stale; mirrored to `/metrics` from `store.snapshot_stale()`) |
//! | `hydra_config_reload_total` | counter | source, changed | `ConfigStore` reload (source=local\|pubsub\|poll, changed=true\|false) |
//! | `hydra_config_reload_duration_seconds` | histogram | — | `ConfigStore` reload wall-clock duration (no-op and failed reloads included; lock wait excluded) |
//! | `hydra_config_rows_loaded` | gauge | — | entities in the last successfully swapped `ConfigData` snapshot (unchanged on no-op/failure) |
//! | `hydra_config_notify_total` | counter | result | `ConfigStore` local-change fanout (result=ok\|error) |
//! | `hydra_config_version` | gauge | — | `ConfigStore` (local last-applied revision) |
//! | `hydra_config_watch_last_ok_unixtime` | gauge | — | `cluster::config_bus` watcher (unix seconds of the last completed poll tick / handled pub/sub message; alert when `time() - gauge > 3× poll interval`) |
//! | `hydra_config_watch_restarts_total` | counter | task | `cluster::config_bus` supervisor (a supervised watcher task panicked/ended and was restarted; task=pubsub\|poll) |
//! | `hydra_config_bus_lagged_total` | counter | — | `cluster::config_bus` broadcast receiver (`RecvError::Lagged`; messages skipped before they could be read, followed by an immediate revision probe/reload) |
//! | `hydra_config_reload_coalesced_total` | counter | — | `cluster::config_bus` reload debounce (well-formed pub/sub notifications folded into a reload already pending; suppressed full rebuilds, not data loss) |
//! | `hydra_listener_bound` | gauge | protocol | startup self-check in `main` (1 = the configured listener really accepts) |
//! | `hydra_listener_misconfig_total` | counter | kind | `listeners::plan` notes (certs without a TLS port / a TLS port without certs) |
//! | `hydra_usage_records_dropped_total` | counter | reason | usage sink (`channel_full` / `channel_closed` / `retention_cap`) |
//! | `hydra_mid_stream_errors_total` | counter | provider | proxy `stream_response` (mid-stream write/read failure after 200 sent) |
//! | `hydra_candidate_skipped_total` | counter | provider, reason | candidates dropped before any attempt — SELECTION (breaker_dead \| no_key; deliberate soft-disables are NOT counted, invalid_weight cannot occur) and the defensive failover-loop set (missing_config \| bad_endpoint \| no_key \| no_usable_key) |
//! | `hydra_listener_tenant_certs` | gauge | — | `tls::follow_snapshot` (certs in the current snapshot) |
//! | `hydra_upstream_first_byte_timeout_total` | counter | provider | proxy send path (upstream accepted, then sent no headers within the bound) |
//! | `hydra_upstream_stream_idle_timeout_total` | counter | provider | proxy stream path (upstream sent headers, then no body byte within the idle bound) |
//! | `hydra_invalidation_trimmed_total` | counter | — | invalidation stream trim task (entries dropped; whether or not a bump was needed) |
//! | `hydra_invalidation_generation_bumps_total` | counter | — | invalidation stream trim task (drops that a live consumer had NOT applied ⇒ consumers must treat old cached state as unsafe) |
//! | `hydra_admin_auth_failures_total` | counter | result | failed credential checks on the admin port, per GATE (result=<gate>_denied|<gate>_throttled, gate=admin|cluster) |
//! | `hydra_admin_audit_write_total` | counter | result | best-effort `admin_audit` insert outcomes (result=ok\|error); an error means audit coverage is degraded, the mutation response is unaffected |
//! | `hydra_admin_audit_deleted_total` | counter | — | `admin_audit` retention task (rows deleted older than `HYDRA_ADMIN_AUDIT_RETENTION_DAYS`; `0` keeps forever) |
//!
//! The record helpers tolerate a `None` handle (failed registration) by becoming
//! a cheap no-op, so instrumentation can never break the hot path. The
//! `hydra_sni_host_mismatch_total` counter is owned by the W4b `tls` module
//! (registered there); it shares the same default registry and thus appears on
//! `/metrics` automatically once a TLS backend is compiled in.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use prometheus::{
    register_histogram, register_histogram_vec, register_int_counter, register_int_counter_vec,
    register_int_gauge, register_int_gauge_vec, Histogram, HistogramVec, IntCounter, IntCounterVec,
    IntGauge, IntGaugeVec,
};
use serde::Serialize;

/// Histogram buckets for latency: 5 ms → 120 s (LLM requests are slow).
const LATENCY_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
];

/// Full-config reload cost buckets: 1 ms → 10 s. The upper half is the
/// 150k-row full-reload trade-off; the lower half is the ordinary no-op/gate.
const CONFIG_RELOAD_BUCKETS: &[f64] = &[
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Shared `hydra_lock` acquisition buckets: 1 ms → 30 s. One acquisition is a
/// `BEGIN` + a seed + a `SELECT … FOR UPDATE` on a healthy DB, so the low
/// buckets are the normal case; the top of the range is the configured
/// `HYDRA_DB_LOCK_TIMEOUT_MS` (5 s default) and the ~3× retry budget
/// (≈15 s) that `begin_write_loop` can spend before it surfaces `503`.
const DB_WRITE_ACQUIRE_BUCKETS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// All `hydra_*` metric handles (minus the tls-owned SNI counter). Registered
/// exactly once against the default registry.
struct Metrics {
    requests: IntCounterVec,
    request_duration: HistogramVec,
    upstream_duration: HistogramVec,
    retries: IntCounterVec,
    tokens: IntCounterVec,
    auth_decisions: IntCounterVec,
    /// E3 usage reads, by store / grouping / outcome (`result` includes
    /// `decode_error`, which the tenant sees only as "unavailable").
    tenant_api_usage_query: IntCounterVec,
    /// E3 usage-read latency, by store. A wide window is what makes this move,
    /// and it is the signal behind the `HYDRA_TENANT_API_USAGE_MAX_WINDOW_DAYS`
    /// knob.
    tenant_api_usage_query_seconds: HistogramVec,
    /// Every tenant-API response, by endpoint and status. This is the entry
    /// traffic view; it deliberately does NOT feed `hydra_requests_total`, which
    /// is the billed data-plane family.
    tenant_api_requests: IntCounterVec,
    /// Token-gate failures by reason. The reason vocabulary is low-cardinality
    /// and never contains a token.
    tenant_api_auth_failures: IntCounterVec,
    /// Token-gate latency. The gate is documented as zero-I/O (it reads the
    /// config snapshot); this is the regression detector for that claim.
    tenant_api_auth_latency: Histogram,
    /// Requests the tenant-API limiters refused, by dimension.
    tenant_api_throttled: IntCounterVec,
    /// Per-node consumer watermark (the barrier's data source), and how long it
    /// has been standing still.
    invalidation_consumer_applied_id: IntGaugeVec,
    invalidation_consumer_lag_events: IntGaugeVec,
    invalidation_consumer_stalled_seconds: IntGaugeVec,
    catalog_requests: IntCounterVec,
    breaker_dead: IntGaugeVec,
    breaker_pair_dead: IntGaugeVec,
    breaker_transitions: IntCounterVec,
    breaker_pair_transitions: IntCounterVec,
    canary_attempts: IntCounterVec,
    limit_rejected: IntCounterVec,
    route_errors: IntCounterVec,
    /// Time To First Token (request start → first response chunk).
    ttft: HistogramVec,
    /// Prompt-cache hit token count (OpenAI cached_tokens / Anthropic
    /// cache_read_input_tokens).
    cached_tokens: IntCounterVec,
    // ── Admission control (design-admission-queue §10) ───────────────────
    /// In-flight permits per provider (held = actively sending/streaming).
    permit_inflight: IntGaugeVec,
    /// Available (free) permits per provider.
    permit_available: IntGaugeVec,
    /// Current queued waiters per provider.
    queue_depth: IntGaugeVec,
    /// Queue wait time histogram (time spent waiting for a permit).
    queue_wait: HistogramVec,
    /// Queue drops (denied acquire) by reason.
    queue_drops: IntCounterVec,
    /// Hot-reload generation swaps (decision item D-14 — implemented 2026-10-09):
    /// one per provider per configuration change applied via `ProviderGate::resize_to`.
    /// See `record_admission_resize`.
    admission_resizes: IntCounterVec,
    /// Admission decisions by outcome.
    admission_decisions: IntCounterVec,
    // ── Mid-stream observability (P2-9) ─────────────────────────────────
    /// Mid-stream errors: a chunk read/write failed AFTER the 200 + first
    /// chunk was already sent to the client (failover impossible).
    mid_stream_errors: IntCounterVec,
    candidate_skipped: IntCounterVec,
    /// 1 = the last post-write `reload_all` failed and the in-memory
    /// snapshot is stale (later admin writes may have silently not taken
    /// effect). Alert on this (audit §3.14).
    config_snapshot_stale: IntGauge,
    /// Config reload attempts by trigger source (`local` / `pubsub` / `poll`)
    /// and whether the served snapshot actually changed. A steady stream of
    /// `changed="false"` polls is the cheap-probe steady state, not an error.
    config_reload: IntCounterVec,
    /// Wall-clock time of every reload attempt (no-op and failed included).
    /// The timer starts inside `reload_with_source`, after the reload guard is
    /// acquired: lock contention is measured by `storage_busy`, not here.
    config_reload_duration: Histogram,
    /// Entities in the last successfully swapped snapshot. Leaves the previous
    /// value on a no-op or failed reload because no new snapshot was applied.
    config_rows_loaded: IntGauge,
    /// Cross-node notification outcomes (`result=ok|error`). An error here is
    /// logged but never fails the write/reload; the poller is the backstop.
    config_notify: IntCounterVec,
    /// Local last-applied config revision (the same value `store.version()`
    /// returns). Compare with a peer's gauge to spot a node that stopped
    /// converging.
    config_version: IntGauge,
    /// Unix seconds when the config watcher last completed a poll tick or
    /// handled a well-formed pub/sub message. A frozen value means the detached
    /// watcher task died (a panic in a hook or in the Redis client/SELECT loop)
    /// while `/metrics` — served by a different task — keeps answering.
    config_watch_last_ok_unixtime: IntGauge,
    /// How many times a supervised config-watch task had to be restarted after
    /// it panicked or ended unexpectedly, by task (`pubsub` | `poll`). A
    /// non-zero rate is the alertable form of "the watcher died and was revived";
    /// without it a crash-loop was only a log line.
    config_watch_restarts: IntCounterVec,
    /// Messages the config-bus broadcast receiver skipped because it lagged
    /// behind the ring buffer. A non-zero rate is a subscriber that needs the
    /// immediate watermark reconciliation (not just the next poll tick).
    config_bus_lagged: IntCounter,
    /// Well-formed pub/sub notifications that arrived while a reload was
    /// already pending and were folded into it by the trailing debounce. A
    /// non-zero rate is expected under write bursts; it measures full snapshot
    /// rebuilds the coalescer avoided, not lost changes (the pending reload
    /// still reads the latest shared revision).
    config_reload_coalesced: IntCounter,
    /// Usage records the sink dropped, by reason. Billing data loss must be
    /// alertable, not just a WARN in the log (audit §3.9).
    usage_dropped: IntCounterVec,
    /// Control-channel poll outcomes (result=ok|error).
    control_poll: IntCounterVec,
    /// Entries dropped from the invalidation stream by the trim task, whether or
    /// not a generation bump was needed.
    ///
    /// With `invalidation_generation_bumps_total` this separates "we are trimming
    /// steadily because the fleet is busy" from "we are dropping events somebody
    /// had not read" — the two used to be the same event, and the whole chain was
    /// invisible.
    /// Failed admin-token attempts by outcome. Before this existed the admin
    /// gate had no counter at all and logged at `debug!` (filtered out at the
    /// shipped `RUST_LOG=info`), so a brute-force run against the single secret
    /// gating every provider key was completely invisible.
    admin_auth_failures: IntCounterVec,
    /// Best-effort `admin_audit` insert outcomes (`result=ok|error`). An error
    /// means audit coverage is degraded; the mutation response is unaffected.
    admin_audit_write: IntCounterVec,
    /// Rows deleted by the `admin_audit` retention task. A stuck or zero value
    /// with a non-zero row count is the signal that the window is disabled
    /// (`0` = keep forever) or cleanup is failing (see the retention WARN log).
    admin_audit_deleted: IntCounter,
    invalidation_trimmed: IntCounter,
    /// Trims that dropped an entry a LIVE consumer had not applied. Each one
    /// means consumers must treat cached state derived from the stream tail as
    /// unsafe, so a non-zero rate here means real convergence loss — or an event
    /// rate above `maxlen / trim_interval` with a consumer that cannot keep up.
    invalidation_generation_bumps: IntCounter,
    /// Session-affinity (T7b, plan §3.4 step 4) provider selections: a routed
    /// request whose provider choice was pinned by its session header instead
    /// of being ordered by SWRR. A rate of 0 with `HYDRA_SESSION_AFFINITY` on
    /// simply means no client presents a session header (or no principal
    /// resolved) — the feature is inert, not broken.
    sticky_hits: IntCounter,
    // ── Downstream listener topology (审核四 P4) ─────────────────────────
    /// 1 = the configured listener was verified to accept connections at
    /// startup (protocol=plain|tls); 0 = configured but NOT accepting — the
    /// shape of the 2026-09-16 outage (process healthy, data plane deaf).
    listener_bound: IntGaugeVec,
    /// Config combinations that leave certificates unserved or a configured
    /// port unusable, by kind. Non-zero means an operator decision is missing.
    listener_misconfig: IntCounterVec,
    /// Upstream attempts that established a connection and then produced no
    /// response HEADERS within `HYDRA_UPSTREAM_FIRST_BYTE_TIMEOUT_SECS`.
    ///
    /// Without this, the first-byte path returned before any counter was
    /// incremented, so an alert row written against it could never fire.
    upstream_first_byte_timeouts: IntCounterVec,
    /// Upstream streaming responses whose BODY stalled mid-stream: headers (or
    /// earlier chunks) arrived, then no byte for the whole
    /// `HYDRA_UPSTREAM_STREAM_IDLE_TIMEOUT_SECS` window.
    ///
    /// This is the bound on the body now that the client-level total timeout is
    /// gone (it used to truncate every generation longer than 300 s), so it
    /// needs its own series: otherwise a wedged upstream is indistinguishable
    /// from one that simply closed early.
    upstream_stream_idle_timeouts: IntCounterVec,
    /// Tenant certificates currently in the config snapshot. Together with
    /// `hydra_listener_bound{protocol="tls"}` this makes "certificates are
    /// configured but no TLS listener is bound" ALERTABLE instead of a log line.
    ///
    /// Published from the snapshot FOLLOWER, not at boot: tenant certs are
    /// hot-reloaded at runtime, so a boot-time-only gauge would be permanently
    /// stale in exactly the scenario this alert targets.
    listener_tenant_certs: IntGauge,
    // ── Shared DB write-lock acquisition (M — retry observability) ────────
    /// `begin_write` acquisition attempts, by `outcome` (`retry` for a
    /// retryable failure that was retried, `exhausted` for the final retryable
    /// failure that surfaces as `503 storage_busy`). Never recorded outside the
    /// acquisition loop, so a mutation that fails AFTER the lock is held is not
    /// counted.
    db_write_retries: IntCounterVec,
    /// Wall-clock of ONE `begin_write` acquisition attempt (success or
    /// failure). The histogram answers "how long is a writer waiting on the
    /// shared lock", which a flat retry counter cannot.
    db_write_acquire_seconds: Histogram,
    /// Callers currently inside the `begin_write` acquisition loop. The gauge
    /// is held by an RAII guard in `db::pool` for exactly the acquisition (see
    /// the field docs there), so it is released on drop — including on a panic —
    /// and is never tied to the returned `Tx`'s lifetime.
    db_write_waiters: IntGauge,
}

/// The SNI/Host mismatch counter name, registered by the W4b `tls` module. Kept
/// here only so a test can assert it appears on `/metrics` under a TLS backend.
pub const SNI_MISMATCH_METRIC: &str = "hydra_sni_host_mismatch_total";

/// Lazy global metrics. `None` if registration failed (no-op instrumentation).
fn metrics() -> Option<&'static Metrics> {
    static M: OnceLock<Option<Metrics>> = OnceLock::new();
    M.get_or_init(|| {
        Some(Metrics {
            requests: register_int_counter_vec!(
                "hydra_requests_total",
                "Total proxied requests (incl. failures)",
                &["tenant", "provider", "model", "status"]
            )
            .ok()?,
            request_duration: register_histogram_vec!(
                "hydra_request_duration_seconds",
                "End-to-end request latency",
                &["tenant", "provider", "model"],
                LATENCY_BUCKETS.to_vec()
            )
            .ok()?,
            upstream_duration: register_histogram_vec!(
                "hydra_upstream_duration_seconds",
                "Upstream latency (time to first byte)",
                &["provider", "model"],
                LATENCY_BUCKETS.to_vec()
            )
            .ok()?,
            retries: register_int_counter_vec!(
                "hydra_retries_total",
                "Failover retries",
                &["tenant", "model", "stage"]
            )
            .ok()?,
            tokens: register_int_counter_vec!(
                "hydra_tokens_total",
                "Token usage (when known)",
                &["tenant", "provider", "model", "kind"]
            )
            .ok()?,
            auth_decisions: register_int_counter_vec!(
                "hydra_auth_decisions_total",
                "Auth verdicts",
                &["tenant", "verdict", "source"]
            )
            .ok()?,
            tenant_api_usage_query: register_int_counter_vec!(
                "hydra_tenant_api_usage_query_total",
                "Tenant API usage reads, by store, grouping and outcome",
                &["source", "group_by", "result"]
            )
            .ok()?,
            tenant_api_usage_query_seconds: register_histogram_vec!(
                "hydra_tenant_api_usage_query_seconds",
                "Tenant API usage-read latency, by store",
                &["source"]
            )
            .ok()?,
            tenant_api_requests: register_int_counter_vec!(
                "hydra_tenant_api_requests_total",
                "Tenant API responses, by endpoint and status",
                &["endpoint", "status"]
            )
            .ok()?,
            tenant_api_auth_failures: register_int_counter_vec!(
                "hydra_tenant_api_auth_failures_total",
                "Tenant API token-gate failures, by reason",
                &["reason"]
            )
            .ok()?,
            tenant_api_auth_latency: register_histogram!(
                "hydra_tenant_api_auth_latency_seconds",
                "Tenant API token-gate latency (documented as zero-I/O)"
            )
            .ok()?,
            tenant_api_throttled: register_int_counter_vec!(
                "hydra_tenant_api_throttled_total",
                "Tenant API requests refused by a limiter, by dimension",
                &["scope"]
            )
            .ok()?,
            invalidation_consumer_applied_id: register_int_gauge_vec!(
                "hydra_invalidation_consumer_applied_id",
                "Per-node applied watermark (stream id, ms part)",
                &["node"]
            )
            .ok()?,
            invalidation_consumer_lag_events: register_int_gauge_vec!(
                "hydra_invalidation_consumer_lag_events",
                "Events between the stream tail and this node's watermark",
                &["node"]
            )
            .ok()?,
            invalidation_consumer_stalled_seconds: register_int_gauge_vec!(
                "hydra_invalidation_consumer_stalled_seconds",
                "How long this node's applied watermark has not advanced (alert > 60)",
                &["node"]
            )
            .ok()?,
            catalog_requests: register_int_counter_vec!(
                "hydra_catalog_requests_total",
                "Tenant model catalog GETs answered locally (GET /v1/models)",
                &["tenant"]
            )
            .ok()?,
            breaker_dead: register_int_gauge_vec!(
                "hydra_breaker_dead",
                "Dead-set indicator per provider (1=host or any pair dead)",
                &["provider"]
            )
            .ok()?,
            breaker_pair_dead: register_int_gauge_vec!(
                "hydra_breaker_pair_dead",
                "Dead pair indicator (1=this provider/model pair is dead)",
                &["provider", "model"]
            )
            .ok()?,
            breaker_transitions: register_int_counter_vec!(
                "hydra_breaker_state_transitions_total",
                "Breaker state transitions",
                &["provider", "to"]
            )
            .ok()?,
            breaker_pair_transitions: register_int_counter_vec!(
                "hydra_breaker_pair_state_transitions_total",
                "Breaker pair state transitions",
                &["provider", "model", "to"]
            )
            .ok()?,
            canary_attempts: register_int_counter_vec!(
                "hydra_canary_attempts_total",
                "Real-traffic breaker canary attempts",
                &["outcome"]
            )
            .ok()?,
            limit_rejected: register_int_counter_vec!(
                "hydra_limit_rejected_total",
                "Rate-limit rejections",
                &["tenant", "role", "dim"]
            )
            .ok()?,
            route_errors: register_int_counter_vec!(
                "hydra_route_errors_total",
                "Routing failures",
                &["tenant", "reason"]
            )
            .ok()?,
            ttft: register_histogram_vec!(
                "hydra_ttft_seconds",
                "Time to first token (request start → first response chunk)",
                &["tenant", "provider", "model"],
                LATENCY_BUCKETS.to_vec()
            )
            .ok()?,
            cached_tokens: register_int_counter_vec!(
                "hydra_cached_tokens_total",
                "Prompt-cache hit tokens (cached_tokens / cache_read_input_tokens)",
                &["tenant", "provider", "model"]
            )
            .ok()?,
            // ── Admission control metrics (design-admission-queue §10) ─────
            permit_inflight: register_int_gauge_vec!(
                "hydra_permit_inflight",
                "In-flight admission permits per provider (held = actively sending/streaming)",
                &["provider"]
            )
            .ok()?,
            permit_available: register_int_gauge_vec!(
                "hydra_permit_available",
                "Available (free) admission permits per provider",
                &["provider"]
            )
            .ok()?,
            queue_depth: register_int_gauge_vec!(
                "hydra_queue_depth",
                "Current queued waiters per provider (waiting for a permit)",
                &["provider"]
            )
            .ok()?,
            queue_wait: register_histogram_vec!(
                "hydra_queue_wait_seconds",
                "Time spent waiting in the admission queue before a permit was granted",
                &["provider"],
                LATENCY_BUCKETS.to_vec()
            )
            .ok()?,
            admission_resizes: register_int_counter_vec!(
                "hydra_admission_resizes_total",
                "Per-provider admission gates resized on hot-reload (a new generation replaced \
                 the previous one, decision item D-14 — implemented 2026-10-09)",
                &["provider"]
            )
            .ok()?,
            queue_drops: register_int_counter_vec!(
                "hydra_queue_drops_total",
                "Admission denials (queue full / timeout / closed)",
                &["provider", "reason"]
            )
            .ok()?,
            admission_decisions: register_int_counter_vec!(
                "hydra_admission_decisions_total",
                "Admission decisions (acquired / queued / dropped)",
                &["provider", "outcome"]
            )
            .ok()?,
            // ── Mid-stream observability (P2-9) ───────────────────────────
            mid_stream_errors: register_int_counter_vec!(
                "hydra_mid_stream_errors_total",
                "Mid-stream failures after 200 + first byte sent (no failover possible)",
                &["provider"]
            )
            .ok()?,
            candidate_skipped: register_int_counter_vec!(
                "hydra_candidate_skipped_total",
                "Candidates dropped before any attempt, per provider: selection (breaker_dead|no_key; deliberate weight-0 soft-disables are not counted, and invalid_weight cannot occur: the schema forbids weight < 0) or the defensive failover-loop set (missing_config|bad_endpoint|no_key|no_usable_key)",
                &["provider", "reason"]
            )
            .ok()?,
            usage_dropped: register_int_counter_vec!(
                "hydra_usage_records_dropped_total",
                "Usage records dropped by the sink (reason=channel_full|channel_closed|retention_cap)",
                &["reason"]
            )
            .ok()?,
            config_snapshot_stale: register_int_gauge!(
                "hydra_config_snapshot_stale",
                "1 = the last post-write reload_all failed: the in-memory snapshot is stale"
            )
            .ok()?,
            // ── Config fanout (Phase 3; shared-DB no-raft §7.4) ───────────
            config_reload: register_int_counter_vec!(
                "hydra_config_reload_total",
                "Config reload attempts by trigger source and whether the served snapshot changed",
                &["source", "changed"]
            )
            .ok()?,
            config_reload_duration: register_histogram!(
                "hydra_config_reload_duration_seconds",
                "Wall-clock duration of a config reload attempt (no-op and failed included; lock wait excluded)",
                CONFIG_RELOAD_BUCKETS.to_vec()
            )
            .ok()?,
            config_rows_loaded: register_int_gauge!(
                "hydra_config_rows_loaded",
                "Entities in the last successfully swapped ConfigData snapshot"
            )
            .ok()?,
            config_notify: register_int_counter_vec!(
                "hydra_config_notify_total",
                "Cross-node config-change notification outcomes",
                &["result"]
            )
            .ok()?,
            config_version: register_int_gauge!(
                "hydra_config_version",
                "Local last-applied config revision"
            )
            .ok()?,
            config_watch_last_ok_unixtime: register_int_gauge!(
                "hydra_config_watch_last_ok_unixtime",
                "Unix seconds of the last completed config-watch poll tick or handled pub/sub message"
            )
            .ok()?,
            config_watch_restarts: register_int_counter_vec!(
                "hydra_config_watch_restarts_total",
                "Supervised config-watch tasks restarted after a panic or unexpected exit, by task (pubsub|poll)",
                &["task"]
            )
            .ok()?,
            config_bus_lagged: register_int_counter!(
                "hydra_config_bus_lagged_total",
                "Config-bus messages skipped because the subscriber lagged behind the broadcast channel"
            )
            .ok()?,
            config_reload_coalesced: register_int_counter!(
                "hydra_config_reload_coalesced_total",
                "Config-bus notifications folded into an already-pending reload by the trailing debounce"
            )
            .ok()?,
            // ── Control plane (cluster P1) ────────────────────────────────
            control_poll: register_int_counter_vec!(
                "hydra_control_poll_total",
                "Control-channel poll outcomes (result=ok|error)",
                &["result"]
            )
            .ok()?,
            admin_auth_failures: register_int_counter_vec!(
                "hydra_admin_auth_failures_total",
                "Failed credential attempts on the admin port, by gate and outcome (admin|cluster _denied|_throttled)",
                &["result"]
            )
            .ok()?,
            admin_audit_write: register_int_counter_vec!(
                "hydra_admin_audit_write_total",
                "Best-effort admin mutation audit insert outcomes (result=ok|error)",
                &["result"]
            )
            .ok()?,
            admin_audit_deleted: register_int_counter!(
                "hydra_admin_audit_deleted_total",
                "Admin audit rows deleted by the retention task (older than HYDRA_ADMIN_AUDIT_RETENTION_DAYS; 0 keeps forever)"
            )
            .ok()?,
            invalidation_trimmed: register_int_counter!(
                "hydra_invalidation_trimmed_total",
                "Invalidation stream entries dropped by the trim task"
            )
            .ok()?,
            invalidation_generation_bumps: register_int_counter!(
                "hydra_invalidation_generation_bumps_total",
                "Trims that dropped an entry a live consumer had not applied (consumer cached state must be treated as unsafe)"
            )
            .ok()?,
            sticky_hits: register_int_counter!(
                "hydra_sticky_hit_total",
                "Routed requests whose provider was pinned by session affinity (instead of SWRR)"
            )
            .ok()?,
            // ── Downstream listener topology ──────────────────────────────
            listener_bound: register_int_gauge_vec!(
                "hydra_listener_bound",
                "1 = this configured downstream listener accepts connections (protocol=plain|tls)",
                &["protocol"]
            )
            .ok()?,
            listener_misconfig: register_int_counter_vec!(
                "hydra_listener_misconfig_total",
                "Listener configuration that leaves certs unserved or a port unusable, by kind",
                &["kind"]
            )
            .ok()?,
            upstream_first_byte_timeouts: register_int_counter_vec!(
                "hydra_upstream_first_byte_timeout_total",
                "Upstream attempts that connected but sent no response headers within the bound",
                &["provider"]
            )
            .ok()?,
            upstream_stream_idle_timeouts: register_int_counter_vec!(
                "hydra_upstream_stream_idle_timeout_total",
                "Upstream streaming responses that sent no body byte within the idle bound",
                &["provider"]
            )
            .ok()?,
            listener_tenant_certs: register_int_gauge!(
                "hydra_listener_tenant_certs",
                "Tenant certificates present in the config snapshot"
            )
            .ok()?,
            // ── Shared DB write-lock acquisition (M — retry observability) ──
            db_write_retries: register_int_counter_vec!(
                "hydra_db_write_retries_total",
                "Shared write-lock acquisitions retried or exhausted, by outcome (retry|exhausted)",
                &["outcome"]
            )
            .ok()?,
            db_write_acquire_seconds: register_histogram!(
                "hydra_db_write_acquire_seconds",
                "Wall-clock duration of one shared write-lock acquisition attempt",
                DB_WRITE_ACQUIRE_BUCKETS.to_vec()
            )
            .ok()?,
            db_write_waiters: register_int_gauge!(
                "hydra_db_write_waiters",
                "Callers currently acquiring the shared write lock (acquisition loop entries)"
            )
            .ok()?,
        })
    })
    .as_ref()
}

// ---------------------------------------------------------------------------
// record_* helpers (instrumentation call-sites)
// ---------------------------------------------------------------------------

/// Increment `hydra_requests_total`.
///
/// One sample per proxied request that resolved to a tenant, including failure
/// paths (all candidates failed, routing error, timeout, capacity exhausted).
/// When no provider was selected the `provider` label is the empty string `""`.
/// Requests that never resolved a tenant (auth / tenant-resolution failure)
/// are not recorded.
pub fn record_request(tenant: &str, provider: &str, model: &str, status: u16) {
    if let Some(m) = metrics() {
        m.requests
            .with_label_values(&[tenant, provider, model, &status.to_string()])
            .inc();
    }
}

/// Observe end-to-end request latency in seconds.
///
/// Recorded for every proxied request that resolved to a tenant (same
/// boundary as `record_request`): the `provider` label is `""` when no
/// provider was selected.
pub fn record_request_duration(tenant: &str, provider: &str, model: &str, secs: f64) {
    if let Some(m) = metrics() {
        m.request_duration
            .with_label_values(&[tenant, provider, model])
            .observe(secs);
    }
}

/// Observe upstream (time-to-first-byte) latency in seconds.
pub fn record_upstream_duration(provider: &str, model: &str, secs: f64) {
    if let Some(m) = metrics() {
        m.upstream_duration
            .with_label_values(&[provider, model])
            .observe(secs);
    }
}

/// Increment a failover retry (`stage` = "connect" | "proxy").
pub fn record_retry(tenant: &str, model: &str, stage: &str) {
    if let Some(m) = metrics() {
        m.retries.with_label_values(&[tenant, model, stage]).inc();
    }
}

/// Increment token usage (`kind` = "prompt" | "completion") by `n`.
pub fn record_tokens(tenant: &str, provider: &str, model: &str, kind: &str, n: u64) {
    if let Some(m) = metrics() {
        m.tokens
            .with_label_values(&[tenant, provider, model, kind])
            .inc_by(n);
    }
}

/// Record an auth verdict (`verdict` = "allowed" | "denied",
/// `source` = "hit" | "miss" | "local").
pub fn record_auth_decision(tenant: &str, verdict: &str, source: &str) {
    if let Some(m) = metrics() {
        m.auth_decisions
            .with_label_values(&[tenant, verdict, source])
            .inc();
    }
}

/// Record a tenant model catalog GET answered locally (`GET /v1/models`, P0).
/// Error paths (unknown domain / disabled tenant / unauthorised key) short-
/// circuit before this point, so the counter counts served catalogs only.
pub fn record_catalog(tenant: &str) {
    if let Some(m) = metrics() {
        m.catalog_requests.with_label_values(&[tenant]).inc();
    }
}

/// Record one tenant-API response.
pub fn record_tenant_api_request(endpoint: &str, status: u16) {
    if let Some(m) = metrics() {
        m.tenant_api_requests
            .with_label_values(&[endpoint, &status.to_string()])
            .inc();
    }
}

/// Current value of `hydra_tenant_api_requests_total{endpoint,status}` (tests).
///
/// `endpoint` is the low-cardinality route label (`whoami`, `usage`,
/// `sub-tenants`, `sub-tenant-routes`) or `unrouted` for a path under
/// the token gate is still attributed to its ROUTE, on both the read and the
/// write path.
#[must_use]
pub fn tenant_api_requests_total(endpoint: &str, status: u16) -> f64 {
    match metrics() {
        Some(m) => m
            .tenant_api_requests
            .with_label_values(&[endpoint, &status.to_string()])
            .get() as f64,
        None => 0.0,
    }
}

/// Record a token-gate failure and how long the (zero-I/O) gate took.
pub fn record_tenant_api_auth_failure(reason: &str, elapsed: std::time::Duration) {
    if let Some(m) = metrics() {
        m.tenant_api_auth_failures
            .with_label_values(&[reason])
            .inc();
        m.tenant_api_auth_latency.observe(elapsed.as_secs_f64());
    }
}

/// Record a successful token-gate decision (latency only: the gate's cost is
/// the point, not the outcome).
pub fn record_tenant_api_auth_latency(elapsed: std::time::Duration) {
    if let Some(m) = metrics() {
        m.tenant_api_auth_latency.observe(elapsed.as_secs_f64());
    }
}

/// Record a limiter refusal. `scope` is `ip` | `token` | `tenant`.
pub fn record_tenant_api_throttled(scope: &str) {
    if let Some(m) = metrics() {
        m.tenant_api_throttled.with_label_values(&[scope]).inc();
    }
}

/// Publish one consumer's watermark, its lag and how long the watermark has
/// stood still.
///
/// `stalled_seconds` is the only signal that distinguishes "this node is alive
/// and serving" from "this node is alive, serving and NOT consuming the
/// invalidation stream" — before it, that state was completely invisible (the
/// consumer only logged a warning and retried).
pub fn record_invalidation_consumer(
    node: &str,
    applied_id_ms: i64,
    lag_events: i64,
    stalled_seconds: i64,
) {
    if let Some(m) = metrics() {
        m.invalidation_consumer_applied_id
            .with_label_values(&[node])
            .set(applied_id_ms);
        m.invalidation_consumer_lag_events
            .with_label_values(&[node])
            .set(lag_events);
        m.invalidation_consumer_stalled_seconds
            .with_label_values(&[node])
            .set(stalled_seconds);
    }
}

/// Current value of `hydra_tenant_api_throttled_total{scope}` (tests).
#[must_use]
pub fn tenant_api_throttled_total(scope: &str) -> f64 {
    match metrics() {
        Some(m) => m.tenant_api_throttled.with_label_values(&[scope]).get() as f64,
        None => 0.0,
    }
}

/// Current value of `hydra_tenant_api_auth_failures_total{reason}` (tests).
#[must_use]
pub fn tenant_api_auth_failures_total(reason: &str) -> f64 {
    match metrics() {
        Some(m) => m
            .tenant_api_auth_failures
            .with_label_values(&[reason])
            .get() as f64,
        None => 0.0,
    }
}

/// Record one E3 usage read. `result` is `ok`, `store_unavailable`,
/// `decode_error`, or `result_too_large`; the latter three are the same 503 to
/// the tenant and are told apart here so an operator can distinguish a shape
/// drift from an unreachable store. `result_too_large` means the result
/// exceeded the gateway's response-size cap: the caller must narrow
/// `since`/`until` or reduce `group_by` — retrying does not help.
pub fn record_tenant_api_usage_query(
    source: &str,
    group_by: &str,
    result: &str,
    elapsed: std::time::Duration,
) {
    if let Some(m) = metrics() {
        m.tenant_api_usage_query
            .with_label_values(&[source, group_by, result])
            .inc();
        m.tenant_api_usage_query_seconds
            .with_label_values(&[source])
            .observe(elapsed.as_secs_f64());
    }
}

/// Current value of the E3 usage-read counter for one label combination, so a
/// test can assert that a failure is attributed (a `decode_error` is
/// indistinguishable from an unreachable store in the response, and telling them
/// apart is the operator's only signal of a shape drift).
#[must_use]
pub fn tenant_api_usage_query_total(source: &str, group_by: &str, result: &str) -> f64 {
    match metrics() {
        Some(m) => m
            .tenant_api_usage_query
            .with_label_values(&[source, group_by, result])
            .get() as f64,
        None => 0.0,
    }
}

/// Count usage records the sink dropped, by `reason` ("channel_full",
/// "channel_closed", "retention_cap").
///
/// Usage records are billing data: the audit (§3.9) found them dropped with only
/// a WARN, so a silently degrading metering pipeline was invisible to operators.
/// Current value of `hydra_usage_dropped_total{reason}` (tests).
///
/// The whole point of the shutdown/retention drop reporting is that a lost usage
/// record is NEVER silent, so the counters are part of the contract and need to be
/// assertable — this is what makes "the final drain reported its loss" a checked
/// property instead of a claim.
#[must_use]
pub fn usage_dropped_total(reason: &str) -> u64 {
    match metrics() {
        Some(m) => m.usage_dropped.with_label_values(&[reason]).get(),
        None => 0,
    }
}

pub fn record_usage_drop(reason: &str, n: u64) {
    if let Some(m) = metrics() {
        m.usage_dropped.with_label_values(&[reason]).inc_by(n);
    }
}

/// Set `hydra_listener_bound{protocol}`: did the listener we configured
/// actually end up accepting connections at startup?
///
/// Its whole purpose is that our own "listener bound" log line is printed
/// BEFORE Pingora binds, and a bind failure there dies inside Pingora's service
/// task — the process keeps running and keeps answering `/healthz` while the
/// data plane has no listener. Alert on `hydra_listener_bound == 0`.
pub fn record_listener_bound(protocol: &str, bound: bool) {
    if let Some(m) = metrics() {
        m.listener_bound
            .with_label_values(&[protocol])
            .set(i64::from(bound));
    }
}

/// Count a listener-configuration combination that needs an operator decision
/// (`kind` = `certs_without_tls_port` / `tls_port_without_certs`). See
/// [`crate::listeners::PlanNote`].
pub fn record_listener_misconfig(kind: &str) {
    if let Some(m) = metrics() {
        m.listener_misconfig.with_label_values(&[kind]).inc();
    }
}

/// Publish whether the in-memory config snapshot is stale because the last
/// reload failed (1) or is in sync with the DB (0).
///
/// The source of truth is [`crate::store::ConfigStore::snapshot_stale`]; the
/// store calls this on every reload outcome and the `/metrics` handler mirrors
/// it again at scrape time. This is the ops-visible signal the audit asked for
/// in §3.14: a write that is committed to the DB but cannot be loaded leaves the
/// API answering 200 while the runtime keeps serving the PREVIOUS config — key
/// rotation and revocation silently stop taking effect. Alert on
/// `hydra_config_snapshot_stale == 1`.
pub fn record_config_snapshot_stale(stale: bool) {
    if let Some(m) = metrics() {
        m.config_snapshot_stale.set(i64::from(stale));
    }
}

/// Count a completed config reload attempt.
///
/// `source` is one of the bounded values `local` / `pubsub` / `poll` (the
/// Phase 3a reload-mode labels); `changed` distinguishes an actual snapshot
/// swap from a version-gated no-op. Keeping both on one family means a
/// dashboard can see "polls are probing but nothing changed" without inventing
/// per-source families.
pub fn record_config_reload(source: &str, changed: bool) {
    if let Some(m) = metrics() {
        let changed = if changed { "true" } else { "false" };
        m.config_reload.with_label_values(&[source, changed]).inc();
    }
}

/// Record the wall-clock duration of one reload attempt.
///
/// The caller starts the timer inside `reload_with_source`, i.e. after the
/// reload guard is held. Lock contention is therefore NOT included: it is
/// reported separately as `storage_busy`, and counting it here would make the
/// full-reload cost indistinguishable from queueing.
pub fn record_config_reload_duration(seconds: f64) {
    if let Some(m) = metrics() {
        m.config_reload_duration.observe(seconds);
    }
}

/// Set `hydra_config_rows_loaded` to the entity count in the snapshot that was
/// just swapped in. Only successful swaps call this; a no-op or failure leaves
/// the previous value intact because the served snapshot did not change.
pub fn record_config_rows(rows: u64) {
    if let Some(m) = metrics() {
        m.config_rows_loaded
            .set(i64::try_from(rows).unwrap_or(i64::MAX));
    }
}

/// Current value of `hydra_config_rows_loaded` (tests).
#[must_use]
pub fn config_rows_loaded() -> f64 {
    match metrics() {
        Some(m) => m.config_rows_loaded.get() as f64,
        None => 0.0,
    }
}

/// Count a cross-node config-change notification outcome
/// (`result=ok|error`). A publish failure never fails the reload/write.
pub fn record_config_notify(ok: bool) {
    if let Some(m) = metrics() {
        let result = if ok { "ok" } else { "error" };
        m.config_notify.with_label_values(&[result]).inc();
    }
}

/// Set `hydra_config_version` to the local last-applied config revision.
pub fn record_config_version(version: u64) {
    if let Some(m) = metrics() {
        m.config_version
            .set(i64::try_from(version).unwrap_or(i64::MAX));
    }
}

/// Refresh `hydra_config_watch_last_ok_unixtime` to "now" (unix seconds).
///
/// The config watcher runs in a detached task. A panic in a snapshot hook or in
/// the Redis client's select loop kills that task silently: the process stays
/// up, `/metrics` (served by another task) keeps answering, and a node quietly
/// stops following config changes. This gauge makes that state alertable with
/// `time() - hydra_config_watch_last_ok_unixtime > 3 × poll_interval`.
///
/// The watcher calls it after every COMPLETED poll tick (the probe answered,
/// whether or not a reload was needed, and even if the reload it triggered
/// failed — the tick itself proves the task is alive) and after every
/// WELL-FORMED pub/sub message. It deliberately does not refresh on a malformed
/// payload or a failed revision probe: those are not proof of a healthy watcher,
/// and letting garbage reset it would mask exactly the failure this alerts on.
pub fn record_config_watch_ok() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    record_config_watch_ok_at(now);
}

/// [`record_config_watch_ok`] with an explicit timestamp, kept separate so the
/// value can be asserted deterministically (the real helper reads the clock).
fn record_config_watch_ok_at(unix_secs: u64) {
    if let Some(m) = metrics() {
        m.config_watch_last_ok_unixtime
            .set(i64::try_from(unix_secs).unwrap_or(i64::MAX));
    }
}

/// Count one restart of a supervised config-watch task.
///
/// `task` is `pubsub` (the Redis broadcast consumer) or `poll` (the shared-DB
/// watermark poller). The supervisor awaits the dead task, increments this, and
/// respawns it after a fixed backoff, so a crash-loop is bounded AND visible.
/// This is the only signal that a treated-as-immortal watcher actually died: the
/// process and `/metrics` keep answering while config stops converging.
pub fn record_config_watch_restart(task: &str) {
    if let Some(m) = metrics() {
        m.config_watch_restarts.with_label_values(&[task]).inc();
    }
}

/// Current value of `hydra_config_watch_restarts_total{task}` (tests).
#[must_use]
pub fn config_watch_restarts_total(task: &str) -> u64 {
    match metrics() {
        Some(m) => m.config_watch_restarts.with_label_values(&[task]).get(),
        None => 0,
    }
}

/// Count `missed` config-bus messages skipped by a lagging broadcast receiver.
///
/// The watcher follows a `Lagged` error with an immediate revision probe, so
/// this counter measures the repair path, not data loss: the shared DB remains
/// authoritative and a newer revision is applied at once.
pub fn record_config_bus_lagged(missed: u64) {
    if let Some(m) = metrics() {
        m.config_bus_lagged.inc_by(missed);
    }
}

/// Count one pub/sub notification that was folded into an already-pending
/// debounced reload.
///
/// This is NOT data loss: the pending reload reads the latest shared revision,
/// so every coalesced message's change is applied by the reload it joined. The
/// counter is the scale signal for the coalescing window (full snapshot rebuilds
/// avoided), not an alert: `hydra_config_reload_duration_seconds` and
/// `hydra_config_rows_loaded` remain the reload-cost signals.
pub fn record_config_reload_coalesced() {
    if let Some(m) = metrics() {
        m.config_reload_coalesced.inc();
    }
}

/// Current value of `hydra_config_reload_coalesced_total` (tests).
#[must_use]
pub fn config_reload_coalesced_total() -> u64 {
    match metrics() {
        Some(m) => m.config_reload_coalesced.get(),
        None => 0,
    }
}

/// Current value of `hydra_config_watch_last_ok_unixtime` (tests).
#[must_use]
pub fn config_watch_last_ok_unixtime() -> f64 {
    match metrics() {
        Some(m) => m.config_watch_last_ok_unixtime.get() as f64,
        None => 0.0,
    }
}

/// Set `hydra_breaker_dead{provider}` to `val` (1 dead / 0 alive).
pub fn record_breaker_dead(provider: &str, val: i64) {
    if let Some(m) = metrics() {
        m.breaker_dead.with_label_values(&[provider]).set(val);
    }
}

/// Set `hydra_breaker_pair_dead{provider,model}` to `val`.
pub fn record_breaker_pair_dead(provider: &str, model: &str, val: i64) {
    if let Some(m) = metrics() {
        m.breaker_pair_dead
            .with_label_values(&[provider, model])
            .set(val);
    }
}

/// Current value of `hydra_breaker_dead{provider}` (tests / diagnostics).
#[must_use]
pub fn breaker_dead_value(provider: &str) -> i64 {
    metrics()
        .map(|m| m.breaker_dead.with_label_values(&[provider]).get())
        .unwrap_or(0)
}

/// Current value of `hydra_breaker_pair_dead{provider,model}`.
#[must_use]
pub fn breaker_pair_dead_value(provider: &str, model: &str) -> i64 {
    metrics()
        .map(|m| {
            m.breaker_pair_dead
                .with_label_values(&[provider, model])
                .get()
        })
        .unwrap_or(0)
}

/// Increment a breaker transition (`to` = "dead" | "alive").
pub fn record_breaker_transition(provider: &str, to: &str) {
    if let Some(m) = metrics() {
        m.breaker_transitions
            .with_label_values(&[provider, to])
            .inc();
    }
}

/// Increment a pair-scope transition (`to` = "dead" | "alive"). This makes
/// pair flap explicit without overloading the aggregate provider counter.
pub fn record_breaker_pair_transition(provider: &str, model: &str, to: &str) {
    if let Some(m) = metrics() {
        m.breaker_pair_transitions
            .with_label_values(&[provider, model, to])
            .inc();
    }
}

/// One real-traffic canary slot was granted.
pub fn record_canary_granted() {
    if let Some(m) = metrics() {
        m.canary_attempts.with_label_values(&["granted"]).inc();
    }
}

/// Increment a rate-limit rejection (`dim` = "count" | "token").
/// `dim` is `"count"` or `"tokens"` — the exact label values, because the two gates record
/// different dimensions and a rule written against the wrong spelling can never match.
pub fn record_limit_rejected(tenant: &str, role: &str, dim: &str) {
    if let Some(m) = metrics() {
        m.limit_rejected
            .with_label_values(&[tenant, role, dim])
            .inc();
    }
}

/// Increment a routing failure (`reason` = stable slug).
pub fn record_route_error(tenant: &str, reason: &str) {
    if let Some(m) = metrics() {
        m.route_errors.with_label_values(&[tenant, reason]).inc();
    }
}

/// Observe Time To First Token in seconds (`ttft_ms / 1000.0`).
pub fn record_ttft(tenant: &str, provider: &str, model: &str, secs: f64) {
    if let Some(m) = metrics() {
        m.ttft
            .with_label_values(&[tenant, provider, model])
            .observe(secs);
    }
}

/// Increment prompt-cache hit tokens by `n` (OpenAI `cached_tokens` /
/// Anthropic `cache_read_input_tokens`).
pub fn record_cached_tokens(tenant: &str, provider: &str, model: &str, n: u64) {
    if let Some(m) = metrics() {
        m.cached_tokens
            .with_label_values(&[tenant, provider, model])
            .inc_by(n);
    }
}

// ---------------------------------------------------------------------------
// Control-plane metrics (cluster P1)
// ---------------------------------------------------------------------------

/// Count a control-channel poll outcome (`result` = "ok" | "error").
///
/// Only the Redis-backed cluster paths record this, so a standalone build has no
/// call site. The helper (and the registration it reads) still exist in every
/// build: the allowance is narrowed to exactly the configuration without that
/// feature rather than hiding the whole helper from dead-code analysis.
#[cfg_attr(not(feature = "cluster-redis"), allow(dead_code))]
pub fn record_control_poll(result: &str) {
    if let Some(m) = metrics() {
        m.control_poll.with_label_values(&[result]).inc();
    }
}

/// Count a failed credential attempt on either gate of the admin port.
///
/// `result` is `<gate>_denied` (answered 401) or `<gate>_throttled` (answered 429
/// after the per-peer budget), where `<gate>` is `admin` (the operator token) or
/// `cluster` (the internal control-plane token). The gate is part of the label so
/// either can be alerted on independently — the cluster gate had NO counter at all
/// before it shared this path, which is why nobody could see it being guessed at.
pub fn record_admin_auth_failure(result: &str) {
    if let Some(m) = metrics() {
        m.admin_auth_failures.with_label_values(&[result]).inc();
    }
}

/// Current value of `hydra_admin_auth_failures_total{result}` (tests).
///
/// `result` is `<gate>_denied` or `<gate>_throttled` with `gate` = `admin` |
/// `cluster`. Kept here so a test can assert that BOTH gates are metered — the
/// cluster gate's absence of any counter was the whole defect.
#[must_use]
pub fn admin_auth_failures_total(result: &str) -> f64 {
    match metrics() {
        Some(m) => m.admin_auth_failures.with_label_values(&[result]).get() as f64,
        None => 0.0,
    }
}

/// Count one best-effort admin audit insert outcome (`result` = "ok" | "error").
///
/// `error` is the ONLY signal that the append-only audit trail is degraded: the
/// router deliberately keeps the mutation response unchanged when the insert
/// fails, so without this counter the loss would be invisible.
pub fn record_admin_audit_write(result: &str) {
    if let Some(m) = metrics() {
        m.admin_audit_write.with_label_values(&[result]).inc();
    }
}

/// Current value of `hydra_admin_audit_write_total{result}` (tests).
#[must_use]
pub fn admin_audit_write_total(result: &str) -> f64 {
    match metrics() {
        Some(m) => m.admin_audit_write.with_label_values(&[result]).get() as f64,
        None => 0.0,
    }
}

/// Count rows removed by the `admin_audit` retention task.
///
/// Retention is housekeeping, not a request path, so a failure is only logged.
/// This counter is what makes the cleanup observable: a growing `admin_audit`
/// table with a flat counter means the window is `0` (keep forever) or the
/// DELETE keeps failing.
pub fn record_admin_audit_deleted(deleted: u64) {
    if let Some(m) = metrics() {
        m.admin_audit_deleted.inc_by(deleted);
    }
}

/// Current value of `hydra_admin_audit_deleted_total` (tests).
#[must_use]
pub fn admin_audit_deleted_total() -> u64 {
    match metrics() {
        Some(m) => m.admin_audit_deleted.get(),
        None => 0,
    }
}

/// Count entries the invalidation trim dropped.
pub fn record_invalidation_trimmed(entries: i64) {
    if let Some(m) = metrics() {
        m.invalidation_trimmed.inc_by(entries.max(0) as u64);
    }
}

/// Count an invalidation-stream generation bump (every node clears its auth
/// cache in response).
pub fn record_invalidation_generation_bump() {
    if let Some(m) = metrics() {
        m.invalidation_generation_bumps.inc();
    }
}

/// Count a session-affinity provider selection (T7b, plan §3.4 step 4): the
/// request had a session header + a resolved principal and affinity is configured
/// on, and `affinity::order_with_affinity` actually pinned a provider. The
/// fallback to plain SWRR (sticky key selected no candidate) is deliberately
/// NOT counted here — it is an ordinary SWRR request.
pub fn record_sticky_hit() {
    if let Some(m) = metrics() {
        m.sticky_hits.inc();
    }
}

/// Count an upstream first-byte timeout for `provider`.
pub fn record_upstream_first_byte_timeout(provider: &str) {
    if let Some(m) = metrics() {
        m.upstream_first_byte_timeouts
            .with_label_values(&[provider])
            .inc();
    }
}

/// Count an upstream stream that stalled mid-body for `provider`
/// (`HYDRA_UPSTREAM_STREAM_IDLE_TIMEOUT_SECS`; see the field docs).
pub fn record_upstream_stream_idle_timeout(provider: &str) {
    if let Some(m) = metrics() {
        m.upstream_stream_idle_timeouts
            .with_label_values(&[provider])
            .inc();
    }
}

/// Publish how many tenant certificates the current snapshot holds.
///
/// Called by the certificate follower on every snapshot change (and once at
/// startup), so the value tracks hot-reloaded certs.
pub fn record_listener_tenant_certs(n: usize) {
    if let Some(m) = metrics() {
        m.listener_tenant_certs.set(n as i64);
    }
}

// ---------------------------------------------------------------------------
// Shared DB write-lock acquisition (M — DB write retry observability)
// ---------------------------------------------------------------------------

/// Count one shared write-lock acquisition outcome. `outcome` is `retry` (a
/// retryable acquisition failure was retried) or `exhausted` (the final attempt
/// failed retryably — the write is about to surface as `503 storage_busy`).
///
/// Recorded ONLY by `db::pool::begin_write_loop`, at the retry branch and at the
/// give-up branch respectively, so the two outcomes are mutually exclusive per
/// failed attempt and a post-acquisition mutation failure is never counted.
pub fn record_db_write_retry(outcome: &str) {
    if let Some(m) = metrics() {
        m.db_write_retries.with_label_values(&[outcome]).inc();
    }
}

/// Observe the wall-clock of ONE `begin_write` acquisition attempt
/// (`secs`), reported regardless of whether the attempt acquired the lock.
pub fn record_db_write_acquire(secs: f64) {
    if let Some(m) = metrics() {
        m.db_write_acquire_seconds.observe(secs);
    }
}

/// Enter the shared write-lock acquisition loop: increment
/// `hydra_db_write_waiters`.
///
/// Paired with [`record_db_write_waiter_exit`] through the RAII guard in
/// `db::pool` (whose `Drop` calls the exit), so a panic or an early `?` inside
/// the acquisition cannot leak the gauge.
pub fn record_db_write_waiter_enter() {
    if let Some(m) = metrics() {
        m.db_write_waiters.inc();
    }
}

/// Leave the shared write-lock acquisition loop: decrement
/// `hydra_db_write_waiters`. Only ever called from the guard's `Drop`.
pub fn record_db_write_waiter_exit() {
    if let Some(m) = metrics() {
        m.db_write_waiters.dec();
    }
}

/// Current value of `hydra_db_write_waiters` (tests).
#[must_use]
pub fn db_write_waiters() -> i64 {
    match metrics() {
        Some(m) => m.db_write_waiters.get(),
        None => 0,
    }
}

/// Current value of `hydra_db_write_retries_total{outcome}` (tests).
#[must_use]
pub fn db_write_retries_total(outcome: &str) -> f64 {
    match metrics() {
        Some(m) => m.db_write_retries.with_label_values(&[outcome]).get() as f64,
        None => 0.0,
    }
}

// ---------------------------------------------------------------------------
// Admission control metrics (design-admission-queue §10)
// ---------------------------------------------------------------------------

/// Set the in-flight permits gauge for a provider.
pub fn record_permit_inflight(provider: &str, n: i64) {
    if let Some(m) = metrics() {
        m.permit_inflight.with_label_values(&[provider]).set(n);
    }
}

/// Set the available (free) permits gauge for a provider.
pub fn record_permit_available(provider: &str, n: i64) {
    if let Some(m) = metrics() {
        m.permit_available.with_label_values(&[provider]).set(n);
    }
}

/// Set the queue-depth (current waiters) gauge for a provider.
pub fn record_queue_depth(provider: &str, n: i64) {
    if let Some(m) = metrics() {
        m.queue_depth.with_label_values(&[provider]).set(n);
    }
}

/// Observe a queue wait duration in seconds (time spent waiting for a permit).
pub fn record_queue_wait(provider: &str, secs: f64) {
    if let Some(m) = metrics() {
        m.queue_wait.with_label_values(&[provider]).observe(secs);
    }
}

/// Count a per-provider admission gate being RESIZED on hot-reload (a new generation
/// replaces the previous one — decision item D-14, implemented 2026-10-09). A gate resizes
/// when the configuration asks for different limits than the currently enforced generation
/// ([`crate::proxy::admission::ProviderGate::resize_to`]); in-flight requests keep the old
/// generation until they finish, so the counter's `rate()` answers "how often is the runtime
/// converging on new limits".
///
/// A counter rather than a gauge on purpose: what an operator wants to know is "how many
/// times have limits changed and been applied", and `rate()` on this answers that
/// unambiguously. The gate also logs an INFO on each resize.
pub fn record_admission_resize(provider: &str) {
    if let Some(m) = metrics() {
        m.admission_resizes.with_label_values(&[provider]).inc();
    }
}

/// Increment a queue drop (`reason` = "full" | "timeout" | "closed" | "client_gone").
pub fn record_queue_drop(provider: &str, reason: &str) {
    if let Some(m) = metrics() {
        m.queue_drops.with_label_values(&[provider, reason]).inc();
    }
}

/// Increment an admission decision (`outcome` = "acquired" | "queued" | "dropped").
pub fn record_admission_decision(provider: &str, outcome: &str) {
    if let Some(m) = metrics() {
        m.admission_decisions
            .with_label_values(&[provider, outcome])
            .inc();
    }
}

// ---------------------------------------------------------------------------
// Mid-stream observability (P2-9)
// ---------------------------------------------------------------------------

/// Current value of `hydra_candidate_skipped_total{provider,reason}` (tests).
#[must_use]
pub fn candidate_skipped_total(provider: &str, reason: &str) -> u64 {
    match metrics() {
        Some(m) => m
            .candidate_skipped
            .with_label_values(&[provider, reason])
            .get(),
        None => 0,
    }
}

/// Record a candidate that was skipped BEFORE any upstream attempt, with a
/// low-cardinality `reason`.
///
/// Two families share this counter. The first one produces series today; the
/// second is defensive and, as measured, unreachable with a valid config:
///
/// 1. **Candidate SELECTION** (`breaker_dead` | `no_key` | `invalid_weight`) —
///    the drops `router::resolve_detailed` reports in its `excluded` list; the
///    proxy records them right after a successful resolve. This is the family
///    that answers "which provider went quiet": a provider whose last api-key was
///    deleted simply stopped being chosen, and because the tenant's other
///    providers kept serving, neither the response nor
///    `hydra_route_errors_total{tenant}` (which only counts FAILED requests)
///    showed anything at all.
///
///    NOT included, deliberately: `soft_disabled` (`weight == 0`). That is a
///    supported, intentional action (`ops.md` documents weight 0 as
///    soft-disabled), so counting it per request would make the series track
///    traffic and an `increase(...) > 0` rule fire forever on a healthy fleet.
///    `invalid_weight` (`weight < 0`) IS counted and is defensive vocabulary: the
///    schema forbids it (`migrations/0001_init.sql` has `CHECK (weight >= 0)`) and
///    every provider in memory comes from those rows, so no running process can
///    produce this series — a review measured that, which is why `ops.md` §9.1
///    leaves it out of the alert expression. It stays because hand-built
///    `ConfigData` (unit tests, future loaders) can carry it.
/// 2. **Per-candidate failover loop** (`missing_config` | `bad_endpoint` |
///    `no_key` | `no_usable_key`) — defensive; expect no series from it.
///    **Measured on 2026-09-29:** with a VALID config those four branches are
///    UNREACHABLE — deleting every `provider_key` row and reloading makes the
///    request fail with "no candidates" rather than entering the loop, and an
///    unparseable endpoint makes `ConfigStore::reload_all` return
///    `FatalValidation`, which keeps the previous snapshot. Those branches fire
///    only if a future change lets such a candidate reach the loop.
///
/// `no_key` is deliberately the SAME string in both families: an operator
/// alerting on "a provider has no usable key" should not have to know which
/// code path noticed.
pub fn record_candidate_skipped(provider: &str, reason: &str) {
    if let Some(m) = metrics() {
        m.candidate_skipped
            .with_label_values(&[provider, reason])
            .inc();
    }
}

/// Increment `hydra_mid_stream_errors_total{provider}` — a streaming response
/// failed AFTER the 200 + first chunk was already sent to the client (the point
/// of no failover). Observability only; the existing close-connection behavior
/// stays.
pub fn record_mid_stream_error(provider: &str) {
    if let Some(m) = metrics() {
        m.mid_stream_errors.with_label_values(&[provider]).inc();
    }
}

// ---------------------------------------------------------------------------
// /metrics rendering (default registry)
// ---------------------------------------------------------------------------

/// Render the entire default prometheus registry as the text exposition format.
/// Used by the [`crate::admin::AdminService`] `/metrics` handler.
#[must_use]
pub fn render() -> String {
    let encoder = prometheus::TextEncoder::new();
    match encoder.encode_to_string(&prometheus::gather()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(target: "hydra::admin::metrics", error = %e, "failed to encode metrics");
            String::new()
        }
    }
}

// ---------------------------------------------------------------------------
// Usage aggregation - `GET /api/v1/stats/usage` (Admin UI Stats page)
// ---------------------------------------------------------------------------

/// Per-dimension usage totals for one tenant or provider (derived live from the
/// prometheus counters - cumulative since process start, not time-windowed).
#[derive(Serialize, Default, Clone, Debug)]
pub struct UsageRow {
    /// Tenant id or provider id (as recorded in the metric labels).
    pub name: String,
    /// Proxied request count (`hydra_requests_total`).
    pub requests: u64,
    /// Total tokens (`hydra_tokens_total`, prompt + completion).
    pub tokens: u64,
    /// Prompt (input) tokens.
    pub tokens_prompt: u64,
    /// Completion (output) tokens.
    pub tokens_completion: u64,
}

/// Whole-gateway totals for the Stats page header.
#[derive(Serialize, Default, Clone, Debug)]
pub struct UsageTotals {
    pub requests: u64,
    pub tokens: u64,
    pub tokens_prompt: u64,
    pub tokens_completion: u64,
    /// Number of distinct tenants / providers seen in the counters.
    pub tenants: usize,
    pub providers: usize,
}

/// Response body of `GET /api/v1/stats/usage`.
#[derive(Serialize, Debug)]
pub struct UsageAggregate {
    /// RFC3339 timestamp of the aggregation (for the UI "updated at" line).
    pub generated_at: String,
    pub totals: UsageTotals,
    /// Sorted by tokens desc, then requests desc, then name.
    pub by_tenant: Vec<UsageRow>,
    pub by_provider: Vec<UsageRow>,
}

impl UsageRow {
    fn add_request(&mut self, n: u64) {
        self.requests = self.requests.saturating_add(n);
    }
    fn add_tokens(&mut self, prompt: u64, completion: u64) {
        self.tokens = self
            .tokens
            .saturating_add(prompt)
            .saturating_add(completion);
        self.tokens_prompt = self.tokens_prompt.saturating_add(prompt);
        self.tokens_completion = self.tokens_completion.saturating_add(completion);
    }
    fn has_usage(&self) -> bool {
        self.requests > 0 || self.tokens > 0
    }
}

/// Read one label value from a prometheus metric label set ("" when absent).
fn label_value<'a>(labels: &'a [prometheus::proto::LabelPair], key: &str) -> &'a str {
    for lp in labels {
        if lp.get_name() == key {
            return lp.get_value();
        }
    }
    ""
}

/// Aggregate the live prometheus counters into per-tenant / per-provider usage
/// (Admin UI Stats page, design §17). Only the request + token counters are
/// consumed; every other family is skipped. Zero-count series (e.g. a label
/// combo touched but never incremented) are dropped from the output.
#[must_use]
pub fn usage_aggregate() -> UsageAggregate {
    let mut tenants: BTreeMap<String, UsageRow> = BTreeMap::new();
    let mut providers: BTreeMap<String, UsageRow> = BTreeMap::new();
    let mut totals = UsageTotals::default();

    for family in prometheus::gather() {
        match family.get_name() {
            "hydra_requests_total" => {
                for m in family.get_metric() {
                    let n = counter_value(m.get_counter().get_value());
                    if n == 0 {
                        continue;
                    }
                    let tenant = label_value(m.get_label(), "tenant").to_string();
                    let provider = label_value(m.get_label(), "provider").to_string();
                    totals.requests = totals.requests.saturating_add(n);
                    tenants.entry(tenant).or_default().add_request(n);
                    providers.entry(provider).or_default().add_request(n);
                }
            }
            "hydra_tokens_total" => {
                for m in family.get_metric() {
                    let n = counter_value(m.get_counter().get_value());
                    if n == 0 {
                        continue;
                    }
                    let tenant = label_value(m.get_label(), "tenant").to_string();
                    let provider = label_value(m.get_label(), "provider").to_string();
                    let kind = label_value(m.get_label(), "kind");
                    let (prompt, completion) = if kind == "completion" {
                        (0, n)
                    } else {
                        (n, 0) // "prompt" (or any unknown kind is counted as prompt)
                    };
                    totals.tokens = totals
                        .tokens
                        .saturating_add(prompt)
                        .saturating_add(completion);
                    totals.tokens_prompt = totals.tokens_prompt.saturating_add(prompt);
                    totals.tokens_completion = totals.tokens_completion.saturating_add(completion);
                    tenants
                        .entry(tenant)
                        .or_default()
                        .add_tokens(prompt, completion);
                    providers
                        .entry(provider)
                        .or_default()
                        .add_tokens(prompt, completion);
                }
            }
            _ => {}
        }
    }

    // Move the map keys into the rows (the entry API only defaulted them),
    // order deterministically (usage desc, then name asc) and drop rows
    // without any recorded usage.
    let mut by_tenant: Vec<UsageRow> = tenants
        .into_iter()
        .map(|(name, mut row)| {
            row.name = name;
            row
        })
        .filter(UsageRow::has_usage)
        .collect();
    let mut by_provider: Vec<UsageRow> = providers
        .into_iter()
        .map(|(name, mut row)| {
            row.name = name;
            row
        })
        .filter(UsageRow::has_usage)
        .collect();
    by_tenant.sort_by(usage_cmp);
    by_provider.sort_by(usage_cmp);

    totals.tenants = by_tenant.len();
    totals.providers = by_provider.len();

    UsageAggregate {
        generated_at: chrono::Utc::now().to_rfc3339(),
        totals,
        by_tenant,
        by_provider,
    }
}

fn counter_value(v: f64) -> u64 {
    if v.is_finite() && v > 0.0 {
        v as u64
    } else {
        0
    }
}

/// Desc by tokens, then requests, then name asc (deterministic for tests/UI).
fn usage_cmp(a: &UsageRow, b: &UsageRow) -> std::cmp::Ordering {
    b.tokens
        .cmp(&a.tokens)
        .then_with(|| b.requests.cmp(&a.requests))
        .then_with(|| a.name.cmp(&b.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_contains_help_and_type() {
        // Touch a counter so at least one hydra_* family is present.
        record_request("t_test", "p_test", "m_test", 200);
        let out = render();
        assert!(out.contains("# HELP"), "exposition must include HELP lines");
        assert!(out.contains("# TYPE"), "exposition must include TYPE lines");
        assert!(
            out.contains("hydra_requests_total"),
            "requests counter must be registered"
        );
    }

    /// The raft/Arachne and materializer series must be GONE, or an old
    /// dashboard keeps rendering a flat line that no longer means anything.
    #[test]
    fn retired_control_plane_metrics_are_not_exposed() {
        let out = render();
        for dead in [
            "hydra_arachne_",
            "hydra_replica_materialize_retries_total",
            "hydra_registry_nodes",
            "hydra_registry_reaped_total",
            "hydra_control_snapshot_version",
        ] {
            assert!(!out.contains(dead), "{dead} is retired but still exposed");
        }
    }

    #[test]
    fn record_helpers_are_idempotent() {
        // Calling twice must not panic even if registered already.
        record_request("t", "p", "m", 200);
        record_request("t", "p", "m", 500);
        record_auth_decision("t", "allowed", "hit");
        record_breaker_transition("p", "dead");
        record_breaker_dead("p", 1);
        record_tokens("t", "p", "m", "prompt", 10);
        record_retry("t", "m", "connect");
        record_limit_rejected("t", "r", "count");
        record_route_error("t", "model_not_found");
        record_upstream_duration("p", "m", 0.1);
        record_request_duration("t", "p", "m", 0.2);
        record_ttft("t", "p", "m", 0.35);
        record_cached_tokens("t", "p", "m", 42);
        // Admission metrics (design-admission-queue §10).
        record_permit_inflight("p", 3);
        record_permit_available("p", 5);
        record_queue_depth("p", 2);
        record_queue_wait("p", 0.012);
        record_queue_drop("p", "timeout");
        record_admission_decision("p", "acquired");
        // Mid-stream observability (P2-9).
        record_mid_stream_error("p");
        // Config fanout (Phase 3a).
        record_config_reload("local", true);
        record_config_reload("pubsub", false);
        record_config_reload("poll", false);
        record_config_reload_duration(0.0);
        record_config_reload_duration(0.125);
        record_config_rows(0);
        record_config_rows(42);
        record_config_notify(true);
        record_config_notify(false);
        record_config_version(42);
        record_config_bus_lagged(0);
        record_config_bus_lagged(7);
        record_config_reload_coalesced();
        record_config_watch_restart("pubsub");
        record_config_watch_restart("poll");
        record_admin_audit_write("ok");
        record_admin_audit_write("error");
        record_admin_audit_deleted(3);
    }

    #[test]
    fn config_watch_liveness_gauge_tracks_the_last_successful_tick() {
        // Deterministic timestamp first, then the real helper: the second call
        // must move the gauge forward, which is what the alert compares.
        record_config_watch_ok_at(1_700_000_000);
        assert_eq!(config_watch_last_ok_unixtime(), 1_700_000_000.0);
        record_config_watch_ok_at(1_700_000_005);
        assert_eq!(config_watch_last_ok_unixtime(), 1_700_000_005.0);
        record_config_watch_ok();
        assert!(
            config_watch_last_ok_unixtime() >= 1_700_000_005.0,
            "the live helper must not move the gauge backwards"
        );
        // It is a real registered series, not just a helper-local value.
        assert!(
            render().contains("hydra_config_watch_last_ok_unixtime"),
            "the watcher-liveness gauge must appear on /metrics"
        );
    }

    #[test]
    fn config_reload_cost_metrics_are_registered() {
        record_config_reload_duration(0.042);
        assert!(
            render().contains("hydra_config_reload_duration_seconds_bucket"),
            "the reload-duration histogram must appear on /metrics"
        );
        record_config_rows(123);
        assert!(
            config_rows_loaded() >= 0.0,
            "the rows-loaded helper must read the registered gauge"
        );
        assert!(
            render().contains("hydra_config_rows_loaded"),
            "the rows-loaded gauge must appear on /metrics"
        );
    }

    #[test]
    fn config_watch_restart_counter_is_registered_and_increments() {
        let before = config_watch_restarts_total("pubsub");
        record_config_watch_restart("pubsub");
        assert!(
            config_watch_restarts_total("pubsub") >= before.saturating_add(1),
            "the restart helper must increment the registered series"
        );
        assert!(
            render().contains("hydra_config_watch_restarts_total"),
            "the config-watch restart counter must appear on /metrics"
        );
    }

    #[test]
    fn config_bus_lag_counter_is_registered() {
        record_config_bus_lagged(3);
        assert!(
            render().contains("hydra_config_bus_lagged_total"),
            "the config-bus lag counter must appear on /metrics"
        );
    }

    #[test]
    fn config_reload_coalesced_counter_is_registered_and_increments() {
        let before = config_reload_coalesced_total();
        record_config_reload_coalesced();
        assert!(
            config_reload_coalesced_total() >= before.saturating_add(1),
            "the coalesced-reload counter helper must increment the registered series"
        );
        assert!(
            render().contains("hydra_config_reload_coalesced_total"),
            "the coalesced-reload counter must appear on /metrics"
        );
    }

    #[test]
    fn admin_audit_write_counter_is_registered_and_increments() {
        let before = admin_audit_write_total("ok");
        record_admin_audit_write("ok");
        assert!(
            admin_audit_write_total("ok") >= before + 1.0,
            "the admin-audit helper must increment the registered series"
        );
        assert!(
            render().contains("hydra_admin_audit_write_total"),
            "the admin-audit outcome counter must appear on /metrics"
        );
    }

    #[test]
    fn admin_audit_deleted_counter_is_registered_and_increments() {
        let before = admin_audit_deleted_total();
        record_admin_audit_deleted(2);
        assert!(
            admin_audit_deleted_total() >= before + 2,
            "the retention helper must increment the registered series"
        );
        assert!(
            render().contains("hydra_admin_audit_deleted_total"),
            "the admin-audit retention counter must appear on /metrics"
        );
    }

    #[test]
    fn db_write_observability_helpers_are_registered() {
        // Counter: delta-based (the registry is process-global).
        let before = db_write_retries_total("retry");
        record_db_write_retry("retry");
        assert!(
            db_write_retries_total("retry") >= before + 1.0,
            "the retry helper must increment the registered series"
        );
        let before_exhausted = db_write_retries_total("exhausted");
        record_db_write_retry("exhausted");
        assert!(
            db_write_retries_total("exhausted") >= before_exhausted + 1.0,
            "the exhausted outcome must be a distinct series from retry"
        );

        // Histogram: observe then assert the registered bucket line is rendered.
        record_db_write_acquire(0.004);
        record_db_write_acquire(12.5);

        // Gauge: enter raises it. The post-exit value is NOT asserted: the gauge
        // is process-global and the live retry tests in `db::pool` may hold a
        // guard concurrently in a full `--lib` run.
        let waiters_before = db_write_waiters();
        record_db_write_waiter_enter();
        assert!(
            db_write_waiters() > waiters_before,
            "enter must raise the waiters gauge"
        );
        record_db_write_waiter_exit();

        let out = render();
        assert!(
            out.contains("hydra_db_write_retries_total"),
            "the retry counter must appear on /metrics"
        );
        assert!(
            out.contains("hydra_db_write_acquire_seconds_bucket"),
            "the acquisition histogram must appear on /metrics"
        );
        assert!(
            out.contains("hydra_db_write_waiters"),
            "the waiters gauge must appear on /metrics"
        );
    }

    #[test]
    fn allow_unused_registration_bindings() {
        use prometheus::register_int_counter;
        let _ = register_int_counter!("hydra_unused_test_marker", "test").ok();
        let _ = SNI_MISMATCH_METRIC;
    }

    #[test]
    fn usage_aggregate_groups_by_tenant_and_provider() {
        // Unique labels so the assertion is delta-based (the registry is
        // process-global and shared with other tests in this binary).
        let tag = format!("agg_{}", std::process::id());
        let tenant_a = format!("{tag}_tenant_a");
        let tenant_b = format!("{tag}_tenant_b");
        let prov_a = format!("{tag}_prov_a");
        let prov_b = format!("{tag}_prov_b");

        record_request(&tenant_a, &prov_a, "m", 200);
        record_request(&tenant_a, &prov_a, "m", 200);
        record_request(&tenant_a, &prov_b, "m", 500);
        record_request(&tenant_b, &prov_a, "m", 200);
        record_tokens(&tenant_a, &prov_a, "m", "prompt", 100);
        record_tokens(&tenant_a, &prov_a, "m", "completion", 40);
        record_tokens(&tenant_a, &prov_b, "m", "prompt", 10);

        let agg = usage_aggregate();

        // Totals: 4 requests, 150 tokens (110 prompt + 40 completion).
        assert!(
            agg.totals.requests >= 4,
            "totals.requests={}",
            agg.totals.requests
        );
        assert!(
            agg.totals.tokens >= 150,
            "totals.tokens={}",
            agg.totals.tokens
        );
        assert!(
            agg.totals.tokens_prompt >= 110,
            "totals.tokens_prompt={}",
            agg.totals.tokens_prompt
        );
        assert!(
            agg.totals.tokens_completion >= 40,
            "totals.tokens_completion={}",
            agg.totals.tokens_completion
        );

        // By tenant: tenant_a sees 3 requests / 150 tokens.
        let row_a = agg
            .by_tenant
            .iter()
            .find(|r| r.name == tenant_a)
            .expect("tenant_a row");
        assert!(row_a.requests >= 3, "tenant_a.requests={}", row_a.requests);
        assert!(row_a.tokens >= 150, "tenant_a.tokens={}", row_a.tokens);
        assert!(
            row_a.tokens_prompt >= 110,
            "tenant_a.tokens_prompt={}",
            row_a.tokens_prompt
        );
        assert!(
            row_a.tokens_completion >= 40,
            "tenant_a.tokens_completion={}",
            row_a.tokens_completion
        );
        let row_b = agg
            .by_tenant
            .iter()
            .find(|r| r.name == tenant_b)
            .expect("tenant_b row");
        assert!(row_b.requests >= 1, "tenant_b.requests={}", row_b.requests);
        assert_eq!(row_b.tokens, 0, "tenant_b has no token usage");

        // By provider: prov_a sees 3 requests / 140 tokens.
        let row_pa = agg
            .by_provider
            .iter()
            .find(|r| r.name == prov_a)
            .expect("prov_a row");
        assert!(row_pa.requests >= 3, "prov_a.requests={}", row_pa.requests);
        assert!(row_pa.tokens >= 140, "prov_a.tokens={}", row_pa.tokens);
        assert!(
            row_pa.tokens_prompt >= 100,
            "prov_a.tokens_prompt={}",
            row_pa.tokens_prompt
        );
        assert!(
            row_pa.tokens_completion >= 40,
            "prov_a.tokens_completion={}",
            row_pa.tokens_completion
        );
        let row_pb = agg
            .by_provider
            .iter()
            .find(|r| r.name == prov_b)
            .expect("prov_b row");
        assert!(row_pb.requests >= 1, "prov_b.requests={}", row_pb.requests);
        assert!(row_pb.tokens >= 10, "prov_b.tokens={}", row_pb.tokens);

        // Sorting: primary key is tokens desc.
        if let (Some(first), Some(second)) = (agg.by_tenant.first(), agg.by_tenant.get(1)) {
            assert!(
                first.tokens >= second.tokens,
                "by_tenant must be tokens-desc, got {} vs {}",
                first.tokens,
                second.tokens
            );
        }
    }
}
