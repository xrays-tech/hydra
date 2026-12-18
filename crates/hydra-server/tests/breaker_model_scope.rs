//! Host vs `(provider, model)` breaker isolation, against a real Pingora proxy
//! and real PostgreSQL/MySQL config rows. Wiremock serves both models from the
//! SAME provider row so a provider-level breaker would take the sibling down.
#![cfg(all(feature = "db", feature = "http-client", feature = "proxy"))]

mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use hydra_core::breaker::BreakerConfig;
use hydra_core::model::{
    Provider, ProviderKey, ProviderModel, Tenant, TenantModel, TenantProvider, UsageRecord,
};
use hydra_server::crypto::StaticKeyProvider;
use hydra_server::db as repo;
use hydra_server::proxy::breaker_wrap::CircuitBreaker;
use hydra_server::proxy::config::{BreakerPolicy, BreakerScope, ProxyConfig};
use hydra_server::proxy::limiter::RateLimiter;
use hydra_server::proxy::{AppState, HydraProxy};
use hydra_server::store::ConfigStore;
use pingora_core::server::configuration::Opt;
use pingora_core::server::Server;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct NoopSink;

impl hydra_server::usage::UsageSink for NoopSink {
    fn record(&self, _record: UsageRecord) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

const NOW: &str = "2026-01-01 00:00:00";

async fn seed_world(pool: &hydra_server::db::Pool, upstream: &str) {
    repo::insert_provider(
        pool,
        &Provider {
            id: "p1".into(),
            key: "host".into(),
            name: "Host".into(),
            endpoint: upstream.into(),
            weight: 1,
            created_at: NOW.into(),
            updated_at: NOW.into(),
            max_concurrency: None,
            max_queue_depth: None,
            queue_wait_timeout_ms: None,
        },
    )
    .await
    .expect("insert provider");
    for (id, key) in [("m_one", "model-one"), ("m_two", "model-two")] {
        repo::insert_provider_model(
            pool,
            &ProviderModel {
                id: id.into(),
                key: key.into(),
                name: key.into(),
                provider_id: "p1".into(),
                status: 1,
            },
        )
        .await
        .expect("insert provider_model");
    }
    repo::insert_provider_key(
        pool,
        &StaticKeyProvider::new([1u8; 32], 1),
        &ProviderKey {
            id: "pk1".into(),
            provider_id: "p1".into(),
            api_key: "sk-upstream".into(),
            created_at: NOW.into(),
        },
    )
    .await
    .expect("insert provider_key");
    repo::insert_tenant(
        pool,
        &Tenant {
            id: "t1".into(),
            name: "t1".into(),
            domain: "localhost".into(),
            cert_key: None,
            cert_file: None,
            enabled: true,
            created_at: NOW.into(),
            updated_at: NOW.into(),
        },
    )
    .await
    .expect("insert tenant");
    repo::insert_tenant_provider(
        pool,
        &TenantProvider {
            id: "tp1".into(),
            tenant_id: "t1".into(),
            provider_id: "p1".into(),
        },
    )
    .await
    .expect("insert tenant_provider");
    for (id, key) in [("tm_one", "model-one"), ("tm_two", "model-two")] {
        repo::insert_tenant_model(
            pool,
            &TenantModel {
                id: id.into(),
                tenant_id: "t1".into(),
                model_key: key.into(),
            },
        )
        .await
        .expect("insert tenant_model");
    }
    common::seed_api_identity(pool, "t1", "test-client-key").await;
}

async fn build_state(
    pool: &hydra_server::db::Pool,
    scope: BreakerScope,
) -> (Arc<AppState>, Arc<CircuitBreaker>) {
    let store = ConfigStore::load(pool.clone(), Arc::new(StaticKeyProvider::new([1u8; 32], 1)))
        .await
        .expect("ConfigStore::load");
    let breaker = Arc::new(
        CircuitBreaker::new(BreakerConfig::new(1))
            .with_canary_tuning(Duration::ZERO, Duration::ZERO),
    );
    let proxy = ProxyConfig {
        breaker: BreakerPolicy {
            scope,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_tests(
        store,
        breaker.clone(),
        Arc::new(RateLimiter::new()),
        Arc::new(NoopSink),
        proxy,
        hydra_server::tenant_api::TenantApiConfig::default(),
    );
    (state, breaker)
}

fn start_proxy(state: Arc<AppState>) -> String {
    let port = common::ephemeral_port();
    let listen_addr = format!("127.0.0.1:{port}");
    let app = HydraProxy::new(state).expect("build HydraProxy");
    let mut server = Server::new(Some(Opt::default())).expect("Server::new");
    server.bootstrap();
    let mut proxy_service = pingora_proxy::http_proxy_service(&server.configuration, app);
    proxy_service.add_tcp(&listen_addr);
    server.add_service(proxy_service);
    std::thread::spawn(move || {
        server.run_forever();
    });
    format!("http://localhost:{port}")
}

async fn wait_ready(root: &str) {
    let port: u16 = root
        .split("//")
        .nth(1)
        .and_then(|a| a.rsplit(':').next())
        .and_then(|p| p.parse().ok())
        .expect("proxy port");
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("proxy never became ready on port {port}");
}

async fn post(root: &str, body: &'static str) -> (u16, String) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("client");
    let r = client
        .post(format!("{root}/v1/chat/completions"))
        .header("authorization", "Bearer test-client-key")
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("send");
    (r.status().as_u16(), r.text().await.unwrap_or_default())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_models_failure_does_not_take_down_a_sibling_model() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("\"model\":\"model-one\""))
        .respond_with(ResponseTemplate::new(500).set_body_string("model-one is broken"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("\"model\":\"model-two\""))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id":"ok","object":"chat.completion","choices":[]}),
            ),
        )
        .mount(&upstream)
        .await;

    let pool = common::setup_pool().await;
    seed_world(&pool, &upstream.uri()).await;
    let (state, _breaker) = build_state(&pool, BreakerScope::Pair).await;
    let root = start_proxy(state);
    wait_ready(&root).await;

    let (s1, b1) = post(&root, r#"{"model":"model-one"}"#).await;
    assert_ne!(s1, 200, "model-one fails; body={b1}");
    let (s2, b2) = post(&root, r#"{"model":"model-two"}"#).await;
    assert_eq!(s2, 200, "sibling model must stay routable; body={b2}");

    let hits = upstream
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|req| String::from_utf8_lossy(&req.body).contains("\"model\":\"model-two\""))
        .count();
    assert_eq!(hits, 1, "model-two must reach the upstream exactly once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn passthrough_failure_does_not_touch_the_breaker() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("{}"))
        .respond_with(ResponseTemplate::new(500).set_body_string("no model route"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("\"model\":\"model-one\""))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id":"ok","object":"chat.completion","choices":[]}),
            ),
        )
        .mount(&upstream)
        .await;

    let pool = common::setup_pool().await;
    seed_world(&pool, &upstream.uri()).await;
    let (state, breaker) = build_state(&pool, BreakerScope::Pair).await;
    let root = start_proxy(state);
    wait_ready(&root).await;

    let (s1, _) = post(&root, "{}").await;
    assert_ne!(s1, 200, "passthrough upstream 500 is not a success");
    assert!(
        breaker.dead_providers().is_empty(),
        "a model-less request must not poison any model"
    );
    let (s2, body) = post(&root, r#"{"model":"model-one"}"#).await;
    assert_eq!(s2, 200, "model-one stays routable; body={body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_unreachable_excludes_every_model() {
    let pool = common::setup_pool().await;
    seed_world(&pool, "http://127.0.0.1:9").await;
    let (state, _breaker) = build_state(&pool, BreakerScope::Pair).await;
    let root = start_proxy(state);
    wait_ready(&root).await;

    let (s1, _) = post(&root, r#"{"model":"model-one"}"#).await;
    assert_ne!(s1, 200);
    let (s2, _) = post(&root, r#"{"model":"model-two"}"#).await;
    assert_eq!(
        s2, 503,
        "a host-dead provider must exclude the sibling model too"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_shape_4xx_does_not_trip_either_tier() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("\"model\":\"model-one\""))
        .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("\"model\":\"model-two\""))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id":"ok","object":"chat.completion","choices":[]}),
            ),
        )
        .mount(&upstream)
        .await;

    let pool = common::setup_pool().await;
    seed_world(&pool, &upstream.uri()).await;
    let (state, breaker) = build_state(&pool, BreakerScope::Pair).await;
    let root = start_proxy(state);
    wait_ready(&root).await;

    let (s1, _) = post(&root, r#"{"model":"model-one"}"#).await;
    assert_eq!(s1, 400, "4xx must pass through");
    assert!(!breaker.is_dead("p1"), "a 400 is not provider ill health");
    let (s2, _) = post(&root, r#"{"model":"model-two"}"#).await;
    assert_eq!(s2, 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_scope_restores_the_legacy_collateral_break() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("\"model\":\"model-one\""))
        .respond_with(ResponseTemplate::new(500).set_body_string("broken"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("\"model\":\"model-two\""))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id":"ok","object":"chat.completion","choices":[]}),
            ),
        )
        .mount(&upstream)
        .await;

    let pool = common::setup_pool().await;
    seed_world(&pool, &upstream.uri()).await;
    let (state, breaker) = build_state(&pool, BreakerScope::Provider).await;
    let root = start_proxy(state);
    wait_ready(&root).await;

    let (s1, _) = post(&root, r#"{"model":"model-one"}"#).await;
    assert_ne!(s1, 200);
    assert_eq!(
        breaker.dead_tier("p1", "model-one"),
        Some(hydra_core::breaker::DeadTier::Host),
        "provider mode maps pair failures to the host tier"
    );
    let (s2, _) = post(&root, r#"{"model":"model-two"}"#).await;
    assert_eq!(
        s2, 503,
        "legacy provider mode restores the collateral break"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pair_canary_is_dialled_first_and_recovers_only_that_pair() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("\"model\":\"model-one\""))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id":"ok","object":"chat.completion","choices":[]}),
            ),
        )
        .mount(&upstream)
        .await;

    let pool = common::setup_pool().await;
    seed_world(&pool, &upstream.uri()).await;
    let (state, breaker) = build_state(&pool, BreakerScope::Pair).await;
    let root = start_proxy(state);
    wait_ready(&root).await;

    breaker.on_pair_failure("p1", "model-one");
    assert_eq!(
        breaker.dead_tier("p1", "model-one"),
        Some(hydra_core::breaker::DeadTier::Pair)
    );
    let (status, body) = post(&root, r#"{"model":"model-one"}"#).await;
    assert_eq!(
        status, 200,
        "the canary must be dialled and succeed; body={body}"
    );
    assert_eq!(
        breaker.dead_tier("p1", "model-one"),
        None,
        "a successful real-traffic canary revives the pair"
    );
    let hits = upstream.received_requests().await.unwrap_or_default();
    assert_eq!(hits.len(), 1, "the canary is a real upstream request");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_scope_model_less_failure_trips_host_and_passthrough_skips_it() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("broken"))
        .mount(&upstream)
        .await;

    let pool = common::setup_pool().await;
    seed_world(&pool, &upstream.uri()).await;
    let (state, breaker) = build_state(&pool, BreakerScope::Provider).await;
    let root = start_proxy(state);
    wait_ready(&root).await;

    let (s1, _) = post(&root, "{}").await;
    assert_eq!(s1, 500, "the upstream error is surfaced");
    assert_eq!(
        breaker.dead_tier("p1", "model-one"),
        Some(hydra_core::breaker::DeadTier::Host),
        "provider scope accounts a model-less failure at the host tier"
    );
    let before = upstream.received_requests().await.unwrap_or_default().len();
    let (s2, _) = post(&root, "{}").await;
    assert_eq!(
        s2, 503,
        "passthrough skips a host-dead provider in provider scope"
    );
    let after = upstream.received_requests().await.unwrap_or_default().len();
    assert_eq!(after, before, "the dead provider must not be dialled again");
}
