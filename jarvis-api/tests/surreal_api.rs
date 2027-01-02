//! Security-critical HTTP round trips against a disposable SurrealDB service.

use jarvis_store::serde_bridge::{BindExt, TakeExt};
use std::{
    env,
    sync::{Arc, RwLock},
};

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use ed25519_dalek::{Signer, SigningKey};
use jarvis_agent::Sandbox;
use serde_json::{json, Value};
use sha2::Digest as _;
use surrealdb::{engine::remote::ws::Ws, opt::auth::Root, Surreal};
use tower::ServiceExt;

use jarvis_market_data::wallet::Chain;

use jarvis_api::{
    build_router, build_tcp_router, AppState, AuthLimits, RateLimiter, JARVIS_SYSTEM_FALLBACK,
};

#[path = "audit_errors/mod.rs"]
mod audit_errors;

#[path = "realtime/mod.rs"]
mod realtime;

#[path = "account/mod.rs"]
mod account;

#[path = "copier/mod.rs"]
mod copier;

#[path = "photos/mod.rs"]
mod photos;

#[path = "unstored/mod.rs"]
mod unstored;

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn state(db: jarvis_store::Database, sandbox: Option<Sandbox>) -> AppState {
    AppState {
        realtime: Default::default(),
        db: db.clone(),
        environment: "test".to_string(),
        require_https: false,
        dev_enrollment: true,
        ibkr: None,
        ibkr_status: Default::default(),
        llm: jarvis_llm::stub(),
        fast_intent_router: None,
        llm_max_tokens: 256,
        jarvis_system: Arc::from(JARVIS_SYSTEM_FALLBACK),
        speech: jarvis_speech::stub(),
        speech_verify_threshold: 0.5,
        registry: Arc::new(RwLock::new(jarvis_registry::Registry {
            host: jarvis_registry::HostInfo {
                os: "fixture".into(),
                arch: "x86_64".into(),
                cpu: "fixture".into(),
                cpu_cores: 1,
                mem_total_gb: 1.0,
                gpu: String::new(),
            },
            software: vec![],
            brains: vec![],
            models: vec![],
            active_brain: "fixture".into(),
        })),
        registry_input: Arc::new(jarvis_registry::CollectInput::default()),
        model_policy: Arc::new(jarvis_llm::LiveModelPolicy::new(
            jarvis_llm::ModelAccessPolicy::deny_by_default(),
        )),
        model_routing: Arc::default(),
        pricing_registry: Arc::new(jarvis_usage::PricingRegistry::builtin()),
        usage_snapshot_path: None,
        privileged_broker_socket: None,
        model_control: Arc::new(jarvis_api::model_control::ModelControl::new(None)),
        codex_broker_socket: None,
        budget_cents: Arc::new(std::sync::atomic::AtomicU64::new(5000)),
        spent_cents: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        budget_gate: Arc::new(jarvis_api::budget_gate::BudgetGate::new(
            jarvis_usage::BudgetBook::new(
                jarvis_usage::BudgetLimits {
                    monthly_soft_cents: 4_000,
                    monthly_hard_cents: 5_000,
                    per_request_hard_cents: 500,
                },
                0,
            ),
            Arc::new(db),
        )),
        eur_per_usd: 0.92,
        agent_enabled: sandbox.is_some(),
        agent_registry: None,
        agent_sandbox: sandbox.map(Arc::new),
        rate_limiter: Arc::new(RateLimiter::new()),
        auth_limits: AuthLimits::default(),
        unix_proxy_uid: None,
        bootstrap_enrollment: None,
        app_update_mirror: None,
        notifier: Default::default(),
        memecoin: Default::default(),
        auto_research: Default::default(),
        copier: None,
        copier_broker: None,
        page_reader: None,
        public_hostname: None,
        chat_search: None,
        chat_summary: None,
        memory_enabled: true,
        github: Default::default(),
        jobs: Default::default(),
        photos: Default::default(),
        crypto: Arc::new(jarvis_api::crypto::CryptoHandle::new(vec![
            Chain::Bitcoin,
            Chain::Ethereum,
            Chain::Base,
            Chain::Arbitrum,
            Chain::Optimism,
            Chain::Polygon,
            Chain::Solana,
        ])),
    }
}

/// SurrealDB may reject the losing concurrent lease with a retryable
/// transaction conflict instead of matching zero rows. Both mean "not leased";
/// any other error still fails the test.
fn lost_race(
    result: Result<
        Option<jarvis_usage::coding_reservations::LeasedReservation>,
        jarvis_store::StoreError,
    >,
) -> Result<Option<jarvis_usage::coding_reservations::LeasedReservation>, jarvis_store::StoreError>
{
    match result {
        Err(error) if format!("{error:?}").contains("read or write conflict") => Ok(None),
        other => other,
    }
}

#[tokio::test]
#[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
async fn coding_subscription_reservation_is_server_issued_single_lease_and_zero_api_spend(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("reservation_fixture_{}", uuid::Uuid::now_v7().simple()),
        "test",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let user = uuid::Uuid::now_v7();
    let other_user = uuid::Uuid::now_v7();
    let session = uuid::Uuid::now_v7();
    let id = jarvis_usage::coding_reservations::reserve(&db, user, session).await?;
    assert!(jarvis_usage::coding_reservations::lease(
        &db,
        id,
        other_user,
        session,
        uuid::Uuid::now_v7(),
        60
    )
    .await?
    .is_none());
    let run_a = uuid::Uuid::now_v7();
    let run_b = uuid::Uuid::now_v7();
    let (a, b) = tokio::join!(
        jarvis_usage::coding_reservations::lease(&db, id, user, session, run_a, 60),
        jarvis_usage::coding_reservations::lease(&db, id, user, session, run_b, 60),
    );
    let a = lost_race(a)?;
    let b = lost_race(b)?;
    assert_eq!(
        usize::from(a.is_some()) + usize::from(b.is_some()),
        1,
        "concurrent lease must have exactly one winner"
    );
    let winner = if a.is_some() { run_a } else { run_b };
    assert!(jarvis_usage::coding_reservations::finish(&db, id, winner, true).await?);
    assert!(jarvis_usage::coding_reservations::lease(
        &db,
        id,
        user,
        session,
        uuid::Uuid::now_v7(),
        60
    )
    .await?
    .is_none());
    let mut query = db.query("SELECT status,api_spend_cents,compute_class,run_id FROM coding_reservations WHERE record::id(id)=$id LIMIT 1")
        .bind_vars(json!({"id":id.to_string()})).await?.check()?;
    let rows: Vec<Value> = query.take_serde(0)?;
    assert_eq!(rows[0]["status"], "settled");
    assert_eq!(rows[0]["compute_class"], "subscription");
    assert_eq!(rows[0]["api_spend_cents"], 0);
    assert_eq!(rows[0]["run_id"], winner.to_string());
    let expired = jarvis_usage::coding_reservations::reserve(&db, user, session).await?;
    assert!(jarvis_usage::coding_reservations::lease(
        &db,
        expired,
        user,
        uuid::Uuid::now_v7(),
        uuid::Uuid::now_v7(),
        60
    )
    .await?
    .is_none());
    assert!(jarvis_usage::coding_reservations::lease(
        &db,
        expired,
        user,
        session,
        uuid::Uuid::now_v7(),
        u64::from(jarvis_usage::coding_reservations::MAX_RUNTIME_SECS) + 1
    )
    .await?
    .is_none());
    db.query("UPDATE coding_reservations SET expires_at=time::now()-1s WHERE record::id(id)=$id RETURN NONE")
        .bind_vars(json!({"id":expired.to_string()})).await?.check()?;
    assert!(jarvis_usage::coding_reservations::lease(
        &db,
        expired,
        user,
        session,
        uuid::Uuid::now_v7(),
        60
    )
    .await?
    .is_none());
    let released = jarvis_usage::coding_reservations::reserve(&db, user, session).await?;
    let cancelled_run = uuid::Uuid::now_v7();
    assert!(jarvis_usage::coding_reservations::lease(
        &db,
        released,
        user,
        session,
        cancelled_run,
        60
    )
    .await?
    .is_some());
    assert!(jarvis_usage::coding_reservations::finish(&db, released, cancelled_run, false).await?);
    assert!(jarvis_usage::coding_reservations::lease(
        &db,
        released,
        user,
        session,
        uuid::Uuid::now_v7(),
        60
    )
    .await?
    .is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires disposable JARVIS_SURREAL_TEST_* database"]
async fn durable_budget_reservations_survive_restart_and_expire(
) -> Result<(), Box<dyn std::error::Error>> {
    use jarvis_api::budget_gate::BudgetGate;
    use std::time::Duration;

    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("budget_fixture_{}", uuid::Uuid::now_v7().simple()),
        "test",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let gate = || {
        BudgetGate::new(
            jarvis_usage::BudgetBook::new(
                jarvis_usage::BudgetLimits {
                    monthly_soft_cents: 100,
                    monthly_hard_cents: 100,
                    per_request_hard_cents: 100,
                },
                0,
            ),
            Arc::new(db.clone()),
        )
    };
    let before = gate();
    let held = before.reserve("held", 60, Duration::from_secs(600)).await;
    let lapsing = before.reserve("lapsing", 40, Duration::from_secs(1)).await;
    assert_eq!((held, lapsing), (Ok(()), Ok(())));
    tokio::time::sleep(Duration::from_millis(2_100)).await;

    // A fresh gate stands in for a restarted Core.
    let after = gate();
    after.reconcile().await?;
    assert_eq!(after.snapshot().reserved_cents, 60);
    assert!(after.cancel("held").await);
    after.reconcile().await?;
    assert_eq!(after.snapshot().reserved_cents, 0);
    let mut rows = db
        .query("SELECT task_id, status FROM llm_budget_reservations ORDER BY task_id")
        .await?
        .check()?;
    let rows: Vec<Value> = rows.take_serde(0)?;
    let statuses: Vec<&str> = rows
        .iter()
        .filter_map(|row| row["status"].as_str())
        .collect();
    assert_eq!(statuses, ["released", "expired"]);
    Ok(())
}

#[tokio::test]
async fn every_application_update_route_requires_authentication_before_storage_access() {
    // An unconnected database proves missing authentication does not query it.
    let mut fixture = state(jarvis_store::Database::init(), None).await;
    fixture.require_https = true;
    fixture.app_update_mirror = Some(
        jarvis_api::AppUpdateMirror::new(
            "/nonexistent-fixture/desktop",
            "https://jarvis.example.com",
        )
        .unwrap()
        .with_mobile_root("/nonexistent-fixture/mobile")
        .unwrap(),
    );
    let app = build_router(fixture);
    for path in [
        "/v1/app-updates/capability",
        "/v1/app-updates/stable/linux/x86_64/0.1.0?client_protocol=1",
        "/v1/app-updates/artifacts/0.1.0/linux/x86_64/Jarvis_0.1.0_linux_x86_64.AppImage",
        "/v1/app-updates/android/1?client_protocol=1",
        "/v1/app-updates/android/download",
        "/v1/app-updates/ios/0.1.0",
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test]
async fn api_responses_are_never_cached_by_default() {
    let app = build_router(state(jarvis_store::Database::init(), None).await);
    for path in ["/livez", "/v1/auth/me"] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store",
            "{path}"
        );
    }
}

#[tokio::test]
async fn production_tcp_listener_serves_only_health_probes() {
    let mut fixture = state(jarvis_store::Database::init(), None).await;
    fixture.environment = "production".to_string();
    let app = build_tcp_router(fixture);
    let get = |path: &str| {
        Request::builder()
            .uri(path)
            // A local process forging the proxy's headers gains nothing.
            .header("x-forwarded-for", "10.23.45.10")
            .header("x-forwarded-proto", "https")
            .header(header::AUTHORIZATION, "Bearer forged")
            .body(Body::empty())
            .unwrap()
    };
    for path in [
        "/",
        "/v1/auth/me",
        "/v1/auth/challenge",
        "/v1/events",
        "/mcp",
    ] {
        let response = app.clone().oneshot(get(path)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
    let response = app.clone().oneshot(get("/livez")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Routed to the probe: an unconnected database reports not ready.
    let response = app.oneshot(get("/readyz")).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json_body(response).await["status"], "degraded");

    // Outside production TCP keeps the full API for development and tests.
    let response = build_tcp_router(state(jarvis_store::Database::init(), None).await)
        .oneshot(get("/v1/auth/me"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn dev_enrollment_is_refused_unless_enabled_outside_production() {
    let body = json!({"name": "attacker", "platform": "ios", "public_key": hex::encode([7u8; 32])});
    for (environment, dev_enrollment) in [("test", false), ("production", true)] {
        let mut fixture = state(jarvis_store::Database::init(), None).await;
        fixture.environment = environment.to_string();
        fixture.dev_enrollment = dev_enrollment;
        let response = build_router(fixture)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/auth/enroll")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{environment} {dev_enrollment}"
        );
    }
}

/// Owner read models for the app share the `Authed` gate of `/v1/system/*`.
const OWNER_READ_MODELS: [&str; 2] = ["/v1/agents", "/v1/system/services"];

#[tokio::test]
async fn owner_read_models_refuse_missing_or_invalid_sessions() {
    // An unconnected database cannot authenticate any token.
    let app = build_router(state(jarvis_store::Database::init(), None).await);
    for path in OWNER_READ_MODELS {
        for authorization in [None, Some("Bearer not-a-session"), Some("Basic b3duZXI=")] {
            let mut request = Request::builder().uri(path);
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{path} {authorization:?}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn owner_read_models_answer_an_owner_session() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let app = build_router(state(db, None).await);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let get = |path: &'static str| {
        app.clone().oneshot(
            Request::builder()
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
    };

    // No bundle (development): an empty list with a reason, never a 500.
    let agents = get("/v1/agents").await?;
    assert_eq!(agents.status(), StatusCode::OK);
    let agents = json_body(agents).await;
    assert_eq!(agents["agents"], json!([]));
    assert_eq!(agents["agent_count"], 0);
    assert_eq!(agents["unavailable_reason"], "agent_bundle_unavailable");

    // Fixed labels in a fixed order, whatever the runner's systemd says.
    let services = get("/v1/system/services").await?;
    assert_eq!(services.status(), StatusCode::OK);
    let services = json_body(services).await;
    assert_eq!(services["services"][0]["label"], "Core");
    assert_eq!(services["services"].as_array().map(Vec::len), Some(7));
    assert_eq!(services["disks"][0]["label"], "system");
    assert_eq!(services["disks"][1]["label"], "data");
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn owner_brain_preference_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let app = build_router(state(db, None).await);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let request = |method: &'static str, body: Option<Value>| {
        let builder = Request::builder()
            .method(method)
            .uri("/v1/system/brain")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json");
        app.clone().oneshot(
            builder
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
                .unwrap(),
        )
    };

    // Local Ollama is allowed without a policy entry. Set twice: the second
    // write must update the same row, not trip the unique user index.
    for model in ["llama3", "qwen3"] {
        let set = request("PUT", Some(json!({"provider": "ollama", "model": model}))).await?;
        assert_eq!(set.status(), StatusCode::OK);
        let get = json_body(request("GET", None).await?).await;
        assert_eq!(
            get["default"],
            json!({"mode": "pinned", "provider": "ollama", "model": model})
        );
    }

    let auto = request("PUT", Some(json!({"provider": null, "model": null}))).await?;
    assert_eq!(auto.status(), StatusCode::OK);
    let get = json_body(request("GET", None).await?).await;
    assert_eq!(get["default"], json!({"mode": "auto"}));
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_second_voice_enrolment_replaces_the_first() -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("voice_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let app = build_router(state(db.clone(), None).await);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let enrol = |hertz: f32| {
        // A second of a tone with an overtone; another pitch is another voice.
        let pcm: Vec<i16> = (0..16_000)
            .map(|i| {
                let t = i as f32 / 16_000.0 * std::f32::consts::TAU;
                ((t * hertz).sin() * 8_000.0 + (t * hertz * 2.7).sin() * 4_000.0) as i16
            })
            .collect();
        let request = Request::builder()
            .method("POST")
            .uri("/v1/voice/enroll")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"sample_rate": 16_000, "pcm": pcm}).to_string(),
            ))
            .unwrap();
        let app = app.clone();
        async move { app.oneshot(request).await.unwrap() }
    };
    let profiles = || async {
        db.query("SELECT VALUE encoding::base64::encode(embedding) FROM voice_profiles")
            .await?
            .check()?
            .take_serde::<Vec<String>>(0)
    };
    assert_eq!(enrol(180.0).await.status(), StatusCode::OK);
    let first = profiles().await?;
    assert_eq!(first.len(), 1);
    assert_eq!(enrol(900.0).await.status(), StatusCode::OK);
    let second = profiles().await?;
    assert_eq!(second.len(), 1);
    assert_ne!(second, first, "the second enrolment is the stored one");

    // A refused enrolment says so and keeps the profile.
    db.query("DEFINE FIELD OVERWRITE dims ON voice_profiles TYPE int ASSERT false")
        .await?
        .check()?;
    let refused = enrol(300.0).await;
    assert_eq!(refused.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(json_body(refused).await, json!({"error": "internal error"}));
    assert_eq!(profiles().await?, second);
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn security_audit_retention_and_dropped_summary() -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("audit_fixture_{}", uuid::Uuid::now_v7().simple()),
        "test",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let mut fixture = state(db.clone(), None).await;
    // Let every failed login reach the handler; only the audit budget applies.
    fixture.auth_limits.login_per_min = 100;
    fixture.auth_limits.login_max_failures = 100;
    let app = build_router(fixture.clone());

    // Eleven unauthenticated failures: ten fill the per-kind budget, one is
    // dropped and counted.
    for _ in 0..11 {
        let body = json!({
            "device_id": uuid::Uuid::now_v7(),
            "challenge_id": uuid::Uuid::now_v7(),
            "signature": "00".repeat(64),
        });
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&body)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    for (age, event) in [
        ("181d", "fixture.old"),
        ("200d", "fixture.old"),
        ("1000d", "fixture.old"),
        ("1d", "fixture.recent"),
        ("179d", "fixture.recent"),
    ] {
        db.query(format!(
            "CREATE security_audit SET id = $id, ts = time::now() - {age}, \
             device_id = NONE, event = $event, outcome = 'ok', detail = NONE RETURN NONE"
        ))
        .bind_vars(json!({"id": uuid::Uuid::now_v7().to_string(), "event": event}))
        .await?
        .check()?;
    }

    assert_eq!(jarvis_api::prune_security_audit(&db).await?, 3);
    jarvis_api::run_audit_maintenance(&fixture).await;

    let count = |event: &'static str| {
        let db = db.clone();
        async move {
            let mut response = db
                .query("SELECT count() AS n FROM security_audit WHERE event = $event GROUP ALL")
                .bind_vars(json!({"event": event}))
                .await?
                .check()?;
            let rows: Vec<Value> = response.take_serde(0)?;
            Ok::<_, surrealdb::Error>(rows.first().and_then(|r| r["n"].as_u64()).unwrap_or(0))
        }
    };
    assert_eq!(count("fixture.old").await?, 0);
    assert_eq!(count("fixture.recent").await?, 2);
    assert_eq!(count("auth.login").await?, 10);
    let mut summary = db
        .query("SELECT outcome, detail FROM security_audit WHERE event = 'audit.unauthenticated'")
        .await?
        .check()?;
    let summary: Vec<Value> = summary.take_serde(0)?;
    assert_eq!(summary, vec![json!({"outcome": "dropped", "detail": "1"})]);
    // Nothing left to prune or report.
    assert_eq!(jarvis_api::prune_security_audit(&db).await?, 0);
    Ok(())
}

async fn enroll_login(app: &axum::Router, signing: &SigningKey) -> (String, Vec<u8>) {
    let enroll = app.clone().oneshot(Request::builder().method("POST").uri("/v1/auth/enroll")
        .header(header::CONTENT_TYPE, "application/json").body(Body::from(serde_json::to_vec(&json!({"name":"test", "platform":"ios", "public_key": hex::encode(signing.verifying_key().to_bytes())})).unwrap())).unwrap()).await.unwrap();
    assert_eq!(enroll.status(), StatusCode::OK);
    let device_id = json_body(enroll).await["device_id"]
        .as_str()
        .unwrap()
        .to_string();
    let challenge = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/challenge")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({"device_id": device_id})).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let challenge = json_body(challenge).await;
    let nonce = hex::decode(challenge["nonce"].as_str().unwrap()).unwrap();
    let login = |signature: [u8; 64]| {
        app.clone().oneshot(Request::builder().method("POST").uri("/v1/auth/login")
            .header(header::CONTENT_TYPE, "application/json").body(Body::from(serde_json::to_vec(&json!({"device_id": device_id, "challenge_id": challenge["challenge_id"], "signature": hex::encode(signature)})).unwrap())).unwrap())
    };
    // A signature over the bare nonce is not a login proof.
    let raw = login(signing.sign(&nonce).to_bytes()).await.unwrap();
    assert_eq!(raw.status(), StatusCode::UNAUTHORIZED);
    let message = jarvis_client_core::login_message(
        challenge["challenge_id"].as_str().unwrap().parse().unwrap(),
        device_id.parse().unwrap(),
        &nonce,
    )
    .unwrap();
    let login = login(signing.sign(&message).to_bytes()).await.unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    (
        json_body(login).await["token"]
            .as_str()
            .unwrap()
            .to_string(),
        nonce,
    )
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn unlock_requests_are_rate_limited_superseded_and_audited(
) -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let app = build_router(state(db.clone(), None).await);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let request = |uri: String, method: &str| {
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
    };
    let mut ids = Vec::new();
    for _ in 0..3 {
        let response = request("/v1/auth/unlock/request".into(), "POST").await?;
        assert_eq!(response.status(), StatusCode::OK);
        ids.push(
            json_body(response).await["request_id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    let limited = request("/v1/auth/unlock/request".into(), "POST").await?;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    // Superseded requests are denied in storage but still read as pending.
    let live: Vec<String> = db
        .query("SELECT VALUE record::id(id) FROM unlock_requests WHERE status = 'pending'")
        .await?
        .take_serde(0)?;
    assert_eq!(live, vec![ids[2].clone()]);
    let status = request(format!("/v1/auth/unlock/{}", ids[0]), "GET").await?;
    assert_eq!(json_body(status).await["status"], "pending");
    let mut audited: Vec<String> = db
        .query("SELECT VALUE detail FROM security_audit WHERE event = 'unlock.request' AND outcome = 'created'")
        .await?
        .take_serde(0)?;
    audited.sort();
    ids.sort();
    assert_eq!(audited, ids);
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn push_targets_are_bound_to_the_caller_validated_and_revoked_with_the_device(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let app = build_router(state(db.clone(), None).await);
    let (phone, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let (laptop, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |token: &str, method: &str, body: Option<Value>| {
        let mut request = Request::builder()
            .method(method)
            .uri("/v1/devices/self/push")
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        app.clone().oneshot(
            request
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
                .unwrap(),
        )
    };
    let device_of = |token: String| {
        let app = app.clone();
        async move {
            let me = app
                .oneshot(
                    Request::builder()
                        .uri("/v1/auth/me")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            json_body(me).await["device_id"]
                .as_str()
                .unwrap()
                .parse::<uuid::Uuid>()
                .unwrap()
        }
    };
    let (phone_id, laptop_id) = (
        device_of(phone.clone()).await,
        device_of(laptop.clone()).await,
    );
    let user = jarvis_identity::get_device(&db, phone_id)
        .await?
        .unwrap()
        .user_id;
    let phone_token = "AB".repeat(32);
    let unauthenticated = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/v1/devices/self/push")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"apns_token": phone_token, "apns_env": "sandbox"}).to_string(),
                ))
                .unwrap(),
        )
        .await?;
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    for bad in [
        json!({"apns_token": "ab".repeat(31), "apns_env": "sandbox"}),
        json!({"apns_token": "ab".repeat(101), "apns_env": "sandbox"}),
        json!({"apns_token": "zz".repeat(32), "apns_env": "sandbox"}),
        json!({"apns_token": "ab".repeat(32), "apns_env": "development"}),
    ] {
        assert_eq!(
            call(&phone, "PUT", Some(bad)).await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    // Unknown fields (such as another device id) are refused, not ignored.
    let foreign =
        json!({"apns_token": "ab".repeat(32), "apns_env": "sandbox", "device_id": laptop_id});
    assert!(call(&phone, "PUT", Some(foreign))
        .await?
        .status()
        .is_client_error());
    let set = |token: &str, apns: &str| {
        call(
            token,
            "PUT",
            Some(json!({"apns_token": apns, "apns_env": "sandbox"})),
        )
    };
    // The rate limit counts every write, valid or not: continue on a fresh
    // limiter so the budget below is exact.
    assert_eq!(
        set(&laptop, &"cd".repeat(32)).await?.status(),
        StatusCode::NO_CONTENT
    );
    let fresh = build_router(state(db.clone(), None).await);
    let set_fresh = |token: &str, apns: String| {
        fresh.clone().oneshot(
            Request::builder()
                .method("PUT")
                .uri("/v1/devices/self/push")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"apns_token": apns, "apns_env": "sandbox"}).to_string(),
                ))
                .unwrap(),
        )
    };
    assert_eq!(
        set_fresh(&phone, phone_token.clone()).await?.status(),
        StatusCode::NO_CONTENT
    );
    // Stored lowercase, one row per device; the requester is never a target.
    let targets = |except| jarvis_identity::apns_targets(&db, user, except, "sandbox", 8);
    let mut all = targets(None).await?;
    all.sort();
    assert_eq!(all, ["ab".repeat(32), "cd".repeat(32)]);
    assert_eq!(targets(Some(laptop_id)).await?, ["ab".repeat(32)]);
    assert!(
        jarvis_identity::apns_targets(&db, user, None, "production", 8)
            .await?
            .is_empty()
    );
    // A token re-registered by another device moves to it.
    assert_eq!(
        set_fresh(&laptop, phone_token.clone()).await?.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(targets(Some(laptop_id)).await?, Vec::<String>::new());
    assert_eq!(
        set_fresh(&phone, phone_token.clone()).await?.status(),
        StatusCode::NO_CONTENT
    );
    // Six writes per minute: two used above.
    for _ in 0..4 {
        assert_eq!(
            set_fresh(&phone, phone_token.clone()).await?.status(),
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        set_fresh(&phone, phone_token.clone()).await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    // DELETE removes only the caller's own target.
    assert_eq!(
        call(&laptop, "DELETE", None).await?.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(targets(None).await?, ["ab".repeat(32)]);
    // Revoking the device deletes its target with it.
    jarvis_identity::revoke_device(&db, phone_id).await?;
    let left: Vec<Value> = db
        .query("SELECT * FROM device_push_targets")
        .await?
        .take_serde(0)?;
    assert!(left.is_empty());

    // A token held by another account's device never moves across accounts,
    // and the stranger's device cannot take this account's token either.
    let stranger = jarvis_identity::create_user(&db, "other fixture owner").await?;
    let (stranger_device, _) = jarvis_identity::register_device(
        &db,
        stranger.id,
        "other phone",
        jarvis_identity::Platform::Ios,
        "ed25519",
        &SigningKey::from_bytes(&rand::random())
            .verifying_key()
            .to_bytes(),
    )
    .await?;
    let stranger_token = "ef".repeat(32);
    jarvis_identity::set_push_target(&db, stranger_device.id, &stranger_token, "sandbox").await?;
    assert_eq!(
        set(&laptop, &stranger_token).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        set(&laptop, &"cd".repeat(32)).await?.status(),
        StatusCode::NO_CONTENT
    );
    assert!(matches!(
        jarvis_identity::set_push_target(&db, stranger_device.id, &"cd".repeat(32), "sandbox")
            .await,
        Err(jarvis_identity::IdentityError::AuthFailed)
    ));
    assert_eq!(
        jarvis_identity::apns_targets(&db, stranger.id, None, "sandbox", 8).await?,
        [stranger_token]
    );
    assert_eq!(targets(None).await?, ["cd".repeat(32)]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn signed_agent_approval_is_single_use_and_core_stays_denied(
) -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let root = std::env::temp_dir().join(format!("jarvis_surreal_agent_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&root)?;
    let app = build_router(state(db.clone(), Some(Sandbox::new(&root)?)).await);
    let signing = SigningKey::from_bytes(&rand::random());
    let (token, _) = enroll_login(&app, &signing).await;
    let device_id = {
        let me = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/auth/me")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        uuid::Uuid::parse_str(json_body(me).await["device_id"].as_str().unwrap())?
    };
    let post = |uri: String, body: Value| {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    };
    let propose = |content: &str| {
        post(
            "/v1/agent/action".into(),
            json!({"type":"write_file","path":"note.txt","content":content}),
        )
    };
    let approve = |id: &str, signature: &str| {
        post(
            format!("/v1/agent/pending/{id}/approve"),
            json!({ "signature": signature }),
        )
    };
    // Sign exactly what `GET /v1/agent/pending` lists for `id`.
    let list = || {
        Request::builder()
            .uri("/v1/agent/pending")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    };
    let listed = json_body(app.clone().oneshot(list()).await.unwrap()).await;
    assert_eq!(listed["pending"].as_array().map(Vec::len), Some(0));
    let sign_listed = |listed: &Value, id: &str| -> String {
        let entry = listed["pending"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["pending_id"] == id)
            .unwrap();
        assert_eq!(entry["approval_message"], "agent-approval-v1");
        let message = jarvis_client_core::agent_approval_message(
            uuid::Uuid::parse_str(id).unwrap(),
            &hex::decode(entry["nonce"].as_str().unwrap()).unwrap(),
            &hex::decode(entry["action_sha256"].as_str().unwrap()).unwrap(),
            device_id,
        )
        .unwrap();
        hex::encode(signing.sign(&message).to_bytes())
    };

    let a = json_body(app.clone().oneshot(propose("ok")).await.unwrap()).await;
    let a_id = a["pending_id"].as_str().unwrap().to_string();
    let b = json_body(app.clone().oneshot(propose("other")).await.unwrap()).await;
    let b_id = b["pending_id"].as_str().unwrap().to_string();
    let listed = json_body(app.clone().oneshot(list()).await.unwrap()).await;
    let a_entry = listed["pending"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pending_id"] == a_id.as_str())
        .unwrap();
    assert_eq!(
        a_entry["action_sha256"],
        hex::encode(sha2::Sha256::digest(
            br#"{"type":"write_file","path":"note.txt","content":"ok"}"#
        ))
    );
    // The list carries the exact bytes `action_sha256` hashes.
    assert_eq!(
        a_entry["action_json"],
        r#"{"type":"write_file","path":"note.txt","content":"ok"}"#
    );
    let a_signature = sign_listed(&listed, &a_id);
    let b_signature = sign_listed(&listed, &b_id);

    // A phone cannot approve an action too large to list in full, nor a kind
    // outside the mobile allowlist, even with a valid signature. The limit is
    // on the stored JSON: 16384 bytes are listed, 16385 are not.
    let overhead = r#"{"type":"write_file","path":"note.txt","content":""}"#.len();
    let max = jarvis_client_core::MAX_REVIEWABLE_ACTION_JSON_LEN;
    let at_limit = json_body(
        app.clone()
            .oneshot(propose(&"x".repeat(max - overhead)))
            .await
            .unwrap(),
    )
    .await;
    let at_limit_id = at_limit["pending_id"].as_str().unwrap().to_string();
    let large = json_body(
        app.clone()
            .oneshot(propose(&"x".repeat(max + 1 - overhead)))
            .await
            .unwrap(),
    )
    .await;
    let large_id = large["pending_id"].as_str().unwrap().to_string();
    let other = json_body(app.clone().oneshot(propose("kind")).await.unwrap()).await;
    let other_id = other["pending_id"].as_str().unwrap().to_string();
    db.query("UPDATE agent_pending_actions SET action = $action WHERE record::id(id) = $id")
        .bind_vars(json!({"id": other_id, "action": r#"{"type":"claude_code","prompt":"x"}"#}))
        .await?
        .check()?;
    let listed = json_body(app.clone().oneshot(list()).await.unwrap()).await;
    let large_entry = listed["pending"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pending_id"] == large_id.as_str())
        .unwrap();
    assert!(large_entry["action_json"].is_null());
    let at_limit_entry = listed["pending"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pending_id"] == at_limit_id.as_str())
        .unwrap();
    assert_eq!(
        at_limit_entry["action_json"].as_str().map(str::len),
        Some(max)
    );
    // A device that cannot approve never receives action_json.
    let set_platform = |platform: &'static str| {
        let db = db.clone();
        async move {
            db.query("UPDATE devices SET platform = $platform WHERE record::id(id) = $id")
                .bind_vars(json!({"platform": platform, "id": device_id.to_string()}))
                .await?
                .check()
        }
    };
    set_platform("linux").await?;
    let as_linux = json_body(app.clone().oneshot(list()).await.unwrap()).await;
    set_platform("ios").await?;
    assert!(as_linux["pending"]
        .as_array()
        .unwrap()
        .iter()
        .all(|entry| entry["action_json"].is_null()));
    for id in [&large_id, &other_id] {
        let signature = sign_listed(&listed, id);
        assert_eq!(
            app.clone()
                .oneshot(approve(id, &signature))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    // A login/unlock-style raw nonce signature is refused.
    let raw = hex::encode(
        signing
            .sign(&hex::decode(a["nonce"].as_str().unwrap())?)
            .to_bytes(),
    );
    assert_eq!(
        app.clone()
            .oneshot(approve(&a_id, &raw))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // A signature for action A never approves action B.
    assert_eq!(
        app.clone()
            .oneshot(approve(&b_id, &a_signature))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // The kill switch refuses approval before anything runs.
    let mut disabled = state(db.clone(), Some(Sandbox::new(&root)?)).await;
    disabled.agent_enabled = false;
    assert_eq!(
        build_router(disabled)
            .oneshot(approve(&a_id, &a_signature))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // A stored action changed after it was listed no longer matches its hash.
    db.query("UPDATE agent_pending_actions SET action = $action WHERE record::id(id) = $id")
        .bind_vars(json!({
            "id": b_id,
            "action": r#"{"type":"write_file","path":"note.txt","content":"tampered"}"#,
        }))
        .await?
        .check()?;
    assert_eq!(
        app.clone()
            .oneshot(approve(&b_id, &b_signature))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // Deny still needs no signature.
    let denied = app
        .clone()
        .oneshot(post(format!("/v1/agent/pending/{b_id}/deny"), json!({})))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::OK);
    assert_eq!(json_body(denied).await["status"], "denied");

    assert_eq!(
        app.clone()
            .oneshot(approve(&a_id, &a_signature))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(std::fs::read_to_string(root.join("note.txt"))?, "ok");
    assert_eq!(
        app.clone()
            .oneshot(approve(&a_id, &a_signature))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let core = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/agent/action")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::from(
                    serde_json::to_vec(
                        &json!({"type":"write_file","path":"jarvis-core/Jarvis.md","content":"no"}),
                    )
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(core.status(), StatusCode::FORBIDDEN);
    // At most 16 live pending actions per user; three (at_limit, large,
    // other) are live. A deny or an expiry frees a slot.
    let mut more = Vec::new();
    for _ in 0..13 {
        let created = app.clone().oneshot(propose("more")).await.unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        more.push(
            json_body(created).await["pending_id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    let status = |response: axum::response::Response| response.status();
    assert_eq!(
        status(app.clone().oneshot(propose("one too many")).await.unwrap()),
        StatusCode::TOO_MANY_REQUESTS
    );
    let listed = json_body(app.clone().oneshot(list()).await.unwrap()).await;
    assert_eq!(listed["pending"].as_array().map(Vec::len), Some(16));
    let denied = app
        .clone()
        .oneshot(post(
            format!("/v1/agent/pending/{}/deny", more[0]),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::OK);
    assert_eq!(
        status(app.clone().oneshot(propose("after deny")).await.unwrap()),
        StatusCode::OK
    );
    assert_eq!(
        status(app.clone().oneshot(propose("full again")).await.unwrap()),
        StatusCode::TOO_MANY_REQUESTS
    );
    db.query(
        "UPDATE agent_pending_actions SET expires_at = time::now() - 1s WHERE record::id(id) = $id",
    )
    .bind_vars(json!({"id": more[1]}))
    .await?
    .check()?;
    assert_eq!(
        status(app.clone().oneshot(propose("after expiry")).await.unwrap()),
        StatusCode::OK
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn current_month_usage_aggregates_work_before_and_after_first_call(
) -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_usage_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;

    let empty = jarvis_usage::month_statistics(&db).await?;
    assert_eq!(empty.totals.requests, 0);
    assert!(empty.by_backend.is_empty());
    assert!(empty.by_model.is_empty());
    assert!(empty.daily.is_empty());

    jarvis_usage::record(
        &db,
        &jarvis_usage::UsageEntry {
            request_id: uuid::Uuid::now_v7().to_string(),
            backend: "ollama-cloud".to_owned(),
            model: "fixture-model".to_owned(),
            requested_route: None,
            actual_provider: None,
            cost_estimate_classification: "known".to_owned(),
            routing_mode: "test".to_owned(),
            quality_tier: "test".to_owned(),
            agent_id: None,
            latency_ms: 25,
            status: "succeeded".to_owned(),
            failure_category: None,
            fallback_count: 0,
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 10,
            cache_write_tokens: 5,
            cost_eur: 0.01,
        },
    )
    .await?;

    let populated = jarvis_usage::month_statistics(&db).await?;
    assert_eq!(populated.totals.requests, 1);
    assert_eq!(populated.totals.total_tokens, 135);
    assert_eq!(populated.by_backend.len(), 1);
    assert_eq!(populated.by_backend[0].backend, "ollama-cloud");
    assert_eq!(populated.by_model.len(), 1);
    assert_eq!(
        populated.by_model[0].model.as_deref(),
        Some("fixture-model")
    );
    assert_eq!(populated.daily.len(), 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn month_statistics_break_down_agents_latency_failures_and_fallbacks(
) -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_usage_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;

    // A pre-telemetry row has none of the routing fields and must not break
    // the aggregate (NONE latency, failure category and fallback count).
    db.query(
        "CREATE llm_usage SET id = $id, ts = time::now(), backend = 'ollama-cloud', model = 'legacy', \
         input_tokens = 1, output_tokens = 1, cache_read_tokens = 0, cache_write_tokens = 0, cost_eur = 0.0",
    )
    .bind_vars(json!({"id": uuid::Uuid::now_v7().to_string()}))
    .await?
    .check()?;
    let entry = |agent: Option<&str>, latency_ms, fallback_count| jarvis_usage::UsageEntry {
        request_id: uuid::Uuid::now_v7().to_string(),
        backend: "ollama-cloud".to_owned(),
        model: "fixture-model".to_owned(),
        requested_route: None,
        actual_provider: None,
        cost_estimate_classification: "known".to_owned(),
        routing_mode: "test".to_owned(),
        quality_tier: "test".to_owned(),
        agent_id: agent.map(str::to_owned),
        latency_ms,
        status: "succeeded".to_owned(),
        failure_category: None,
        fallback_count,
        input_tokens: 10,
        output_tokens: 5,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cost_eur: 0.01,
    };
    // The same constructor Core's metering uses for a call without a reply.
    let failed = jarvis_usage::UsageEntry::failed(
        "ollama-cloud",
        "fixture-model",
        "timeout",
        jarvis_usage::UsageMetadata {
            agent_id: Some("researcher".to_owned()),
            latency_ms: 300,
            ..Default::default()
        },
    );
    for row in [
        entry(Some("researcher"), 100, 2),
        failed,
        // Unmeasured internal call: counted, but excluded from latency.
        entry(None, 0, 0),
    ] {
        jarvis_usage::record(&db, &row).await?;
    }

    // A failed call is not billed, so it never consumes the monthly cap.
    let month_total = jarvis_usage::month_total_eur(&db).await?;
    assert!((month_total - 0.02).abs() < 1e-9, "{month_total}");
    let stats = jarvis_usage::month_statistics(&db).await?;
    assert_eq!(stats.totals.requests, 4);
    assert_eq!(stats.totals.failures, 1);
    assert_eq!(stats.totals.fallbacks, 2);
    let p50 = stats.totals.latency_p50_ms.ok_or("missing p50")?;
    let p95 = stats.totals.latency_p95_ms.ok_or("missing p95")?;
    assert!((100..=300).contains(&p50) && (p50..=300).contains(&p95));
    assert_eq!(stats.by_backend.len(), 1);
    assert_eq!(stats.by_backend[0].totals.failures, 1);
    assert!(stats.by_backend[0].totals.latency_p95_ms.is_some());

    let agents = jarvis_usage::month_agent_statistics(&db).await?;
    assert_eq!(agents.len(), 1);
    let agent = &agents[0];
    assert_eq!(agent.agent_id, "researcher");
    assert_eq!((agent.totals.requests, agent.totals.total_tokens), (2, 15));
    assert!((agent.totals.cost_eur - 0.01).abs() < 1e-9);
    assert_eq!((agent.totals.failures, agent.totals.fallbacks), (1, 2));
    assert!(agent.totals.latency_p50_ms.is_some());
    // RFC 3339 text from `time::format(.., '%+')`, e.g. 2026-10-04T11:07:31.123+00:00.
    let last_used = agent.last_used.as_deref().ok_or("missing last_used")?;
    assert_eq!(last_used.as_bytes().get(10), Some(&b'T'), "{last_used}");
    assert!(last_used.ends_with("+00:00"), "{last_used}");

    assert_eq!(stats.failures_by_category.len(), 1);
    assert_eq!(stats.failures_by_category[0].category, "timeout");
    assert_eq!(stats.failures_by_category[0].requests, 1);
    Ok(())
}

const MEME_ROUTES: [(&str, &str); 16] = [
    ("GET", "/v1/trading/meme/overview"),
    ("GET", "/v1/trading/meme/candidates?limit=5"),
    ("GET", "/v1/trading/meme/trades"),
    ("POST", "/v1/trading/meme/pause"),
    ("GET", "/v1/trading/meme/strategies"),
    ("GET", "/v1/trading/meme/strategies/a-survivor-momentum"),
    (
        "POST",
        "/v1/trading/meme/strategies/a-survivor-momentum/disable",
    ),
    (
        "POST",
        "/v1/trading/meme/strategies/a-survivor-momentum/enable/challenge",
    ),
    (
        "POST",
        "/v1/trading/meme/strategies/a-survivor-momentum/enable",
    ),
    ("GET", "/v1/trading/meme/decisions?limit=5"),
    ("GET", "/v1/trading/meme/copy/wallets"),
    ("GET", "/v1/trading/meme/copy/wallets/So11111111111111111111111111111111111111112"),
    (
        "POST",
        "/v1/trading/meme/copy/wallets/So11111111111111111111111111111111111111112/disable",
    ),
    (
        "POST",
        "/v1/trading/meme/copy/wallets/So11111111111111111111111111111111111111112/enable/challenge",
    ),
    (
        "POST",
        "/v1/trading/meme/copy/wallets/So11111111111111111111111111111111111111112/enable",
    ),
    ("GET", "/v1/trading/meme/copy/signals?limit=5"),
];

#[tokio::test]
async fn memecoin_paper_routes_refuse_missing_or_invalid_sessions() {
    // An unconnected database cannot authenticate any token.
    let fixture = state(jarvis_store::Database::init(), None).await;
    let handle = fixture.memecoin.clone();
    let app = build_router(fixture);
    for (method, path) in MEME_ROUTES {
        for authorization in [None, Some("Bearer not-a-session")] {
            let mut request = Request::builder().method(method).uri(path);
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }
    // Disabled by default, and an unauthenticated pause changes nothing.
    assert!(!handle.enabled() && !handle.running() && !handle.paused());
    assert!(!handle
        .copy
        .disabled("So11111111111111111111111111111111111111112"));
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn memecoin_paper_routes_are_read_only_except_pause() -> Result<(), Box<dyn std::error::Error>>
{
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let audit_db = db.clone();
    let app = build_router(state(db, None).await);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |method: &'static str, path: &'static str| {
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
    };

    let overview = json_body(call("GET", "/v1/trading/meme/overview").await?).await;
    assert_eq!(overview["mode"], "paper");
    assert_eq!(overview["enabled"], false);
    assert_eq!(overview["paused"], false);
    assert!(overview.get("equity_usd").is_none());
    let candidates = json_body(call("GET", "/v1/trading/meme/candidates").await?).await;
    assert_eq!(candidates, json!({ "candidates": [] }));
    // Three rows, two with the same time: pages of two, then the rest.
    audit_db
        .query(
            "CREATE memecoin_candidates SET id = 'c1', mint = $mint, observed_at = <datetime>'2026-11-01T00:00:00Z', strategy_version = 1;
             CREATE memecoin_candidates SET id = 'c2', mint = $mint, observed_at = <datetime>'2026-11-01T00:00:00Z', strategy_version = 1;
             CREATE memecoin_candidates SET id = 'c3', mint = $mint, observed_at = <datetime>'2026-11-02T00:00:00Z', strategy_version = 1;",
        )
        .bind_vars(("mint", "So11111111111111111111111111111111111111112"))
        .await?
        .check()?;
    let first = json_body(call("GET", "/v1/trading/meme/candidates?limit=2").await?).await;
    assert_eq!(first["candidates"].as_array().map(Vec::len), Some(2));
    let cursor = first["next_before"].as_str().ok_or("no next_before")?;
    let next: &'static str = format!("/v1/trading/meme/candidates?limit=2&before={cursor}").leak();
    let last = json_body(call("GET", next).await?).await;
    assert_eq!(last["candidates"].as_array().map(Vec::len), Some(1));
    assert_eq!(last["candidates"][0]["observed_at"], "2026-11-01T00:00:00Z");
    assert!(last.get("next_before").is_none());
    let oversized: &'static str =
        format!("/v1/trading/meme/candidates?before=1.{}", "61".repeat(64)).leak();
    let trades = json_body(call("GET", "/v1/trading/meme/trades?limit=100").await?).await;
    assert_eq!(trades["trades"], json!([]));
    for bad in [
        "/v1/trading/meme/trades?limit=0",
        "/v1/trading/meme/candidates?limit=101",
        "/v1/trading/meme/candidates?limit=x",
        "/v1/trading/meme/candidates?before=",
        "/v1/trading/meme/candidates?before=x",
        "/v1/trading/meme/candidates?before=1.zz",
        oversized,
    ] {
        assert_eq!(
            call("GET", bad).await?.status(),
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    // There is no way to resume over HTTP.
    for path in ["/v1/trading/meme/resume", "/v1/trading/meme/unpause"] {
        assert_eq!(call("POST", path).await?.status(), StatusCode::NOT_FOUND);
    }
    for _ in 0..2 {
        let paused = call("POST", "/v1/trading/meme/pause").await?;
        assert_eq!(paused.status(), StatusCode::OK);
    }
    let overview = json_body(call("GET", "/v1/trading/meme/overview").await?).await;
    assert_eq!(overview["paused"], true);
    assert!(overview["paused_at"].is_string());
    // Each pause is in the security audit, with the device that made it.
    let audited: Vec<Option<String>> = audit_db
        .query("SELECT VALUE device_id FROM security_audit WHERE event = 'memecoin.paper.pause' AND outcome = 'paused'")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(audited.len(), 2);
    assert!(audited.iter().all(Option::is_some));
    Ok(())
}

const IBKR_STATUS: &str = "/v1/trading/ibkr/status";

const TRADING_ROUTES: [&str; 3] = [
    "/v1/trading/portfolio",
    "/v1/trading/portfolio/history?range=1M",
    "/v1/trading/instruments/12345/bars?range=1D",
];

#[tokio::test]
async fn trading_routes_refuse_missing_or_invalid_sessions() {
    let app = build_router(state(jarvis_store::Database::init(), None).await);
    for path in TRADING_ROUTES.into_iter().chain([IBKR_STATUS]) {
        for authorization in [None, Some("Bearer not-a-session")] {
            let mut request = Request::builder().uri(path);
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
    }
}

/// A fake IBKR broker on a temporary socket: one canned reply per request
/// kind, like `jarvis-ibkr-broker` (JSON line in, JSON line out).
async fn fake_ibkr_broker(dir: &std::path::Path) -> jarvis_ibkr::broker::BrokerClient {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let socket = dir.join("broker.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                let _ = BufReader::new(read).read_line(&mut line).await;
                let request: Value = serde_json::from_str(&line).unwrap_or_default();
                let reply = match request["kind"].as_str() {
                    Some("accounts") => r#"{"ok":[{"accountId":"U1234567","currency":"EUR"}]}"#,
                    Some("positions") => {
                        r#"{"ok":[{"conid":12345,"contractDesc":"VANGUARD FTSE ALL-WORLD","ticker":"VWCE","assetClass":"STK","currency":"EUR","position":"10","mktPrice":"120.5","mktValue":"1205","avgPrice":"101.25"},{"conid":265598,"ticker":"AAPL","assetClass":"STK","currency":"USD","position":"1","mktPrice":"200","mktValue":"200","avgPrice":"150"}]}"#
                    }
                    Some("ledger") => {
                        r#"{"ok":{"BASE":{"netliquidationvalue":"2205.5","cashbalance":"1000.5"}}}"#
                    }
                    Some("history") if request["period"] == "1d" && request["bar"] == "5min" => {
                        r#"{"ok":{"data":[{"t":1730419200000,"o":"120","h":"121.5","l":"119","c":"121","v":"1500"}]}}"#
                    }
                    _ => r#"{"error":{"code":"invalid_request"}}"#,
                };
                let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
            });
        }
    });
    // SAFETY: geteuid has no preconditions.
    jarvis_ibkr::broker::BrokerClient::new(socket, unsafe { libc::geteuid() })
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn trading_routes_serve_the_synced_portfolio_read_only(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let dir = tempfile::tempdir()?;
    let client = fake_ibkr_broker(dir.path()).await;

    // Off by default: every route answers "not configured".
    let off = build_router(state(db.clone(), None).await);
    let (token, _) = enroll_login(&off, &SigningKey::from_bytes(&rand::random())).await;
    let call = |app: &axum::Router, method: &str, path: &str| {
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
    };
    for path in TRADING_ROUTES {
        let response = call(&off, "GET", path).await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(
            json_body(response).await["error"],
            "IBKR portfolio sync is not configured"
        );
    }

    // The status route answers 200 with "off": a status, not an error.
    let response = call(&off, "GET", IBKR_STATUS).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["overall"], "off");
    assert_eq!(body["sync"]["state"], "off");
    assert!(body["broker"]["reachable"].is_null() && body["token"].is_null());
    assert_eq!(body["problems"][0]["code"], "sync_disabled");

    let mut on_state = state(db.clone(), None).await;
    on_state.ibkr = Some(Arc::new(client.clone()));
    on_state.ibkr_status = Arc::new(jarvis_api::ibkr::SyncStatusHandle::new(
        jarvis_api::ibkr::SyncMode::On,
    ));
    let on = build_router(on_state);
    // Enabled, before the first sync: no data yet, still "not connected".
    for path in &TRADING_ROUTES[..2] {
        let response = call(&on, "GET", path).await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }

    let portfolio = jarvis_api::ibkr::fetch(&client).await?;
    jarvis_api::ibkr::store::write_snapshot(&db, &portfolio).await?;

    // The fake broker predates the status request.
    let response = call(&on, "GET", IBKR_STATUS).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["sync"]["state"], "starting");
    assert!(body["sync"]["last_success_at"].is_string());
    assert_eq!(body["broker"]["reachable"], true);
    let codes: Vec<&str> = body["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["code"].as_str())
        .collect();
    assert!(codes.contains(&"broker_restart_needed"), "{codes:?}");
    assert!(!codes.contains(&"core_store_unavailable"), "{codes:?}");

    let body = json_body(call(&on, "GET", "/v1/trading/portfolio").await?).await;
    assert_eq!(body["source"], "IBKR");
    assert!(body["as_of"].is_string() && body.get("delay_minutes").is_none());
    assert_eq!(body["base_currency"], "EUR");
    assert_eq!(body["net_liquidation"], "2205.5");
    assert_eq!(body["cash"], "1000.5");
    assert_eq!(body["positions"][0]["conid"], 12345);
    assert_eq!(body["positions"][0]["symbol"], "VWCE");
    assert_eq!(body["positions"][0]["market_value"], "1205");
    assert_eq!(body["positions"][0]["weight_pct"], "54.64");
    // The USD position is left out of the positions and reported instead.
    assert_eq!(body["positions"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["skipped_count"], 1);
    assert_eq!(
        body["skipped_positions"],
        json!([{ "symbol": "AAPL", "currency": "USD" }])
    );
    let response = call(&on, "GET", "/v1/trading/instruments/265598/bars?range=1D").await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let body = json_body(call(&on, "GET", "/v1/trading/portfolio/history?range=ALL").await?).await;
    assert_eq!(body["range"], "ALL");
    assert_eq!(body["points"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["points"][0]["value"], "2205.5");

    let body = json_body(call(&on, "GET", TRADING_ROUTES[2]).await?).await;
    assert_eq!(body["conid"], 12345);
    assert_eq!(body["symbol"], "VWCE");
    assert_eq!(body["currency"], "EUR");
    assert_eq!(body["range"], "1D");
    assert_eq!(body["bars"][0]["c"], "121");

    for (path, status) in [
        ("/v1/trading/portfolio/history", StatusCode::BAD_REQUEST),
        (
            "/v1/trading/portfolio/history?range=2Y",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/v1/trading/instruments/0/bars?range=1D",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/v1/trading/instruments/12345/bars?range=10Y",
            StatusCode::BAD_REQUEST,
        ),
        // Only held instruments: Core is no general market data proxy.
        (
            "/v1/trading/instruments/999/bars?range=1D",
            StatusCode::NOT_FOUND,
        ),
        // The fake broker refuses this period: the upstream error is a 503.
        (
            "/v1/trading/instruments/12345/bars?range=1W",
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        assert_eq!(call(&on, "GET", path).await?.status(), status, "{path}");
    }
    // Read-only: no write method on any trading route, and the legacy
    // gateway routes are gone.
    for path in TRADING_ROUTES.into_iter().chain([IBKR_STATUS]) {
        for method in ["POST", "PUT", "DELETE"] {
            assert_eq!(
                call(&on, method, path).await?.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method} {path}"
            );
        }
    }
    for path in ["/v1/broker/ibkr/status", "/v1/broker/ibkr/positions"] {
        assert_eq!(
            call(&on, "GET", path).await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn memecoin_strategies_disable_at_once_and_enable_only_with_a_fresh_signature(
) -> Result<(), Box<dyn std::error::Error>> {
    use jarvis_api::memecoin::{self, store};
    use jarvis_client_core::realtime::Event;
    use rust_decimal::Decimal;

    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    // Base rules none of the seeds loosens.
    let rules = jarvis_onchain::filter::FilterRules {
        min_liquidity_usd: Decimal::ZERO,
        min_pool_age: time::Duration::ZERO,
        max_top_holders_share: Decimal::ONE,
        max_sell_impact_bps: 10_000,
        allowed_extensions: vec![],
        max_snapshot_age: time::Duration::minutes(1),
        min_lp_lock_remaining: time::Duration::ZERO,
    };
    memecoin::seed_strategies(&db, &rules).await?;
    let state = state(db.clone(), None).await;
    let mut listener = state
        .realtime
        .subscribe(uuid::Uuid::now_v7(), uuid::Uuid::now_v7())
        .ok_or("no subscription")?;
    listener.receiver.try_recv()?;
    // What apps heard since the last call.
    let mut heard = || {
        std::iter::from_fn(|| listener.receiver.try_recv().ok())
            .map(|envelope| envelope.event.clone())
            .collect::<Vec<_>>()
    };
    let changed = |version: u32, enabled: bool| Event::MemeStrategyChanged {
        strategy_id: "a-survivor-momentum".into(),
        version,
        enabled,
    };
    let app = build_router(state);
    let signing = SigningKey::from_bytes(&rand::random());
    let (token, _) = enroll_login(&app, &signing).await;
    let call = |method: &'static str, path: String, body: Option<Value>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        app.clone().oneshot(request.body(body).unwrap())
    };
    let me = json_body(call("GET", "/v1/auth/me".into(), None).await?).await;
    let device: uuid::Uuid = me["device_id"].as_str().ok_or("no device")?.parse()?;
    let base = "/v1/trading/meme/strategies";
    let a = format!("{base}/a-survivor-momentum");

    let listed = json_body(call("GET", base.into(), None).await?).await;
    assert_eq!(listed["strategies"].as_array().map(Vec::len), Some(3));
    assert_eq!(listed["strategies"][0]["family"], "a");
    assert_eq!(listed["strategies"][0]["performance"]["trades"], 0);
    let detail = json_body(call("GET", a.clone(), None).await?).await;
    assert_eq!(detail["enabled"], true);
    let seeded = u32::try_from(detail["active_version"].as_u64().ok_or("no version")?)?;
    assert_eq!(detail["versions"][0]["author"], "seed");
    assert_eq!(detail["versions"][0]["diff"], Value::Null);
    assert_eq!(detail["versions"][0]["config"]["id"], "a-survivor-momentum");
    assert_eq!(
        detail["active_config_sha256"].as_str().map(str::len),
        Some(64)
    );
    assert_eq!(
        call("GET", format!("{base}/A!"), None).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call("GET", format!("{base}/missing"), None).await?.status(),
        StatusCode::NOT_FOUND
    );
    // Nothing to enable yet.
    let challenge = call("POST", format!("{a}/enable/challenge"), None).await?;
    assert_eq!(challenge.status(), StatusCode::CONFLICT);
    // Only a device that can approve may ask for a challenge.
    let set_platform = |platform: &'static str| {
        let db = db.clone();
        async move {
            db.query("UPDATE devices SET platform = $platform WHERE record::id(id) = $id")
                .bind_vars(json!({"platform": platform, "id": device.to_string()}))
                .await?
                .check()
        }
    };
    set_platform("linux").await?;
    let challenge = call("POST", format!("{a}/enable/challenge"), None).await?;
    assert_eq!(challenge.status(), StatusCode::FORBIDDEN);
    set_platform("ios").await?;

    // Disabling needs only the session, and holds as the owner's.
    let disabled = call("POST", format!("{a}/disable"), None).await?;
    assert_eq!(disabled.status(), StatusCode::OK);
    let detail = json_body(call("GET", a.clone(), None).await?).await;
    assert_eq!(
        (
            detail["enabled"].clone(),
            detail["disabled_by_owner"].clone()
        ),
        (json!(false), json!(true))
    );
    assert_eq!(heard(), [changed(seeded, false)]);
    assert_eq!(
        call("POST", format!("{base}/missing/disable"), None)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert!(heard().is_empty());

    let enable = |signature: String| {
        call(
            "POST",
            format!("{a}/enable"),
            Some(json!({ "signature": signature })),
        )
    };
    let new_challenge = || async {
        let response = call("POST", format!("{a}/enable/challenge"), None)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        json_body(response).await
    };
    let sign = |challenge: &Value, version: u32| {
        let message = jarvis_client_core::meme_strategy_enable_message(
            "a-survivor-momentum",
            version,
            &hex::decode(challenge["config_sha256"].as_str().unwrap()).unwrap(),
            &hex::decode(challenge["nonce"].as_str().unwrap()).unwrap(),
            device,
        )
        .unwrap();
        hex::encode(signing.sign(&message).to_bytes())
    };
    // Without a challenge there is nothing to sign.
    assert_eq!(
        enable("00".repeat(64)).await?.status(),
        StatusCode::CONFLICT
    );
    // A signature over other bytes fails and uses the challenge up.
    let first = new_challenge().await;
    assert_eq!(first["message"], "meme-strategy-enable-v1");
    // The challenge carries the exact bytes it binds.
    let config_json = first["config_json"].as_str().ok_or("no config")?;
    assert_eq!(
        first["config_sha256"],
        hex::encode(sha2::Sha256::digest(config_json.as_bytes()))
    );
    let version = u32::try_from(first["version"].as_u64().ok_or("no version")?)?;
    assert_eq!(
        enable(sign(&first, version + 1)).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        enable(sign(&first, version)).await?.status(),
        StatusCode::CONFLICT
    );
    // A good signature enables it, once.
    let second = new_challenge().await;
    let good = sign(&second, version);
    // Refused enables are not heard.
    assert!(heard().is_empty());
    assert_eq!(enable(good.clone()).await?.status(), StatusCode::OK);
    assert_eq!(heard(), [changed(version, true)]);
    let detail = json_body(call("GET", a.clone(), None).await?).await;
    assert_eq!(
        (
            detail["enabled"].clone(),
            detail["disabled_by_owner"].clone()
        ),
        (json!(true), json!(false))
    );
    assert_eq!(enable(good).await?.status(), StatusCode::CONFLICT);
    assert!(heard().is_empty());

    // A version switch after the challenge voids the signature.
    assert_eq!(
        call("POST", format!("{a}/disable"), None).await?.status(),
        StatusCode::OK
    );
    let third = new_challenge().await;
    let mut config = jarvis_onchain::config::seeds()[0].clone();
    config.version = version + 10;
    config.parent = Some(version);
    config.stop_loss_bps = 1_500;
    store::insert_strategy_version(
        &db,
        &store::StrategyVersion {
            version: config.version,
            strategy_id: config.id.clone(),
            family: store::StrategyFamily::A,
            parent_version: Some(version),
            author: store::StrategyAuthor::Claude,
            params: serde_json::to_string(&config)?,
            rationale: Some("Tighter stop.".into()),
            backtest: None,
            created_at: time::OffsetDateTime::now_utc(),
        },
    )
    .await?;
    assert_eq!(
        store::set_active_version(&db, "a-survivor-momentum", config.version, "claude").await?,
        Some(false)
    );
    assert_eq!(
        enable(sign(&third, version)).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(heard(), [changed(version, false)]);
    let detail = json_body(call("GET", a.clone(), None).await?).await;
    assert_eq!(detail["enabled"], false);
    assert_eq!(detail["active_version"], config.version);
    assert_eq!(detail["versions"][0]["rationale"], "Tighter stop.");
    assert_eq!(
        detail["versions"][0]["diff"],
        json!([{"field": "stop_loss_bps", "from": 2_000, "to": 1_500}])
    );

    // Every enable attempt and disable is audited with its device.
    let outcomes: Vec<String> = db
        .query("SELECT VALUE outcome FROM (SELECT outcome, ts FROM security_audit WHERE event = 'memecoin.strategy.enable' ORDER BY ts)")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(
        outcomes,
        [
            "no_challenge",
            "denied",
            "no_challenge",
            "enabled",
            "no_challenge",
            "changed"
        ]
    );
    let disables: Vec<String> = db
        .query("SELECT VALUE outcome FROM (SELECT outcome, ts FROM security_audit WHERE event = 'memecoin.strategy.disable' ORDER BY ts)")
        .await?
        .check()?
        .take_serde(0)?;
    assert_eq!(disables, ["disabled", "not_found", "disabled"]);

    // Decisions are listed within bounds.
    let decisions = json_body(call("GET", "/v1/trading/meme/decisions".into(), None).await?).await;
    assert_eq!(decisions["decisions"], json!([]));
    for bad in ["limit=0", "limit=101", "limit=x"] {
        let response = call("GET", format!("/v1/trading/meme/decisions?{bad}"), None).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn memecoin_copy_wallets_disable_at_once_and_enable_only_with_a_signature(
) -> Result<(), Box<dyn std::error::Error>> {
    use jarvis_api::memecoin::copy::store as copy_store;
    use jarvis_client_core::realtime::Event;
    use jarvis_onchain::copy::{GateRules, Side, WalletSource, WalletStatus};
    use rust_decimal::Decimal;
    use time::{Duration, OffsetDateTime};

    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    const WALLET: &str = "6pKzXHu1bVW9QY2HzVYtBVAp8fyhv7AjSoq2N3gX2LpQ";
    const UNKNOWN: &str = "DRpbCBMxVnDK7maPM5tGv6MvB3v1sRMC86PZ8okm21hy";
    const MINT: &str = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
    copy_store::add_wallet(&db, WALLET, WalletSource::Owner, "profile").await?;
    let now = OffsetDateTime::now_utc();
    for n in 0..25_i64 {
        let at = now - Duration::minutes(30 - n);
        copy_store::insert_signal(
            &db,
            &copy_store::Signal {
                id: format!("s{n:02}"),
                wallet: WALLET.into(),
                mint: MINT.into(),
                side: Side::Buy,
                leader_signature: "5".repeat(87),
                slot: 300_000_000,
                leader_at: at - Duration::seconds(5),
                detected_at: at,
                fill_at: Some(at + Duration::seconds(2)),
                leader_price_usd: Decimal::new(1, 4),
                our_price_usd: Some(Decimal::new(105, 6)),
                lateness_bps: Some(500),
                outcome: copy_store::Outcome::Shadow,
                strategy_version: 1_000_004,
            },
        )
        .await?;
    }
    let state = state(db.clone(), None).await;
    let handle = state.memecoin.clone();
    let mut listener = state
        .realtime
        .subscribe(uuid::Uuid::now_v7(), uuid::Uuid::now_v7())
        .ok_or("no subscription")?;
    listener.receiver.try_recv()?;
    let mut heard = || {
        std::iter::from_fn(|| listener.receiver.try_recv().ok())
            .map(|envelope| envelope.event.clone())
            .collect::<Vec<_>>()
    };
    let app = build_router(state);
    let signing = SigningKey::from_bytes(&rand::random());
    let (token, _) = enroll_login(&app, &signing).await;
    let call = |method: &'static str, path: String, body: Option<Value>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        app.clone().oneshot(request.body(body).unwrap())
    };
    let me = json_body(call("GET", "/v1/auth/me".into(), None).await?).await;
    let device: uuid::Uuid = me["device_id"].as_str().ok_or("no device")?.parse()?;
    let base = "/v1/trading/meme/copy/wallets";
    let w = format!("{base}/{WALLET}");

    // Without a `copy` section: listed as off. The kill switch still
    // works; enabling does not.
    let listed = json_body(call("GET", base.into(), None).await?).await;
    assert_eq!(listed["enabled"], false);
    assert_eq!(listed["budget"], Value::Null);
    assert_eq!(listed["insider_gate_evaluated"], false);
    assert_eq!(listed["thresholds"]["min_leader_hold_secs"], 30);
    assert_eq!(listed["wallets"][0]["address"], WALLET);
    assert_eq!(
        call("POST", format!("{w}/disable"), None).await?.status(),
        StatusCode::OK
    );
    assert!(handle.copy.disabled(WALLET));
    assert_eq!(heard(), [Event::MemeCopyWalletChanged {}]);
    assert_eq!(
        call("POST", format!("{w}/enable/challenge"), None)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        call(
            "POST",
            format!("{w}/enable"),
            Some(json!({ "signature": "00".repeat(64) }))
        )
        .await?
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    // Back to not disabled, for the rest of the test.
    assert!(copy_store::set_owner_disabled(&db, WALLET, false, "test").await?);
    handle.copy.clear_disabled(WALLET);

    handle.copy.configure(
        GateRules {
            min_leader_hold: Duration::seconds(90),
            ..GateRules::default()
        },
        Decimal::from(20),
        now,
    );
    let listed = json_body(call("GET", base.into(), None).await?).await;
    assert_eq!(listed["enabled"], true);
    assert_eq!(listed["budget"]["limit"], 12_000);
    assert_eq!(listed["thresholds"]["min_leader_hold_secs"], 90);
    assert_eq!(
        listed["thresholds"]["probation"],
        json!({"min_shadow_signals": 10, "median_return_above_bps": 0, "max_median_lateness_bps": 800})
    );
    assert_eq!(listed["thresholds"]["drop"]["drawdown_usd"], "40");
    let row = &listed["wallets"][0];
    assert_eq!(
        (&row["source"], &row["status"], &row["disabled_by_owner"]),
        (&json!("owner"), &json!("candidate"), &json!(false))
    );

    // The wallet with its 20 newest signals, newest first.
    let detail = json_body(call("GET", w.clone(), None).await?).await;
    let signals = detail["signals"].as_array().ok_or("no signals")?;
    assert_eq!(signals.len(), 20);
    assert_eq!(signals[0]["id"], "s24");
    assert_eq!(signals[0]["outcome"], "shadow");
    assert_eq!(signals[0]["lateness_bps"], 500);
    let all = json_body(
        call(
            "GET",
            "/v1/trading/meme/copy/signals?limit=200".into(),
            None,
        )
        .await?,
    )
    .await;
    assert_eq!(all["signals"].as_array().map(Vec::len), Some(25));
    let some = json_body(call("GET", "/v1/trading/meme/copy/signals".into(), None).await?).await;
    assert_eq!(some["signals"].as_array().map(Vec::len), Some(25));
    for bad in [
        format!("{base}/not-base58-0OIl"),
        format!("{base}/{}", "1".repeat(45)),
        "/v1/trading/meme/copy/signals?limit=0".into(),
        "/v1/trading/meme/copy/signals?limit=201".into(),
        "/v1/trading/meme/copy/signals?limit=x".into(),
    ] {
        assert_eq!(
            call("GET", bad.clone(), None).await?.status(),
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    assert_eq!(
        call("POST", format!("{base}/bad/disable"), None)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call("GET", format!("{base}/{UNKNOWN}"), None)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call("POST", format!("{base}/{UNKNOWN}/disable"), None)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert!(!handle.copy.disabled(UNKNOWN));
    assert!(heard().is_empty());

    // Nothing to enable yet.
    assert_eq!(
        call("POST", format!("{w}/enable/challenge"), None)
            .await?
            .status(),
        StatusCode::CONFLICT
    );
    // Disabling needs only the session, holds in memory at once and as the
    // owner's flag. Owner writes take turns: it waits for one in progress.
    let busy = handle.copy.owner_writes.lock().await;
    let disable = tokio::spawn(call("POST", format!("{w}/disable"), None));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!disable.is_finished());
    assert!(!handle.copy.disabled(WALLET));
    drop(busy);
    assert_eq!(disable.await??.status(), StatusCode::OK);
    assert!(handle.copy.disabled(WALLET));
    let detail = json_body(call("GET", w.clone(), None).await?).await;
    assert_eq!(detail["disabled_by_owner"], true);
    assert_eq!(detail["status"], "candidate");
    assert_eq!(heard(), [Event::MemeCopyWalletChanged {}]);

    // Only a device that can approve may ask for a challenge.
    let set_platform = |platform: &'static str| {
        let db = db.clone();
        async move {
            db.query("UPDATE devices SET platform = $platform WHERE record::id(id) = $id")
                .bind_vars(json!({"platform": platform, "id": device.to_string()}))
                .await?
                .check()
        }
    };
    set_platform("linux").await?;
    assert_eq!(
        call("POST", format!("{w}/enable/challenge"), None)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    set_platform("ios").await?;
    let enable = |signature: String| {
        call(
            "POST",
            format!("{w}/enable"),
            Some(json!({ "signature": signature })),
        )
    };
    let new_challenge = || async {
        let response = call("POST", format!("{w}/enable/challenge"), None)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        json_body(response).await
    };
    let sign = |challenge: &Value, address: &str| {
        let message = jarvis_client_core::meme_copy_wallet_enable_message(
            address,
            &hex::decode(challenge["nonce"].as_str().unwrap()).unwrap(),
            device,
        )
        .unwrap();
        hex::encode(signing.sign(&message).to_bytes())
    };
    // A session alone cannot enable: a challenge and a signature are needed.
    assert_eq!(
        enable("00".repeat(64)).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        call("POST", format!("{w}/enable"), Some(json!({})))
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // A signature for another wallet fails and uses the challenge up.
    let first = new_challenge().await;
    assert_eq!(first["message"], "meme-copy-wallet-enable-v1");
    assert_eq!(
        enable(sign(&first, UNKNOWN)).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        enable(sign(&first, WALLET)).await?.status(),
        StatusCode::CONFLICT
    );
    assert!(handle.copy.disabled(WALLET));
    assert!(heard().is_empty());
    // A good signature clears the owner's flag, once. A followed wallet
    // starts probation over: shadow only, its shadow count reset.
    copy_store::set_status(&db, WALLET, WalletStatus::Followed, None, "score").await?;
    let shadowed = copy_store::WalletStats {
        shadow_signals: 25,
        ..copy_store::WalletStats::default()
    };
    copy_store::upsert_wallet(&db, WALLET, WalletSource::Owner, &shadowed, "score").await?;
    let second = new_challenge().await;
    let good = sign(&second, WALLET);
    assert_eq!(enable(good.clone()).await?.status(), StatusCode::OK);
    assert!(!handle.copy.disabled(WALLET));
    // Shadowed until the follower reads its new status.
    assert!(handle.copy.on_reprobation(WALLET));
    assert_eq!(heard(), [Event::MemeCopyWalletChanged {}]);
    let detail = json_body(call("GET", w.clone(), None).await?).await;
    assert_eq!(
        (
            &detail["disabled_by_owner"],
            &detail["status"],
            &detail["shadow_signals"]
        ),
        (&json!(false), &json!("probation"), &json!(0))
    );
    assert_eq!(enable(good).await?.status(), StatusCode::CONFLICT);

    // A database that refuses the write: the disable still holds in memory.
    db.query("DEFINE FIELD OVERWRITE disabled_by_owner ON memecoin_copy_wallets TYPE bool ASSERT $value = false")
        .await?
        .check()?;
    assert_eq!(
        call("POST", format!("{w}/disable"), None).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(handle.copy.disabled(WALLET));
    assert!(heard().is_empty());

    // Every enable attempt and disable is audited with its device.
    let audited = |event: &'static str| {
        let db = db.clone();
        async move {
            let outcomes: Vec<String> = db
                .query("SELECT VALUE outcome FROM (SELECT outcome, ts FROM security_audit WHERE event = $event ORDER BY ts)")
                .bind_vars(("event", event))
                .await?
                .check()?
                .take_serde(0)?;
            Ok::<_, surrealdb::Error>(outcomes)
        }
    };
    assert_eq!(
        audited("memecoin.copy_wallet.enable").await?,
        [
            "no_challenge",
            "denied",
            "no_challenge",
            "enabled",
            "no_challenge"
        ]
    );
    assert_eq!(
        audited("memecoin.copy_wallet.disable").await?,
        ["disabled", "not_found", "disabled", "disabled_unpersisted"]
    );

    // Writes are limited per device and minute: 15 so far.
    let mut statuses = Vec::new();
    for _ in 0..16 {
        statuses.push(call("POST", format!("{w}/disable"), None).await?.status());
    }
    assert_eq!(statuses.last(), Some(&StatusCode::TOO_MANY_REQUESTS));
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == StatusCode::TOO_MANY_REQUESTS)
            .count(),
        1
    );
    Ok(())
}

const ROADMAP_ROUTES: [(&str, &str); 13] = [
    ("GET", "/v1/roadmaps"),
    ("POST", "/v1/roadmaps"),
    ("GET", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b"),
    ("PATCH", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b?expected_revision=1"),
    ("DELETE", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b?expected_revision=1"),
    ("POST", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/items?expected_revision=1"),
    ("POST", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/items/batch?expected_revision=1"),
    ("PATCH", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/items/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c?expected_revision=1"),
    ("DELETE", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/items/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c?expected_revision=1"),
    ("GET", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/history?limit=5"),
    ("GET", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/proposals"),
    ("POST", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/proposals/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c/accept"),
    ("POST", "/v1/roadmaps/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/proposals/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c/reject"),
];

#[tokio::test]
async fn roadmap_routes_refuse_missing_or_invalid_sessions() {
    // An unconnected database cannot authenticate any token.
    let app = build_router(state(jarvis_store::Database::init(), None).await);
    for (method, path) in ROADMAP_ROUTES {
        for authorization in [None, Some("Bearer not-a-session")] {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::from(r#"{"title":"x"}"#)).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn roadmap_routes_validate_and_guard_revisions() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let state = state(db, None).await;
    let mut listener = state
        .realtime
        .subscribe(uuid::Uuid::now_v7(), uuid::Uuid::now_v7())
        .ok_or("no subscription")?;
    listener.receiver.try_recv()?;
    let app = build_router(state);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |method: &str, path: &str, body: Option<String>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        app.clone().oneshot(
            request
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap(),
        )
    };

    let created = call(
        "POST",
        "/v1/roadmaps",
        Some(json!({"title": "Plan", "phases": ["Now"]}).to_string()),
    )
    .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let created = json_body(created).await;
    let id = created["roadmap"]["id"].as_str().ok_or("id")?.to_owned();
    assert_eq!(created["roadmap"]["revision"], 1);
    let base = format!("/v1/roadmaps/{id}");

    let item = call(
        "POST",
        &format!("{base}/items?expected_revision=1"),
        Some(json!({"title": "A", "phase": "Now", "links": [{"kind": "url", "url": "https://example.com"}]}).to_string()),
    )
    .await?;
    assert_eq!(item.status(), StatusCode::OK);
    let item = json_body(item).await;
    assert_eq!(item["roadmap"]["revision"], 2);
    assert_eq!(item["items"][0]["status"], "planned");
    let item_id = item["item_id"].as_str().ok_or("item_id")?.to_owned();

    let patch = |revision: u64, body: Value| {
        call(
            "PATCH",
            &format!("{base}/items/{item_id}?expected_revision={revision}"),
            Some(body.to_string()),
        )
    };
    assert_eq!(
        patch(1, json!({"status": "ready"})).await?.status(),
        StatusCode::CONFLICT
    );
    for bad in [
        json!({"status": "done"}),
        json!({"auto_status": "live"}),
        json!({"links": [{"kind": "url", "url": "http://example.com"}]}),
        json!({"links": [{"kind": "pr", "repo": "not a repo", "number": 1}]}),
        json!({"phase": "Later"}),
        json!({"title": ""}),
    ] {
        let status = patch(2, bad.clone()).await?.status();
        assert!(status.is_client_error(), "{bad} {status}");
    }
    let missing_revision = call(
        "PATCH",
        &format!("{base}/items/{item_id}"),
        Some(json!({"status": "ready"}).to_string()),
    )
    .await?;
    assert_eq!(missing_revision.status(), StatusCode::BAD_REQUEST);
    let too_large = patch(2, json!({"notes": "n".repeat(70 * 1024)})).await?;
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let moved = patch(2, json!({"status": "in_progress"})).await?;
    assert_eq!(moved.status(), StatusCode::OK);
    assert_eq!(json_body(moved).await["roadmap"]["revision"], 3);

    let history = json_body(call("GET", &format!("{base}/history"), None).await?).await;
    let changes = history["changes"].as_array().ok_or("changes")?;
    assert_eq!(changes.len(), 3);
    assert_eq!(changes[0]["from_status"], "planned");
    assert_eq!(changes[0]["to_status"], "in_progress");
    assert_eq!(changes[0]["author"], "owner");
    for bad in ["limit=0", "limit=101", "limit=x"] {
        let response = call("GET", &format!("{base}/history?{bad}"), None).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    let proposals = json_body(call("GET", &format!("{base}/proposals"), None).await?).await;
    assert_eq!(proposals["proposals"], json!([]));
    let unknown = uuid::Uuid::now_v7();
    for action in ["accept", "reject"] {
        let response = call(
            "POST",
            &format!("{base}/proposals/{unknown}/{action}"),
            None,
        )
        .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{action}");
    }
    assert_eq!(
        call("GET", &format!("/v1/roadmaps/{unknown}"), None)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call("GET", "/v1/roadmaps/not-a-uuid", None).await?.status(),
        StatusCode::BAD_REQUEST
    );

    // DELETE archives: still readable, no longer listed or writable.
    let archived = call("DELETE", &format!("{base}?expected_revision=3"), None).await?;
    assert_eq!(archived.status(), StatusCode::OK);
    assert!(json_body(archived).await["roadmap"]["archived_at"].is_string());
    let listed = json_body(call("GET", "/v1/roadmaps", None).await?).await;
    assert_eq!(listed["roadmaps"], json!([]));
    let listed = json_body(call("GET", "/v1/roadmaps?archived=true", None).await?).await;
    assert_eq!(listed["roadmaps"][0]["id"], id.as_str());
    assert_eq!(
        patch(4, json!({"status": "ready"})).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(call("GET", &base, None).await?.status(), StatusCode::OK);

    // Apps heard each committed write once, with its revision, and none of
    // the refused ones.
    let heard: Vec<_> = std::iter::from_fn(|| listener.receiver.try_recv().ok())
        .map(|envelope| envelope.event.clone())
        .collect();
    let committed: Vec<_> = (1..=4)
        .map(
            |revision| jarvis_client_core::realtime::Event::RoadmapChanged {
                id: id.clone(),
                revision,
            },
        )
        .collect();
    assert_eq!(heard, committed);
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn roadmap_sync_and_link_allowlist_routes() -> Result<(), Box<dyn std::error::Error>> {
    use jarvis_api::roadmaps::github;

    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    // The same database behind a router without GitHub and one with the
    // allowlist `a/b` and a token (no poller is started).
    let open = build_router(state(db.clone(), None).await);
    let (token, _) = enroll_login(&open, &SigningKey::from_bytes(&rand::random())).await;
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join(github::TOKEN_CREDENTIAL),
        "github_pat_0123456789abcdefABCDEF",
    )?;
    let mut allow_state = state(db, None).await;
    allow_state.github = github::configure("a/b", Some(dir.path())).0;
    assert!(allow_state.github.configured());
    let allow = build_router(allow_state);
    let call = |app: &axum::Router, method: &str, path: &str, body: Option<Value>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        app.clone().oneshot(
            request
                .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
                .unwrap(),
        )
    };
    let pr = |repo: &str, number: u64| json!({"kind": "pr", "repo": repo, "number": number});

    let created = call(
        &open,
        "POST",
        "/v1/roadmaps",
        Some(json!({"title": "Plan"})),
    )
    .await?;
    let id = json_body(created).await["roadmap"]["id"]
        .as_str()
        .ok_or("id")?
        .to_owned();
    let base = format!("/v1/roadmaps/{id}");
    // Before the allowlist, any repo may be linked.
    let item = call(
        &open,
        "POST",
        &format!("{base}/items?expected_revision=1"),
        Some(json!({"title": "A", "links": [pr("x/y", 1)]})),
    )
    .await?;
    assert_eq!(item.status(), StatusCode::OK);
    let item_id = json_body(item).await["item_id"]
        .as_str()
        .ok_or("item_id")?
        .to_owned();

    // Sync: 409 without GitHub, 202 once, then 429 within a minute.
    let sync = format!("{base}/sync");
    assert_eq!(
        call(&open, "POST", &sync, None).await?.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(&allow, "POST", &sync, None).await?.status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        call(&allow, "POST", &sync, None).await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // With the allowlist, a new link must name one of its repos, on create
    // and on update; a link already on the item may stay.
    let create = |links: Value| {
        call(
            &allow,
            "POST",
            &format!("{base}/items?expected_revision=2"),
            Some(json!({"title": "B", "links": links})),
        )
    };
    assert_eq!(
        create(json!([pr("x/y", 2)])).await?.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        create(json!([pr("A/B", 2)])).await?.status(),
        StatusCode::OK
    );
    let update = |revision: u64, links: Value| {
        call(
            &allow,
            "PATCH",
            &format!("{base}/items/{item_id}?expected_revision={revision}"),
            Some(json!({ "links": links })),
        )
    };
    assert_eq!(
        update(3, json!([pr("x/y", 1), pr("x/z", 1)]))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let kept = update(3, json!([pr("x/y", 1), pr("a/b", 3)])).await?;
    assert_eq!(kept.status(), StatusCode::OK);
    assert_eq!(json_body(kept).await["roadmap"]["revision"], 4);

    // A batch: the same rules and allowlist, all items in one revision.
    let batch = |revision: u64, body: Value| {
        call(
            &allow,
            "POST",
            &format!("{base}/items/batch?expected_revision={revision}"),
            Some(body),
        )
    };
    for bad in [
        json!({"items": []}),
        json!({"items": [{"title": "C"}], "extra": 1}),
        json!({"items": [{"title": "C"}, {"title": ""}]}),
        json!({"items": [{"title": "C", "links": [pr("x/y", 5)]}]}),
    ] {
        let status = batch(4, bad.clone()).await?.status();
        assert!(status.is_client_error(), "{bad} {status}");
    }
    assert_eq!(
        batch(3, json!({"items": [{"title": "C"}]})).await?.status(),
        StatusCode::CONFLICT
    );
    let added = batch(
        4,
        json!({"items": [{"title": "C", "links": [pr("a/b", 5)]}, {"title": "D"}]}),
    )
    .await?;
    assert_eq!(added.status(), StatusCode::OK);
    let added = json_body(added).await;
    assert_eq!(added["roadmap"]["revision"], 5);
    assert_eq!(added["items"].as_array().map(Vec::len), Some(4));
    assert_eq!(added["item_ids"][0], added["items"][2]["id"]);
    assert_eq!(added["item_ids"][1], added["items"][3]["id"]);

    // A new roadmap's items: the same allowlist, all at revision 1.
    let outside = json!({"title": "Other", "items": [{"title": "A", "links": [pr("x/y", 1)]}]});
    assert_eq!(
        call(&allow, "POST", "/v1/roadmaps", Some(outside))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let made = call(
        &allow,
        "POST",
        "/v1/roadmaps",
        Some(json!({"title": "Other", "phases": ["Now"],
            "items": [{"title": "A", "phase": "Now", "links": [pr("a/b", 1)]}]})),
    )
    .await?;
    assert_eq!(made.status(), StatusCode::OK);
    let made = json_body(made).await;
    assert_eq!(made["roadmap"]["revision"], 1);
    assert_eq!(made["items"][0]["phase"], "Now");
    Ok(())
}

const JOB_ROUTES: [(&str, &str); 7] = [
    ("GET", "/v1/jobs"),
    ("POST", "/v1/jobs"),
    (
        "PATCH",
        "/v1/jobs/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b?expected_revision=1",
    ),
    (
        "DELETE",
        "/v1/jobs/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b?expected_revision=1",
    ),
    ("POST", "/v1/jobs/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/run"),
    (
        "GET",
        "/v1/jobs/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b/runs?limit=5",
    ),
    ("GET", "/v1/jobs/runs/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c"),
];

#[tokio::test]
async fn job_routes_refuse_missing_or_invalid_sessions() {
    // An unconnected database cannot authenticate any token.
    let app = build_router(state(jarvis_store::Database::init(), None).await);
    for (method, path) in JOB_ROUTES {
        for authorization in [None, Some("Bearer not-a-session")] {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = app
                .clone()
                .oneshot(
                    request
                        .body(Body::from(r#"{"kind":"dependency_review"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn job_routes_validate_and_guard_revisions() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let app = build_router(state(db, None).await);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |method: &str, path: &str, body: Option<String>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        app.clone().oneshot(
            request
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap(),
        )
    };

    // The test state has no time zone: jobs are stored but do not run.
    let listed = json_body(call("GET", "/v1/jobs", None).await?).await;
    assert_eq!(listed["status"], "not_configured");
    assert_eq!(listed["time_zone"], "Europe/Amsterdam");
    assert_eq!(listed["jobs"], json!([]));
    for bad in [
        json!({"kind": "research"}),
        json!({"kind": "dependency_review", "prompt": "summarize my mail"}),
        json!({"kind": "dependency_review", "cadence": "daily", "weekday": 1}),
        json!({"kind": "dependency_review", "at_minute": 1440}),
        json!({"kind": "dependency_review", "params": {"roadmap_id": "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b"}}),
    ] {
        let status = call("POST", "/v1/jobs", Some(bad.to_string()))
            .await?
            .status();
        assert!(status.is_client_error(), "{bad} {status}");
    }
    let created = call(
        "POST",
        "/v1/jobs",
        Some(json!({"kind": "dependency_review"}).to_string()),
    )
    .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let created = json_body(created).await;
    assert_eq!(
        (
            &created["cadence"],
            &created["weekday"],
            &created["at_minute"],
            &created["enabled"],
            &created["revision"],
            &created["next_run_at"],
        ),
        (
            &json!("weekly"),
            &json!(1),
            &json!(420),
            &json!(true),
            &json!(1),
            &Value::Null
        )
    );
    let id = created["id"].as_str().ok_or("id")?.to_owned();
    let again = call(
        "POST",
        "/v1/jobs",
        Some(json!({"kind": "dependency_review"}).to_string()),
    )
    .await?;
    assert_eq!(again.status(), StatusCode::CONFLICT);

    let patch = |revision: u64, body: Value| {
        call(
            "PATCH",
            &format!("/v1/jobs/{id}?expected_revision={revision}"),
            Some(body.to_string()),
        )
    };
    let daily = patch(1, json!({"cadence": "daily", "at_minute": 360})).await?;
    assert_eq!(daily.status(), StatusCode::OK);
    let daily = json_body(daily).await;
    assert_eq!(
        (&daily["revision"], &daily["weekday"]),
        (&json!(2), &Value::Null)
    );
    assert_eq!(
        patch(1, json!({"enabled": false})).await?.status(),
        StatusCode::CONFLICT
    );
    for bad in [
        json!({"weekday": 3}),
        json!({"kind": "dependency_review"}),
        json!({"params": {"roadmap_id": "plan"}}),
    ] {
        let status = patch(2, bad.clone()).await?.status();
        assert!(status.is_client_error(), "{bad} {status}");
    }
    let too_large = patch(2, json!({"params": {"roadmap_id": "r".repeat(8 * 1024)}})).await?;
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Running needs the runner; nothing ran.
    let run = call("POST", &format!("/v1/jobs/{id}/run"), None).await?;
    assert_eq!(run.status(), StatusCode::CONFLICT);
    let runs = json_body(call("GET", &format!("/v1/jobs/{id}/runs"), None).await?).await;
    assert_eq!(runs["runs"], json!([]));
    assert_eq!(
        call("GET", &format!("/v1/jobs/{id}/runs?limit=51"), None)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let unknown = uuid::Uuid::now_v7();
    assert_eq!(
        call("GET", &format!("/v1/jobs/{unknown}/runs"), None)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call("GET", &format!("/v1/jobs/runs/{unknown}"), None)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        call(
            "DELETE",
            &format!("/v1/jobs/{id}?expected_revision=1"),
            None
        )
        .await?
        .status(),
        StatusCode::CONFLICT
    );
    let deleted = call(
        "DELETE",
        &format!("/v1/jobs/{id}?expected_revision=2"),
        None,
    )
    .await?;
    assert_eq!(deleted.status(), StatusCode::OK);
    let listed = json_body(call("GET", "/v1/jobs", None).await?).await;
    assert_eq!(listed["jobs"], json!([]));

    // The chat-made kinds: typed params, an instruction that may not carry
    // private details, Core's own fields refused, and no runs yet.
    let params = json!({"title": "AI news", "instruction": "Summarize the AI news"});
    for bad in [
        json!({"kind": "prompt", "params": {"title": "T", "instruction": "What is my portfolio worth?"}}),
        json!({"kind": "prompt", "origin": "jarvis", "params": params}),
        json!({"kind": "prompt", "owner_id": uuid::Uuid::nil(), "params": params}),
        json!({"kind": "prompt", "conversation_id": uuid::Uuid::nil(), "params": params}),
        json!({"kind": "prompt", "expires_at": "2026-12-01T00:00:00Z", "params": params}),
        json!({"kind": "prompt", "cadence": "monthly", "every": 25, "params": params}),
        json!({"kind": "reminder", "params": params}),
    ] {
        let status = call("POST", "/v1/jobs", Some(bad.to_string()))
            .await?
            .status();
        assert!(status.is_client_error(), "{bad} {status}");
    }
    let created = call(
        "POST",
        "/v1/jobs",
        Some(
            json!({
                "kind": "prompt", "cadence": "monthly", "month_day": 31, "every": 6,
                "max_runs": 2, "params": params,
            })
            .to_string(),
        ),
    )
    .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let created = json_body(created).await;
    assert_eq!(
        (
            &created["origin"],
            &created["every"],
            &created["month_day"],
            &created["max_runs"],
            &created["run_count"],
            &created["params"]["notify"],
            &created["conversation_id"],
        ),
        (
            &json!("owner"),
            &json!(6),
            &json!(31),
            &json!(2),
            &json!(0),
            &json!(true),
            &Value::Null
        )
    );
    assert!(created["owner_id"].is_string() && created["start_date"].is_string());
    let id = created["id"].as_str().ok_or("id")?.to_owned();
    let run = call("POST", &format!("/v1/jobs/{id}/run"), None).await?;
    assert_eq!(run.status(), StatusCode::CONFLICT);
    for bad in [
        json!({"params": {"title": "T", "instruction": "Is my salary fair?"}}),
        json!({"origin": "jarvis"}),
        json!({"failure_count": 0}),
    ] {
        let status = call(
            "PATCH",
            &format!("/v1/jobs/{id}?expected_revision=1"),
            Some(bad.to_string()),
        )
        .await?
        .status();
        assert!(status.is_client_error(), "{bad} {status}");
    }
    let deleted = call(
        "DELETE",
        &format!("/v1/jobs/{id}?expected_revision=1"),
        None,
    )
    .await?;
    assert_eq!(deleted.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn job_runs_write_to_their_own_conversation() -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(&env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let mut app_state = state(db.clone(), None).await;
    app_state.jobs = Arc::new(jarvis_api::jobs::JobsHandle::new());
    assert!(app_state.jobs.configured(), "Europe/Amsterdam zone");
    jarvis_api::jobs::start(
        db,
        app_state.jobs.clone(),
        app_state.realtime.clone(),
        jarvis_api::jobs::Work {
            github: Arc::default(),
            token: None,
            brain: Arc::new(jarvis_llm::ClaudeCliProvider::new("unused", "m", "m", "m")),
            app: Some(app_state.clone()),
        },
    );
    let app = build_router(app_state);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |method: &str, path: &str, body: Option<String>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        app.clone().oneshot(
            request
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap(),
        )
    };
    // Run a job now and wait for its run to end.
    let run = |body: Value| async move {
        let created = json_body(call("POST", "/v1/jobs", Some(body.to_string())).await?).await;
        let id = created["id"].as_str().ok_or("id")?.to_owned();
        let queued = call("POST", &format!("/v1/jobs/{id}/run"), None).await?;
        assert_eq!(queued.status(), StatusCode::ACCEPTED);
        for _ in 0..100 {
            let runs = json_body(call("GET", &format!("/v1/jobs/{id}/runs"), None).await?).await;
            if runs["runs"][0]["status"]
                .as_str()
                .is_some_and(|s| s != "running")
            {
                let job = json_body(call("GET", "/v1/jobs", None).await?).await["jobs"]
                    .as_array()
                    .and_then(|jobs| jobs.iter().find(|job| job["id"] == id.as_str()).cloned())
                    .ok_or("job")?;
                return Ok::<_, Box<dyn std::error::Error>>((job, runs["runs"][0].clone()));
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Err("the run did not end".into())
    };

    // A reminder posts its fixed text to a conversation of its own.
    let (reminder, ran) = run(json!({
        "kind": "reminder", "params": {"title": "Call the bank", "text": "Ask about the card."}
    }))
    .await?;
    assert_eq!(
        (&ran["status"], &ran["summary"], &ran["summary_source"]),
        (
            &json!("ok"),
            &json!("Ask about the card."),
            &json!("deterministic")
        )
    );
    let conversation = reminder["conversation_id"].as_str().ok_or("conversation")?;
    let posted =
        json_body(call("GET", &format!("/v1/conversations/{conversation}"), None).await?).await;
    assert_eq!(posted["title"], "Call the bank");
    assert_eq!(posted["messages"][0]["content"], "Ask about the card.");
    assert_eq!(posted["messages"][0]["role"], "assistant");
    assert_eq!(posted["messages"][0]["model"], "job");

    // Without Research a prompt fails as not configured and says so in its
    // conversation; that is not the job's own fault, so no pause streak.
    let (prompt, ran) = run(json!({
        "kind": "prompt", "params": {"title": "AI news", "instruction": "Summarize the AI news"}
    }))
    .await?;
    assert_eq!(
        (&ran["status"], &ran["error_code"]),
        (&json!("failed"), &json!("not_configured"))
    );
    assert_eq!(
        (&prompt["failure_count"], &prompt["enabled"]),
        (&json!(0), &json!(true))
    );
    let conversation = prompt["conversation_id"].as_str().ok_or("conversation")?;
    let notice =
        json_body(call("GET", &format!("/v1/conversations/{conversation}"), None).await?).await;
    assert!(notice["messages"][0]["content"]
        .as_str()
        .is_some_and(|text| text.contains("Research is off")));

    // A disk check reads the disks and ends, posting only above its
    // threshold.
    let (_, ran) = run(json!({"kind": "disk_check", "params": {"threshold_percent": 99}})).await?;
    assert_eq!(ran["status"], "ok");
    Ok(())
}

const CRYPTO_ROUTES: [(&str, &str); 5] = [
    ("GET", "/v1/trading/total"),
    ("GET", "/v1/trading/crypto"),
    ("POST", "/v1/trading/crypto/wallets"),
    ("POST", "/v1/trading/crypto/refresh"),
    (
        "DELETE",
        "/v1/trading/crypto/wallets/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
    ),
];

#[tokio::test]
async fn crypto_wallet_routes_refuse_missing_or_invalid_sessions() {
    let app = build_router(state(jarvis_store::Database::init(), None).await);
    for (method, path) in CRYPTO_ROUTES {
        for authorization in [None, Some("Bearer not-a-session")] {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let body =
                r#"{"kind":"bitcoin","address":"bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4"}"#;
            let response = app
                .clone()
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn crypto_wallet_routes_validate_cap_and_refuse_key_material(
) -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let app = build_router(state(db.clone(), None).await);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |method: &str, path: &str, body: Option<String>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        app.clone().oneshot(
            request
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap(),
        )
    };
    let add = |body: Value| call("POST", "/v1/trading/crypto/wallets", Some(body.to_string()));
    let text = |response: axum::response::Response| async move {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    };

    let empty = json_body(call("GET", "/v1/trading/crypto", None).await?).await;
    assert_eq!(
        (&empty["source"], &empty["total_eur"], &empty["wallets"]),
        (&json!("crypto"), &json!("0"), &json!([]))
    );

    // An EIP-55 address, stored lower case and shown checksummed.
    let checksummed = "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed";
    let created = add(json!({"kind": "evm", "address": checksummed, "chains": ["base", "ethereum"], "label": "Cold"})).await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = json_body(created).await;
    assert_eq!(
        (
            &created["address"],
            &created["chains"],
            &created["status"],
            &created["label"]
        ),
        (
            &json!(checksummed),
            &json!(["ethereum", "base"]),
            &json!("pending"),
            &json!("Cold")
        )
    );
    let id = created["id"].as_str().ok_or("id")?.to_owned();
    let again = add(
        json!({"kind": "evm", "address": checksummed.to_ascii_lowercase(), "chains": ["polygon"]}),
    )
    .await?;
    assert_eq!(again.status(), StatusCode::CONFLICT);

    for bad in [
        json!({"kind": "evm", "address": checksummed, "chains": ["ethereum"], "note": "x"}),
        json!({"kind": "cardano", "address": checksummed}),
        json!({"kind": "evm", "address": checksummed}),
        json!({"kind": "evm", "address": "0x5AAeb6053F3E94C9b9A09f33669435E7Ef1BeAed", "chains": ["base"]}),
        json!({"kind": "bitcoin", "address": "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4", "chains": ["bitcoin"]}),
        json!({"kind": "bitcoin", "address": "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx"}),
        json!({"kind": "bitcoin", "address": "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4", "label": "l".repeat(41)}),
    ] {
        let status = add(bad.clone()).await?.status();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let too_large = add(json!({"kind": "bitcoin", "address": "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4", "label": "l".repeat(8 * 1024)})).await?;
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Key material is refused first with one fixed text, never echoed or
    // stored, also where the body is invalid for another reason.
    let phrase =
        "abandon ability able about above absent absorb abstract absurd abuse access accident";
    let hex = "4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318";
    for body in [
        json!({"kind": "bitcoin", "address": phrase}),
        json!({"kind": "evm", "address": format!("0x{hex}"), "chains": ["ethereum"]}),
        json!({"kind": "evm", "address": checksummed, "chains": ["base"], "label": phrase}),
        json!({"kind": "solana", "address": checksummed, "seed": hex}),
        json!({"kind": phrase, "address": checksummed}),
    ] {
        let response = add(body.clone()).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        let message = text(response).await;
        assert!(
            !message.contains("abandon") && !message.contains(&hex[..16]),
            "{message}"
        );
        assert!(
            message.contains("private key or recovery phrase"),
            "{message}"
        );
    }
    let listed = json_body(call("GET", "/v1/trading/crypto", None).await?).await;
    assert_eq!(listed["wallets"].as_array().map(Vec::len), Some(1));

    // Twenty wallets at most.
    for n in 1..20 {
        let filled =
            add(json!({"kind": "evm", "address": format!("0x{n:040x}"), "chains": ["ethereum"]}))
                .await?;
        assert_eq!(filled.status(), StatusCode::CREATED);
    }
    let full =
        add(json!({"kind": "evm", "address": format!("0x{:040x}", 99), "chains": ["ethereum"]}))
            .await?;
    assert_eq!(full.status(), StatusCode::CONFLICT);
    assert!(text(full).await.contains("wallet limit reached"));

    // Removing a wallet removes its balances; the audit names id and kind only.
    db.query(format!("CREATE crypto_balances SET id = '{id}:base:eth', wallet_id = '{id}', chain = 'base', asset = 'eth', amount = '0.5', as_of = time::now();"))
        .await?
        .check()?;
    let path = format!("/v1/trading/crypto/wallets/{id}");
    assert_eq!(call("DELETE", &path, None).await?.status(), StatusCode::OK);
    assert_eq!(
        call("DELETE", &path, None).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call("DELETE", "/v1/trading/crypto/wallets/not-a-wallet", None)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut stored = db
        .query("SELECT VALUE wallet_id FROM crypto_balances; SELECT VALUE detail FROM security_audit WHERE event = 'crypto.wallet_removed'; SELECT VALUE detail FROM security_audit WHERE string::starts_with(event, 'crypto.');")
        .await?
        .check()?;
    let balances: Vec<String> = stored.take_serde(0)?;
    assert!(balances.is_empty());
    let removed: Vec<String> = stored.take_serde(1)?;
    assert_eq!(removed, [format!("{id} evm")]);
    let details: Vec<String> = stored.take_serde(2)?;
    assert_eq!(details.len(), 21);
    assert!(details
        .iter()
        .all(|detail| !detail.to_ascii_lowercase().contains("0x")));
    let listed = json_body(call("GET", "/v1/trading/crypto", None).await?).await;
    assert_eq!(listed["wallets"].as_array().map(Vec::len), Some(19));
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn crypto_refresh_values_cooldown_and_off_switch() -> Result<(), Box<dyn std::error::Error>> {
    use jarvis_api::crypto::{store, CryptoHandle};
    use jarvis_market_data::balances::{Balance, Price};

    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let mut only_bitcoin = state(db.clone(), None).await;
    only_bitcoin.crypto = Arc::new(CryptoHandle::new(vec![Chain::Bitcoin]));
    let app = build_router(only_bitcoin.clone());
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |app: &axum::Router, method: &str, path: &str, body: Option<String>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        app.clone().oneshot(
            request
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap(),
        )
    };

    // A chain without a configured source cannot be chosen.
    let solana =
        json!({"kind": "solana", "address": "So11111111111111111111111111111111111111112"});
    let refused = call(
        &app,
        "POST",
        "/v1/trading/crypto/wallets",
        Some(solana.to_string()),
    )
    .await?;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let bitcoin = json!({"kind": "bitcoin", "address": "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4", "label": "Cold"});
    let created = call(
        &app,
        "POST",
        "/v1/trading/crypto/wallets",
        Some(bitcoin.to_string()),
    )
    .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let id = json_body(created).await["id"]
        .as_str()
        .ok_or("id")?
        .to_owned();

    // Adding the wallet asked for a refresh: the cooldown runs.
    let busy = call(&app, "POST", "/v1/trading/crypto/refresh", None).await?;
    assert_eq!(busy.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait = json_body(busy).await["retry_after_secs"]
        .as_u64()
        .ok_or("retry_after_secs")?;
    assert!((1..=60).contains(&wait), "{wait}");

    // A good refresh and a fresh price give the wallet its value.
    let now = time::OffsetDateTime::now_utc();
    store::write_prices(
        &db,
        &[Price {
            asset: "btc",
            eur: "50000".parse()?,
            as_of: now,
        }],
    )
    .await?;
    let half = Balance {
        chain: Chain::Bitcoin,
        asset: "btc",
        amount: "0.5".parse()?,
    };
    let good = store::Refresh {
        chains: &[Chain::Bitcoin],
        balances: std::slice::from_ref(&half),
        other_tokens: None,
        error: None,
    };
    store::write_refresh(&db, &id, &good).await?;
    let listed = json_body(call(&app, "GET", "/v1/trading/crypto", None).await?).await;
    assert_eq!(listed["total_eur"], "25000");
    assert_eq!(listed["chains_available"], json!(["bitcoin"]));
    let wallet = &listed["wallets"][0];
    assert_eq!(
        (
            &wallet["status"],
            &wallet["value_eur"],
            &wallet["balances"][0]["amount"]
        ),
        (&json!("ok"), &json!("25000"), &json!("0.5"))
    );

    // A failed refresh keeps the last good balances and shows the code.
    let failed = store::Refresh {
        chains: &[],
        balances: &[],
        other_tokens: None,
        error: Some("rate_limited"),
    };
    store::write_refresh(&db, &id, &failed).await?;
    let listed = json_body(call(&app, "GET", "/v1/trading/crypto", None).await?).await;
    assert_eq!(listed["total_eur"], "25000");
    assert_eq!(
        (
            &listed["wallets"][0]["status"],
            &listed["wallets"][0]["error"]
        ),
        (&json!("error"), &json!("rate_limited"))
    );
    // A removed wallet's refresh is not stored.
    let path = format!("/v1/trading/crypto/wallets/{id}");
    assert_eq!(
        call(&app, "DELETE", &path, None).await?.status(),
        StatusCode::OK
    );
    assert!(matches!(
        store::write_refresh(&db, &id, &good).await,
        Err(store::CryptoStoreError::NotFound)
    ));

    // Off: every crypto route answers 503 with one fixed text.
    let mut off = only_bitcoin;
    off.crypto = Default::default();
    let off = build_router(off);
    for (method, path, body) in [
        ("GET", "/v1/trading/crypto", None),
        (
            "POST",
            "/v1/trading/crypto/wallets",
            Some(bitcoin.to_string()),
        ),
        ("DELETE", path.as_str(), None),
        ("POST", "/v1/trading/crypto/refresh", None),
    ] {
        let response = call(&off, method, path, body).await?;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {path}"
        );
        assert_eq!(
            json_body(response).await["error"],
            "crypto wallets are not enabled"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn crypto_answers_audit_rows_and_events_are_exact() -> Result<(), Box<dyn std::error::Error>>
{
    use jarvis_api::crypto::{store, CryptoHandle};
    use jarvis_client_core::realtime::Event;
    use jarvis_market_data::{balances::Price, wallet::AddressError};

    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let mut state = state(db.clone(), None).await;
    state.crypto = Arc::new(CryptoHandle::new(vec![Chain::Bitcoin, Chain::Ethereum]));
    let hub = state.realtime.clone();
    let app = build_router(state);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |method: &'static str, path: String, body: Option<String>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let request = request
            .body(body.map_or_else(Body::empty, Body::from))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            (response.status().as_u16(), json_body(response).await)
        }
    };
    let wallets = || "/v1/trading/crypto/wallets".to_owned();
    let refresh = || "/v1/trading/crypto/refresh".to_owned();
    let error = |text: &str| json!({ "error": text });

    assert_eq!(
        call("POST", refresh(), None).await,
        (202, json!({ "queued": true }))
    );
    let (status, busy) = call("POST", refresh(), None).await;
    assert_eq!(
        (status, &busy["error"]),
        (
            429,
            &json!("a refresh was asked for less than a minute ago")
        )
    );

    let evm = "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed";
    let bitcoin = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
    let solana = "So11111111111111111111111111111111111111112";
    let key = "4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318";
    let key_material = AddressError::KeyMaterial.to_string();
    for (body, text) in [
        ("{".to_owned(), "invalid request body"),
        (json!({"kind": "evm"}).to_string(), "invalid request body"),
        (
            json!({"kind": "solana", "address": solana}).to_string(),
            "a chosen chain is not available on this Core",
        ),
        (
            json!({"kind": "evm", "address": evm, "chains": []}).to_string(),
            "choose one or more EVM chains, each once",
        ),
        (
            json!({"kind": "bitcoin", "address": bitcoin, "chains": ["bitcoin"]}).to_string(),
            "chains are chosen only for EVM wallets",
        ),
        (
            json!({"kind": "bitcoin", "address": bitcoin, "label": " "}).to_string(),
            "label must be 1 to 40 visible characters",
        ),
        // Key material is reported before the unknown field and the chain.
        (
            json!({"kind": "solana", "address": solana, "seed": key}).to_string(),
            key_material.as_str(),
        ),
    ] {
        assert_eq!(
            call("POST", wallets(), Some(body.clone())).await,
            (400, error(text)),
            "{body}"
        );
    }
    // No content type.
    assert_eq!(
        call("POST", wallets(), None).await,
        (400, error("invalid request body"))
    );
    assert_eq!(
        call("POST", wallets(), Some(" ".repeat(4 * 1024 + 1))).await,
        (413, error("request body too large"))
    );

    // Adding and removing each leave one audit row and one event.
    let mut events = hub
        .subscribe(uuid::Uuid::now_v7(), uuid::Uuid::now_v7())
        .ok_or("no subscription")?;
    events.receiver.try_recv()?;
    let add = json!({"kind": "evm", "address": evm, "chains": ["ethereum"]}).to_string();
    let (status, created) = call("POST", wallets(), Some(add.clone())).await;
    let id = created["id"].as_str().ok_or("id")?.to_owned();
    assert_eq!(
        (status, &created),
        (
            201,
            &json!({
                "id": id,
                "kind": "evm",
                "chains": ["ethereum"],
                "address": evm,
                "status": "pending",
                "value_eur": "0",
                "balances": [],
            })
        )
    );
    assert!(matches!(
        events.receiver.try_recv()?.event,
        Event::CryptoUpdated { .. }
    ));
    assert_eq!(
        call("POST", wallets(), Some(add)).await,
        (409, error("this wallet was already added"))
    );
    assert!(events.receiver.try_recv().is_err());

    // More than twenty digits before the decimal point.
    store::write_prices(
        &db,
        &[Price {
            asset: "eth",
            eur: "2".parse()?,
            as_of: time::OffsetDateTime::now_utc(),
        }],
    )
    .await?;
    db.query(format!("CREATE crypto_balances SET id = '{id}:ethereum:eth', wallet_id = '{id}', chain = 'ethereum', asset = 'eth', amount = '99999999999999999999', as_of = time::now();"))
        .await?
        .check()?;
    for path in ["/v1/trading/crypto", "/v1/trading/total"] {
        assert_eq!(
            call("GET", path.to_owned(), None).await,
            (500, error("crypto value out of range")),
            "{path}"
        );
    }

    let path = format!("{}/{id}", wallets());
    assert_eq!(
        call("DELETE", path.clone(), None).await,
        (200, json!({ "deleted": true }))
    );
    assert!(matches!(
        events.receiver.try_recv()?.event,
        Event::CryptoUpdated { .. }
    ));
    assert_eq!(call("DELETE", path, None).await, (404, error("not found")));
    assert_eq!(
        call("DELETE", format!("{}/not-a-wallet", wallets()), None).await,
        (400, error("invalid wallet id"))
    );
    assert!(events.receiver.try_recv().is_err());
    let audited: Vec<Value> = db
        .query("SELECT ts, event, outcome, detail FROM security_audit WHERE string::starts_with(event, 'crypto.') ORDER BY ts")
        .await?
        .check()?
        .take_serde(0)?;
    let audited: Vec<_> = audited
        .iter()
        .map(|row| (&row["event"], &row["outcome"], &row["detail"]))
        .collect();
    let (ok, detail) = (json!("ok"), json!(format!("{id} evm")));
    assert_eq!(
        audited,
        [
            (&json!("crypto.wallet_added"), &ok, &detail),
            (&json!("crypto.wallet_removed"), &ok, &detail),
        ]
    );

    // A failing database: a fixed text for the wallets, a partial total.
    db.query("REMOVE TABLE crypto_wallets;").await?.check()?;
    assert_eq!(
        call("GET", "/v1/trading/crypto".to_owned(), None).await,
        (500, error("internal error"))
    );
    let (status, total) = call("GET", "/v1/trading/total".to_owned(), None).await;
    assert_eq!(
        (status, &total["total"], &total["parts"], &total["partial"]),
        (200, &json!("0"), &json!([]), &json!(true))
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn portfolio_total_and_privacy_gate_cover_crypto_wallets(
) -> Result<(), Box<dyn std::error::Error>> {
    use jarvis_api::crypto::store;
    use jarvis_market_data::balances::{Balance, Price};

    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let on = state(db.clone(), None).await;
    let mut off = on.clone();
    off.crypto = Default::default();
    let app = build_router(on);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |app: &axum::Router, method: &str, path: &str, body: Option<String>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        app.clone().oneshot(
            request
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap(),
        )
    };
    let prompt = |instruction: &str| {
        json!({"kind": "prompt", "params": {"title": "Coins", "instruction": instruction}})
            .to_string()
    };

    // Neither IBKR nor wallets: a whole, empty total.
    let empty = json_body(call(&app, "GET", "/v1/trading/total", None).await?).await;
    assert_eq!(
        (
            &empty["source"],
            &empty["total"],
            &empty["parts"],
            &empty["partial"]
        ),
        (&json!("Jarvis"), &json!("0"), &json!([]), &json!(false))
    );

    // A pending wallet has no value yet: partial. Its chain's coin is held
    // already.
    let address = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
    let created = call(
        &app,
        "POST",
        "/v1/trading/crypto/wallets",
        Some(json!({"kind": "bitcoin", "address": address}).to_string()),
    )
    .await?;
    assert_eq!(created.status(), StatusCode::CREATED);
    let id = json_body(created).await["id"]
        .as_str()
        .ok_or("id")?
        .to_owned();
    let pending = json_body(call(&app, "GET", "/v1/trading/total", None).await?).await;
    assert_eq!(
        (&pending["total"], &pending["partial"]),
        (&json!("0"), &json!(true))
    );
    let refused = call(
        &app,
        "POST",
        "/v1/jobs",
        Some(prompt("Will Bitcoin rise this year?")),
    )
    .await?;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);

    // Refreshed: the wallet's value is the crypto part.
    store::write_prices(
        &db,
        &[Price {
            asset: "btc",
            eur: "50000".parse()?,
            as_of: time::OffsetDateTime::now_utc(),
        }],
    )
    .await?;
    let half = Balance {
        chain: Chain::Bitcoin,
        asset: "btc",
        amount: "0.5".parse()?,
    };
    store::write_refresh(
        &db,
        &id,
        &store::Refresh {
            chains: &[Chain::Bitcoin],
            balances: std::slice::from_ref(&half),
            other_tokens: None,
            error: None,
        },
    )
    .await?;
    let total = json_body(call(&app, "GET", "/v1/trading/total", None).await?).await;
    assert_eq!(
        (
            &total["total"],
            &total["partial"],
            &total["parts"][0]["source"],
            &total["parts"][0]["value"]
        ),
        (
            &json!("25000"),
            &json!(false),
            &json!("crypto"),
            &json!("25000")
        )
    );

    // Off: no crypto part, but the stored wallet's coin still counts as
    // held (its address is key-like anyway), while other coins pass.
    let off = build_router(off);
    let total = json_body(call(&off, "GET", "/v1/trading/total", None).await?).await;
    assert_eq!(
        (&total["total"], &total["partial"]),
        (&json!("0"), &json!(false))
    );
    for held in [
        "Will bitcoin rise this year?",
        &format!("Who sent to {address}"),
    ] {
        let status = call(&off, "POST", "/v1/jobs", Some(prompt(held)))
            .await?
            .status();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{held}");
    }
    let fine = call(
        &off,
        "POST",
        "/v1/jobs",
        Some(prompt("Will Cardano rise this year?")),
    )
    .await?;
    assert_eq!(fine.status(), StatusCode::OK);
    Ok(())
}

const MEMORY_ROUTES: [(&str, &str); 3] = [
    ("GET", "/v1/memories"),
    (
        "PATCH",
        "/v1/memories/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b?expected_revision=1",
    ),
    (
        "DELETE",
        "/v1/memories/0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
    ),
];

#[tokio::test]
async fn memory_routes_refuse_missing_or_invalid_sessions() {
    let app = build_router(state(jarvis_store::Database::init(), None).await);
    for (method, path) in MEMORY_ROUTES {
        for authorization in [None, Some("Bearer not-a-session")] {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = app
                .clone()
                .oneshot(
                    request
                        .body(Body::from(r#"{"text":"Likes tea","sensitivity":1}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn memory_routes_page_edit_and_delete_the_owners_facts(
) -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = env::var("JARVIS_SURREAL_TEST_ENDPOINT")?;
    let user = env::var("JARVIS_SURREAL_TEST_USER")?;
    let pass = env::var("JARVIS_SURREAL_TEST_PASS")?;
    let db = Surreal::new::<Ws>(&endpoint).await?;
    db.signin(Root {
        username: user.clone(),
        password: pass.clone(),
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let state = state(db.clone(), None).await;
    let hub = state.realtime.clone();
    let mut off = state.clone();
    off.memory_enabled = false;
    let app = build_router(state);
    let off = build_router(off);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    let call = |app: &axum::Router, method: &str, path: &str, body: Option<String>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        app.clone().oneshot(
            request
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap(),
        )
    };
    let text = |response: axum::response::Response| async move {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    };

    // Off by default: every route answers 503 behind the session check.
    for (method, path) in MEMORY_ROUTES {
        let body = Some(json!({"text": "Likes tea", "sensitivity": 1}).to_string());
        let response = call(&off, method, path, body).await?;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {path}"
        );
        assert!(text(response).await.contains("memory is not enabled"));
    }

    let me = json_body(call(&app, "GET", "/v1/auth/me", None).await?).await;
    let owner: uuid::Uuid = me["user_id"].as_str().ok_or("user_id")?.parse()?;
    let mut listener = hub
        .subscribe(owner, uuid::Uuid::now_v7())
        .ok_or("no subscription")?;
    listener.receiver.try_recv()?;

    let empty = json_body(call(&app, "GET", "/v1/memories", None).await?).await;
    assert_eq!(empty, json!({"memories": []}));

    // Three facts of the owner, two changed at the same instant, and one of
    // another owner.
    let (old, mid, new, theirs) = (
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
        uuid::Uuid::now_v7().to_string(),
    );
    let owner = owner.hyphenated().to_string();
    let seed = [
        (
            &old,
            owner.as_str(),
            "Likes tea",
            3,
            "2026-11-01T10:00:00.5Z",
        ),
        (
            &mid,
            owner.as_str(),
            "Lives in Utrecht",
            5,
            "2026-11-02T10:00:00.123456789Z",
        ),
        (
            &new,
            owner.as_str(),
            "Has a heart condition",
            10,
            "2026-11-02T10:00:00.123456789Z",
        ),
        (
            &theirs,
            "someone-else",
            "Likes coffee",
            1,
            "2026-11-03T10:00:00Z",
        ),
    ];
    for (id, user, fact, sensitivity, at) in seed {
        db.query(
            "CREATE memories SET id = $id, user_id = $user, text = $text, \
             key = string::lowercase($text), sensitivity = $sensitivity, \
             created_by = 'jarvis', revision = 1, created_at = <datetime>$at, \
             updated_at = <datetime>$at RETURN NONE",
        )
        .bind_vars(
            json!({"id": id, "user": user, "text": fact, "sensitivity": sensitivity, "at": at}),
        )
        .await?
        .check()?;
    }

    // Newest first, page by page; the strict fact is shown in full.
    let mut seen = Vec::new();
    let mut path = "/v1/memories?limit=1".to_owned();
    loop {
        let page = json_body(call(&app, "GET", &path, None).await?).await;
        let facts = page["memories"].as_array().ok_or("memories")?;
        assert_eq!(facts.len(), 1);
        seen.push(facts[0].clone());
        let Some(cursor) = page["next_before"].as_str() else {
            break;
        };
        assert!(cursor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~:-".contains(&b)));
        path = format!("/v1/memories?limit=1&before={cursor}");
    }
    let ids: Vec<_> = seen.iter().map(|fact| fact["id"].clone()).collect();
    assert_eq!(ids, [json!(new), json!(mid), json!(old)]);
    assert_eq!(
        seen[0],
        json!({
            "id": new,
            "text": "Has a heart condition",
            "sensitivity": 10,
            "created_by": "jarvis",
            "source_conversation_id": null,
            "revision": 1,
            "created_at": "2026-11-02T10:00:00.123456789Z",
            "updated_at": "2026-11-02T10:00:00.123456789Z",
        })
    );
    let all = json_body(call(&app, "GET", "/v1/memories?limit=100", None).await?).await;
    assert_eq!(all["memories"].as_array().map(Vec::len), Some(3));
    assert!(all.get("next_before").is_none());
    let hex_id = |id: &str| id.bytes().map(|b| format!("{b:02x}")).collect::<String>();
    for bad in [
        "limit=0".to_owned(),
        "limit=101".to_owned(),
        "limit=x".to_owned(),
        "before=".to_owned(),
        "before=abc".to_owned(),
        format!("before=1.{}", hex_id("not-a-uuid")),
        format!("before=1.{}", "61".repeat(64)),
    ] {
        let response = call(&app, "GET", &format!("/v1/memories?{bad}"), None).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }

    // Edit: the owner may lower a score, naming the revision it builds on.
    let edit = |id: &str, revision: &str, body: Value| {
        call(
            &app,
            "PATCH",
            &format!("/v1/memories/{id}{revision}"),
            Some(body.to_string()),
        )
    };
    let lowered = edit(
        &new,
        "?expected_revision=1",
        json!({"text": "Has a mild heart condition", "sensitivity": 2}),
    )
    .await?;
    assert_eq!(lowered.status(), StatusCode::OK);
    let lowered = json_body(lowered).await;
    assert_eq!(
        (
            &lowered["text"],
            &lowered["sensitivity"],
            &lowered["revision"]
        ),
        (&json!("Has a mild heart condition"), &json!(2), &json!(2))
    );
    let stale = edit(
        &new,
        "?expected_revision=1",
        json!({"text": "Likes jazz", "sensitivity": 2}),
    )
    .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    let duplicate = edit(
        &new,
        "?expected_revision=2",
        json!({"text": "likes tea.", "sensitivity": 2}),
    )
    .await?;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    for (revision, body) in [
        ("", json!({"text": "Likes jazz", "sensitivity": 2})),
        (
            "?expected_revision=x",
            json!({"text": "Likes jazz", "sensitivity": 2}),
        ),
        (
            "?expected_revision=0",
            json!({"text": "Likes jazz", "sensitivity": 2}),
        ),
        (
            "?expected_revision=9223372036854775808",
            json!({"text": "Likes jazz", "sensitivity": 2}),
        ),
        ("?expected_revision=2", json!({"text": "Likes jazz"})),
        (
            "?expected_revision=2",
            json!({"text": "Likes jazz", "sensitivity": 0}),
        ),
        (
            "?expected_revision=2",
            json!({"text": "Likes jazz", "sensitivity": 11}),
        ),
        (
            "?expected_revision=2",
            json!({"text": "Likes jazz", "sensitivity": "5"}),
        ),
        (
            "?expected_revision=2",
            json!({"text": "Likes jazz", "sensitivity": 2.5}),
        ),
        (
            "?expected_revision=2",
            json!({"text": "Likes jazz", "sensitivity": 2, "created_by": "owner"}),
        ),
        (
            "?expected_revision=2",
            json!({"text": "", "sensitivity": 2}),
        ),
        (
            "?expected_revision=2",
            json!({"text": "Reads https://example.com", "sensitivity": 2}),
        ),
        (
            "?expected_revision=2",
            json!({"text": "x".repeat(301), "sensitivity": 2}),
        ),
    ] {
        let response = edit(&new, revision, body.clone()).await?;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{revision} {body}"
        );
    }
    let credential = edit(
        &new,
        "?expected_revision=2",
        json!({"text": "Alarm code is 4821", "sensitivity": 10}),
    )
    .await?;
    assert_eq!(credential.status(), StatusCode::BAD_REQUEST);
    assert!(!text(credential).await.contains("4821"));
    let too_large = edit(
        &new,
        "?expected_revision=2",
        json!({"text": "x".repeat(8 * 1024), "sensitivity": 2}),
    )
    .await?;
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = json!({"text": "Likes jazz", "sensitivity": 2});
    assert_eq!(
        edit(&theirs, "?expected_revision=1", body.clone())
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        edit("not-a-fact", "?expected_revision=1", body)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );

    // A write the database refuses for an unknown reason is audited as an
    // error and still tells the apps to reload.
    db.query(
        "DEFINE FIELD OVERWRITE text ON memories TYPE string \
         ASSERT string::len($value) >= 1 AND string::len($value) <= 300 \
         AND $value != 'Plays the oboe'",
    )
    .await?
    .check()?;
    let failed = edit(
        &mid,
        "?expected_revision=1",
        json!({"text": "Plays the oboe", "sensitivity": 5}),
    )
    .await?;
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!text(failed).await.contains("oboe"));

    // Delete: once, and only the owner's own facts.
    let path = format!("/v1/memories/{new}");
    assert_eq!(
        call(&app, "DELETE", &path, None).await?.status(),
        StatusCode::OK
    );
    assert_eq!(
        call(&app, "DELETE", &path, None).await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&app, "DELETE", &format!("/v1/memories/{theirs}"), None)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&app, "DELETE", "/v1/memories/not-a-fact", None)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let listed = json_body(call(&app, "GET", "/v1/memories", None).await?).await;
    let ids: Vec<_> = listed["memories"]
        .as_array()
        .ok_or("memories")?
        .iter()
        .map(|fact| fact["id"].clone())
        .collect();
    assert_eq!(ids, [json!(mid), json!(old)]);
    let mut stored = db
        .query(
            "SELECT VALUE record::id(id) FROM memories WHERE user_id = 'someone-else'; \
             SELECT VALUE string::concat(event, ' ', outcome, ' ', detail) FROM \
             (SELECT event, outcome, detail, ts FROM security_audit \
             WHERE string::starts_with(event, 'memory.') AND event != 'memory.refused' \
             ORDER BY ts); \
             SELECT VALUE outcome FROM (SELECT outcome, ts FROM security_audit \
             WHERE event = 'memory.refused' AND detail = NONE ORDER BY ts); \
             SELECT VALUE record::id(id) FROM security_audit \
             WHERE event = 'memory.refused' AND detail != NONE;",
        )
        .await?
        .check()?;
    let kept: Vec<String> = stored.take_serde(0)?;
    assert_eq!(kept, [theirs]);
    let audited: Vec<String> = stored.take_serde(1)?;
    assert_eq!(
        audited,
        [
            format!("memory.updated ok {new}"),
            format!("memory.updated error {mid}"),
            format!("memory.deleted ok {new}"),
        ]
    );
    // Each refused write is audited by its kind only, with no id or text.
    let refused: Vec<String> = stored.take_serde(2)?;
    assert_eq!(
        refused,
        [
            "conflict",
            "duplicate",
            "invalid",
            "invalid",
            "invalid",
            "credential",
            "not_found",
            "not_found",
            "not_found",
        ]
    );
    let with_detail: Vec<String> = stored.take_serde(3)?;
    assert!(with_detail.is_empty());

    // The owner's apps heard each committed change once, by id and revision.
    let heard: Vec<_> = std::iter::from_fn(|| listener.receiver.try_recv().ok())
        .map(|envelope| envelope.event.clone())
        .collect();
    use jarvis_client_core::realtime::Event;
    assert_eq!(
        heard,
        [
            Event::MemoryChanged {
                id: new.clone(),
                revision: Some(2),
            },
            Event::MemoryChanged {
                id: mid,
                revision: None,
            },
            Event::MemoryChanged {
                id: new,
                revision: None,
            },
        ]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn signed_budget_change_never_leaves_more_than_the_signed_budget_live(
) -> Result<(), Box<dyn std::error::Error>> {
    use jarvis_client_core::model_control::{MonthlyBudget, MonthlyBudgetApproval};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::Ordering;

    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("jarvis_api_{}", uuid::Uuid::now_v7().simple()),
        "core",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let dir = tempfile::tempdir()?;
    let budget_file = dir.path().join("budget.json");
    let mut state = state(db, None).await;
    // Nothing listens here, and a non-root peer is refused anyway: every
    // forwarded change is unconfirmed, like a broker reply that never came.
    state.privileged_broker_socket = Some(Arc::from(
        dir.path().join("broker.sock").to_str().ok_or("path")?,
    ));
    let env_budget = MonthlyBudget {
        monthly_hard_cents: 5_000,
        monthly_soft_cents: 4_000,
    };
    state.model_control = Arc::new(
        jarvis_api::model_control::ModelControl::new(Some(dir.path().join("policy.json")))
            .with_env_budget(env_budget),
    );
    let (gate, cents) = (state.budget_gate.clone(), state.budget_cents.clone());
    // Book and router mirror always agree.
    let live = || {
        let snapshot = gate.snapshot();
        assert_eq!(snapshot.monthly_hard_cents, cents.load(Ordering::Relaxed));
        (snapshot.monthly_hard_cents, snapshot.monthly_soft_cents)
    };
    let app = build_router(state);
    let signing = SigningKey::from_bytes(&rand::random());
    let (token, _) = enroll_login(&app, &signing).await;
    let call = |method: &'static str, path: &'static str, body: Option<Value>| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json");
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        app.clone().oneshot(request.body(body).unwrap())
    };
    let me = json_body(call("GET", "/v1/auth/me", None).await?).await;
    let user: uuid::Uuid = me["user_id"].as_str().ok_or("user_id")?.parse()?;
    let device: uuid::Uuid = me["device_id"].as_str().ok_or("device_id")?.parse()?;
    let empty = hex::encode(sha2::Sha256::digest(b""));

    let models = json_body(call("GET", "/v1/system/models", None).await?).await;
    assert_eq!(
        models["budget"],
        json!({"monthly_hard_cents": 5_000, "monthly_soft_cents": 4_000})
    );
    assert_eq!(models["budget_source"], "core_env");
    assert_eq!(models["budget_sha256"], empty.as_str());
    assert_eq!(models["budget_unavailable_reason"], Value::Null);
    assert_eq!(models["budget_mutation"], "device-signed-budget-v1");
    assert_eq!(models["budget_max_cents"], 50_000);

    let set = |hard: u64, soft: u64, expected: &str, sign: bool| {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let approval = MonthlyBudgetApproval {
            request_id: uuid::Uuid::now_v7(),
            nonce_hex: hex::encode(rand::random::<[u8; 32]>()),
            user_id: user,
            device_id: device,
            issued_at: now,
            expires_at: now + 120,
            budget: MonthlyBudget {
                monthly_hard_cents: hard,
                monthly_soft_cents: soft,
            },
            expected_budget_sha256: expected.into(),
        };
        let signature = if sign {
            signing.sign(&approval.message().unwrap()).to_bytes()
        } else {
            [0; 64]
        };
        let body = approval.signed_request(&hex::encode(signature)).unwrap();
        call("POST", "/v1/system/config/privileged", Some(body))
    };

    // Stale hash: refused before anything changes.
    let stale = set(3_000, 2_000, &"00".repeat(32), true).await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(live(), (5_000, 4_000));
    // A bearer session with a junk signature cannot even lower it.
    let junk = set(3_000, 2_000, &empty, false).await?;
    assert_eq!(junk.status(), StatusCode::FORBIDDEN);
    assert_eq!(live(), (5_000, 4_000));
    // An unconfirmed lowering keeps the signed lower budget live.
    let lowered = set(3_000, 2_000, &empty, true).await?;
    assert_eq!(lowered.status(), StatusCode::FORBIDDEN);
    assert_eq!(live(), (3_000, 2_000));
    let models = json_body(call("GET", "/v1/system/models", None).await?).await;
    assert_eq!(
        models["budget"],
        json!({"monthly_hard_cents": 3_000, "monthly_soft_cents": 2_000})
    );
    assert_eq!(
        models["budget_unavailable_reason"],
        "budget_reload_required"
    );
    assert_eq!(models["budget_source"], Value::Null);
    // An unconfirmed raise changes nothing.
    let raised = set(9_000, 8_000, &empty, true).await?;
    assert_eq!(raised.status(), StatusCode::FORBIDDEN);
    assert_eq!(live(), (3_000, 2_000));
    // An unsafe file is unreadable for Core: 503 and nothing changes.
    std::fs::write(
        &budget_file,
        br#"{"monthly_hard_cents":1,"monthly_soft_cents":0}"#,
    )?;
    std::fs::set_permissions(&budget_file, std::fs::Permissions::from_mode(0o666))?;
    let unreadable = set(1_000, 0, &empty, true).await?;
    assert_eq!(unreadable.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(live(), (3_000, 2_000));
    let models = json_body(call("GET", "/v1/system/models", None).await?).await;
    assert_eq!(models["budget_unavailable_reason"], "budget_unsafe");
    assert_eq!(models["budget_sha256"], Value::Null);
    assert_eq!(models["budget_mutation"], "unavailable");
    Ok(())
}
