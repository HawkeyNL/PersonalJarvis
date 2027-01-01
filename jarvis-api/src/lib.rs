//! Jarvis API / BFF — Axum router, handlers, and the auth extractor.
//!
//! Public endpoints: liveness/readiness, and device-bound auth
//! (`/v1/auth/challenge`, `/v1/auth/login`). Protected endpoints require a
//! `Bearer` session token (see [`Authed`]).

use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    middleware,
    routing::{delete, get, patch, post, put},
    Json, Router,
};
use serde_json::{json, Value};
use tower_http::trace::TraceLayer;

use jarvis_llm as llm;
use jarvis_registry as registry;
use jarvis_usage as usage;
// std (not tokio) RwLock: the router's `Availability` reads it synchronously,
// and the registry is small with brief, await-free critical sections.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

mod audit;
pub mod auto_research;
#[cfg(unix)]
pub mod broker_replay;
pub mod budget_gate;
// Wired into chat by the cross-chat search second pass (next change).
#[allow(dead_code)]
mod chat_search;
mod chat_summary;
pub mod copier;
pub mod crypto;
mod error;
mod extract;
pub mod ibkr;
pub mod intent;
mod job_markers;
pub mod jobs;
#[cfg(unix)]
pub mod local_devices;
mod mcp;
pub mod memecoin;
mod memory;
mod memory_markers;
mod metering;
pub mod model_control;
pub mod notify;
pub mod page_read;
mod peer;
mod persona;
pub mod photos;
mod rate_limit;
pub mod realtime;
mod roadmap_markers;
pub mod roadmaps;
mod routes;
mod state;
mod validation;

pub use audit::{prune_security_audit, run_audit_maintenance};
pub use extract::Authed;
pub use jarvis_core::JARVIS_SYSTEM_FALLBACK;
pub use metering::refresh_usage_snapshot;
pub use peer::{bind_api_socket, proxy_identity, Peer, ProxyIdentity};
pub use persona::startup_persona;
pub use state::{AppState, AppUpdateMirror};

use audit::{agent_audit_log, security_audit_log};
use mcp::mcp_endpoint;
use rate_limit::rate_limit_mw;
pub use rate_limit::{AuthLimits, RateLimiter};
use routes::agent::{agent_action, agent_pending, agent_pending_approve, agent_pending_deny};
use routes::app_updates::{
    android_update_check, android_update_download, app_update_artifact, app_update_capability,
    app_update_check, ios_update_check,
};
use routes::auth::{
    auth_bootstrap, auth_challenge, auth_enroll, auth_login, auth_logout, auth_me, delete_device,
    list_devices, pairing_approve, pairing_create, pairing_deny, pairing_pending, pairing_status,
    push_target_delete, push_target_set, unlock_approve, unlock_deny, unlock_pending,
    unlock_request, unlock_status,
};
use routes::chat::{
    assistant_chat, assistant_orchestrate, conversation_brain_set, delete_conversation,
    get_conversation, list_conversations,
};
use routes::coding::{
    create as coding_create, lifecycle as coding_lifecycle, list as coding_list,
    run_artifact as coding_run_artifact, run_cancel as coding_run_cancel,
    run_status as coding_run_status, start_or_resume as coding_start_or_resume,
};
use routes::portfolio::{add_holding, get_holdings, remove_holding};
use routes::system::{
    system_brain, system_brain_set, system_budget_preflight, system_model_policy,
    system_privileged_config, system_registry, system_registry_refresh, system_self_improve,
    system_usage,
};
use routes::voice::{voice_enroll, voice_status, voice_verify};

/// Build the application router.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(root))
        .route("/livez", get(livez))
        .route("/readyz", get(readyz))
        .route("/v1/events", get(realtime::websocket::connect))
        .route(
            "/v1/events/capability",
            get(realtime::websocket::capability),
        )
        .route("/v1/voice/owner", get(realtime::voice::owner))
        .route("/v1/voice/claim", post(realtime::voice::claim))
        .route("/v1/voice/release", post(realtime::voice::release))
        .route("/v1/voice/playback", post(realtime::voice::playback))
        .route("/v1/auth/enroll", post(auth_enroll))
        .route(
            "/v1/auth/bootstrap",
            post(auth_bootstrap).layer(DefaultBodyLimit::max(8192)),
        )
        .route(
            "/v1/auth/pairing/requests",
            post(pairing_create)
                .get(pairing_pending)
                .layer(DefaultBodyLimit::max(8192)),
        )
        .route(
            "/v1/auth/pairing/requests/{id}/approve",
            post(pairing_approve),
        )
        .route("/v1/auth/pairing/requests/{id}/deny", post(pairing_deny))
        .route("/v1/auth/pairing/requests/{id}/status", get(pairing_status))
        .route("/v1/auth/challenge", post(auth_challenge))
        .route(
            "/v1/auth/login",
            post(auth_login).layer(DefaultBodyLimit::max(8192)),
        )
        .route("/v1/auth/account/status", get(routes::account::status))
        .route(
            "/v1/auth/account/password/requests",
            post(routes::account::password_request).layer(DefaultBodyLimit::max(8192)),
        )
        .route(
            "/v1/auth/account/password/reset-requests",
            post(routes::account::password_reset_request).layer(DefaultBodyLimit::max(8192)),
        )
        .route(
            "/v1/auth/account/requests/{id}/approve",
            post(routes::account::approve).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/v1/devices/{id}/revoke-request",
            post(routes::account::revoke_request),
        )
        .route("/v1/auth/me", get(auth_me))
        .route("/v1/auth/logout", post(auth_logout))
        .route("/v1/auth/unlock/request", post(unlock_request))
        .route("/v1/auth/unlock/pending", get(unlock_pending))
        .route("/v1/auth/unlock/{id}", get(unlock_status))
        .route("/v1/auth/unlock/{id}/approve", post(unlock_approve))
        .route("/v1/auth/unlock/{id}/deny", post(unlock_deny))
        .route("/v1/devices", get(list_devices))
        .route(
            "/v1/devices/self/push",
            put(push_target_set)
                .delete(push_target_delete)
                .layer(DefaultBodyLimit::max(1024)),
        )
        .route("/v1/devices/{id}", delete(delete_device))
        .route("/v1/app-updates/capability", get(app_update_capability))
        .route(
            "/v1/app-updates/android/{current_version_code}",
            get(android_update_check),
        )
        .route(
            "/v1/app-updates/android/download",
            get(android_update_download),
        )
        .route(
            "/v1/app-updates/ios/{current_version}",
            get(ios_update_check),
        )
        .route(
            "/v1/app-updates/{channel}/{target}/{arch}/{current_version}",
            get(app_update_check),
        )
        .route(
            "/v1/app-updates/artifacts/{version}/{target}/{arch}/{filename}",
            get(app_update_artifact),
        )
        .route("/v1/holdings", get(get_holdings).post(add_holding))
        .route("/v1/holdings/{id}", delete(remove_holding))
        .route("/v1/trading/portfolio", get(routes::trading::portfolio))
        .route(
            "/v1/trading/portfolio/history",
            get(routes::trading::history),
        )
        .route(
            "/v1/trading/instruments/{conid}/bars",
            get(routes::trading::bars),
        )
        .route("/v1/trading/ibkr/status", get(routes::trading::ibkr_status))
        .route("/v1/trading/total", get(routes::crypto::portfolio_total))
        .route("/v1/trading/crypto", get(routes::crypto::overview))
        .route(
            "/v1/trading/crypto/wallets",
            post(routes::crypto::create).layer(DefaultBodyLimit::max(routes::crypto::BODY_LIMIT)),
        )
        .route(
            "/v1/trading/crypto/wallets/{id}",
            delete(routes::crypto::delete).layer(DefaultBodyLimit::max(routes::crypto::BODY_LIMIT)),
        )
        .route(
            "/v1/trading/crypto/refresh",
            post(routes::crypto::refresh).layer(DefaultBodyLimit::max(routes::crypto::BODY_LIMIT)),
        )
        .route("/v1/trading/meme/overview", get(routes::meme::overview))
        .route("/v1/trading/meme/candidates", get(routes::meme::candidates))
        .route("/v1/trading/meme/trades", get(routes::meme::trades))
        .route("/v1/trading/meme/pause", post(routes::meme::pause))
        .route("/v1/trading/meme/strategies", get(routes::meme::strategies))
        .route(
            "/v1/trading/meme/strategies/{id}",
            get(routes::meme::strategy),
        )
        .route(
            "/v1/trading/meme/strategies/{id}/disable",
            post(routes::meme::disable),
        )
        .route(
            "/v1/trading/meme/strategies/{id}/enable/challenge",
            post(routes::meme::enable_challenge),
        )
        .route(
            "/v1/trading/meme/strategies/{id}/enable",
            post(routes::meme::enable).layer(DefaultBodyLimit::max(1024)),
        )
        .route("/v1/trading/meme/decisions", get(routes::meme::decisions))
        .route(
            "/v1/trading/meme/copy/wallets",
            get(routes::meme::copy_wallets),
        )
        .route(
            "/v1/trading/meme/copy/wallets/{address}",
            get(routes::meme::copy_wallet),
        )
        .route(
            "/v1/trading/meme/copy/wallets/{address}/disable",
            post(routes::meme::copy_wallet_disable),
        )
        .route(
            "/v1/trading/meme/copy/wallets/{address}/enable/challenge",
            post(routes::meme::copy_wallet_enable_challenge),
        )
        .route(
            "/v1/trading/meme/copy/wallets/{address}/enable",
            post(routes::meme::copy_wallet_enable).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/v1/trading/meme/copy/signals",
            get(routes::meme::copy_signals),
        )
        .route("/v1/trading/copier/guilds", get(routes::copier::guilds))
        .route(
            "/v1/trading/copier/guilds/{id}/channels",
            get(routes::copier::guild_channels),
        )
        .route("/v1/trading/copier/channels", get(routes::copier::channels))
        .route(
            "/v1/trading/copier/channels/{id}",
            get(routes::copier::channel).delete(routes::copier::deactivate),
        )
        .route(
            "/v1/trading/copier/channels/{id}/history",
            get(routes::copier::history),
        )
        .route(
            "/v1/trading/copier/channels/{id}/preview",
            post(routes::copier::preview)
                .layer(DefaultBodyLimit::max(routes::copier::CONFIG_BODY_LIMIT)),
        )
        .route(
            "/v1/trading/copier/channels/{id}/versions",
            post(routes::copier::create_version)
                .layer(DefaultBodyLimit::max(routes::copier::CONFIG_BODY_LIMIT)),
        )
        .route(
            "/v1/trading/copier/channels/{id}/approve",
            post(routes::copier::approve)
                .layer(DefaultBodyLimit::max(routes::copier::APPROVE_BODY_LIMIT)),
        )
        .route(
            "/v1/trading/copier/status",
            get(routes::copier::trading::status),
        )
        .route(
            "/v1/trading/copier/symbols",
            get(routes::copier::trading::symbols),
        )
        .route(
            "/v1/trading/copier/halt",
            post(routes::copier::trading::halt)
                .layer(DefaultBodyLimit::max(routes::copier::APPROVE_BODY_LIMIT)),
        )
        .route(
            "/v1/trading/copier/resume",
            post(routes::copier::trading::resume)
                .layer(DefaultBodyLimit::max(routes::copier::APPROVE_BODY_LIMIT)),
        )
        .route(
            "/v1/trading/copier/mandates",
            post(routes::copier::trading::set_mandate).layer(DefaultBodyLimit::max(
                routes::copier::trading::SIGNED_BODY_LIMIT,
            )),
        )
        .route(
            "/v1/trading/copier/mandates/{strategy}/{environment}",
            get(routes::copier::trading::mandate),
        )
        .route(
            "/v1/roadmaps",
            get(routes::roadmaps::list)
                .post(routes::roadmaps::create)
                .layer(DefaultBodyLimit::max(routes::roadmaps::BODY_LIMIT)),
        )
        .route(
            "/v1/roadmaps/{id}",
            get(routes::roadmaps::get)
                .patch(routes::roadmaps::update)
                .delete(routes::roadmaps::archive)
                .layer(DefaultBodyLimit::max(routes::roadmaps::BODY_LIMIT)),
        )
        .route(
            "/v1/roadmaps/{id}/items",
            post(routes::roadmaps::create_item)
                .layer(DefaultBodyLimit::max(routes::roadmaps::BODY_LIMIT)),
        )
        .route(
            "/v1/roadmaps/{id}/items/batch",
            post(routes::roadmaps::create_items)
                .layer(DefaultBodyLimit::max(routes::roadmaps::BODY_LIMIT)),
        )
        .route(
            "/v1/roadmaps/{id}/items/{item}",
            patch(routes::roadmaps::update_item)
                .delete(routes::roadmaps::delete_item)
                .layer(DefaultBodyLimit::max(routes::roadmaps::BODY_LIMIT)),
        )
        .route("/v1/roadmaps/github", get(routes::roadmaps::github_status))
        .route("/v1/roadmaps/{id}/sync", post(routes::roadmaps::sync))
        .route("/v1/roadmaps/{id}/history", get(routes::roadmaps::history))
        .route(
            "/v1/roadmaps/{id}/proposals",
            get(routes::roadmaps::proposals),
        )
        .route(
            "/v1/roadmaps/{id}/proposals/{proposal}/accept",
            post(routes::roadmaps::accept_proposal)
                .layer(DefaultBodyLimit::max(routes::roadmaps::BODY_LIMIT)),
        )
        .route(
            "/v1/roadmaps/{id}/proposals/{proposal}/reject",
            post(routes::roadmaps::reject_proposal)
                .layer(DefaultBodyLimit::max(routes::roadmaps::BODY_LIMIT)),
        )
        .route(
            "/v1/jobs",
            get(routes::jobs::list)
                .post(routes::jobs::create)
                .layer(DefaultBodyLimit::max(routes::jobs::BODY_LIMIT)),
        )
        .route(
            "/v1/jobs/{id}",
            patch(routes::jobs::update)
                .delete(routes::jobs::delete)
                .layer(DefaultBodyLimit::max(routes::jobs::BODY_LIMIT)),
        )
        .route(
            "/v1/jobs/{id}/run",
            post(routes::jobs::run_now).layer(DefaultBodyLimit::max(routes::jobs::BODY_LIMIT)),
        )
        .route("/v1/memories", get(routes::memories::list))
        .route(
            "/v1/memories/{id}",
            patch(routes::memories::update)
                .delete(routes::memories::delete)
                .layer(DefaultBodyLimit::max(routes::memories::BODY_LIMIT)),
        )
        .route("/v1/jobs/{id}/runs", get(routes::jobs::runs))
        .route("/v1/jobs/runs/{run_id}", get(routes::jobs::run))
        .route("/v1/assistant/chat", post(assistant_chat))
        .route("/v1/assistant/runs", post(routes::runs::submit))
        .route("/v1/assistant/runs/{id}", get(routes::runs::status))
        .route(
            "/v1/assistant/requests/{id}",
            get(routes::runs::request_status),
        )
        .route("/v1/assistant/orchestrate", post(assistant_orchestrate))
        .route("/v1/coding/sessions", get(coding_list).post(coding_create))
        .route("/v1/coding/sessions/{id}", post(coding_lifecycle))
        .route(
            "/v1/coding/sessions/{id}/reservations",
            post(routes::coding::reserve_run),
        )
        .route("/v1/coding/runs/{id}", get(coding_run_status))
        .route("/v1/coding/runs/{id}/cancel", post(coding_run_cancel))
        .route(
            "/v1/coding/runs/{id}/artifacts/{name}",
            get(coding_run_artifact),
        )
        .route(
            "/v1/coding/sessions/{id}/{mode}",
            post(coding_start_or_resume),
        )
        // The upload handler reads its own body, bounded, after its checks.
        .route("/v1/photos", post(photos::upload))
        .route(
            "/v1/photos/{id}",
            get(photos::download)
                .patch(photos::update)
                .delete(photos::delete)
                .layer(DefaultBodyLimit::max(photos::PATCH_BODY_LIMIT)),
        )
        .route("/v1/conversations", get(list_conversations))
        .route(
            "/v1/conversations/{id}",
            get(get_conversation).delete(delete_conversation),
        )
        .route("/v1/conversations/{id}/brain", put(conversation_brain_set))
        .route("/v1/voice/status", get(voice_status))
        .route("/v1/voice/enroll", post(voice_enroll))
        .route("/v1/voice/verify", post(voice_verify))
        .route("/v1/system/registry", get(system_registry))
        .route("/v1/system/registry/refresh", post(system_registry_refresh))
        .route("/v1/system/usage", get(system_usage))
        .route("/v1/system/services", get(routes::services::status))
        .route("/v1/system/models", get(system_model_policy))
        .route("/v1/system/brain", get(system_brain).put(system_brain_set))
        .route("/v1/system/budget/preflight", post(system_budget_preflight))
        .route(
            "/v1/system/config/privileged",
            post(system_privileged_config),
        )
        .route("/v1/system/self-improve", post(system_self_improve))
        .route("/v1/agents", get(routes::agents::list))
        .route("/v1/agent/action", post(agent_action))
        .route("/v1/agent/pending", get(agent_pending))
        .route(
            "/v1/agent/pending/{id}/approve",
            post(agent_pending_approve),
        )
        .route("/v1/agent/pending/{id}/deny", post(agent_pending_deny))
        .route("/v1/agent/audit", get(agent_audit_log))
        .route("/v1/system/audit", get(security_audit_log))
        .route("/mcp", post(mcp_endpoint))
        // Every JSON endpoint has an explicit, bounded total request size.
        // Endpoint-specific semantic limits remain in the handlers.
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        // Per-IP rate limiting on auth-sensitive endpoints (enroll/challenge/login).
        .layer(middleware::from_fn_with_state(state.clone(), rate_limit_mw))
        .layer(middleware::map_response(no_store_by_default))
        .with_state(state)
        .layer(TraceLayer::new_for_http().make_span_with(
            |request: &axum::http::Request<axum::body::Body>| {
                // Do not log URL queries or Authorization headers, including for
                // rejected attempts to place a token in a WebSocket URL. A
                // routed request logs its route template, not the ids in it.
                let path = request
                    .extensions()
                    .get::<axum::extract::MatchedPath>()
                    .map_or_else(|| request.uri().path(), |path| path.as_str());
                tracing::info_span!("http", method = %request.method(), path)
            },
        ))
}

/// The router for the loopback TCP listener. In production the full API is
/// served only on the Caddy-owned Unix socket, so TCP answers just the
/// liveness and readiness probes the service manager and updater use.
pub fn build_tcp_router(state: AppState) -> Router {
    if state.environment != "production" {
        return build_router(state);
    }
    Router::new()
        .route("/livez", get(livez))
        .route("/readyz", get(readyz))
        .layer(middleware::map_response(no_store_by_default))
        .with_state(state)
}

/// API responses carry session tokens and personal data, so nothing may
/// cache them unless a handler chose its own policy (ASVS 14.3.2).
async fn no_store_by_default(mut response: axum::response::Response) -> axum::response::Response {
    response
        .headers_mut()
        .entry(axum::http::header::CACHE_CONTROL)
        .or_insert(axum::http::HeaderValue::from_static("no-store"));
    response
}

async fn root() -> Json<Value> {
    Json(json!({ "service": "jarvis-api", "status": "ok" }))
}

/// Liveness probe: the process is running. Never touches external systems.
async fn livez() -> Json<Value> {
    Json(json!({ "status": "alive" }))
}

/// Readiness probe: confirms the database is reachable.
async fn readyz(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    match state.db.query("RETURN 1").await {
        Ok(_) => (
            StatusCode::OK,
            // These probes are intentionally safe to publish through Caddy.
            // Dependency names, environment and failure detail stay in the
            // authenticated diagnostics and server logs.
            Json(json!({ "status": "ready" })),
        ),
        Err(e) => {
            // Log the detail; never leak internal DB errors in the response body.
            tracing::warn!(error = %e, "readiness check failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "degraded" })),
            )
        }
    }
}

/// Live brain availability for the router (`jarvis-llm`) — the bridge that makes
/// it route on what's actually up *and* affordable (ADR-027). A backend is
/// available iff the registry marks it available AND, for metered API backends,
/// this month's spend is still under the budget. A poisoned lock degrades to
/// "try it" so a bug here never bricks the brain. An OpenRouter model is only
/// sent when the loaded pricing registry has its exact price.
pub struct BrainAvailability {
    pub registry: Arc<RwLock<registry::Registry>>,
    pub spent_cents: Arc<AtomicU64>,
    /// Live hard monthly cap, shared with `AppState::budget_cents`.
    pub budget_cents: Arc<AtomicU64>,
    pub pricing: Arc<usage::PricingRegistry>,
}

/// Map the registry's model catalog (available models only) into the router's
/// catalog so it can pick the cheapest sufficient model per task (ADR-028 fase 2).
pub fn router_catalog(reg: &Arc<RwLock<registry::Registry>>) -> Vec<llm::CatalogModel> {
    let Ok(reg) = reg.read() else {
        return Vec::new();
    };
    reg.models
        .iter()
        .filter(|m| m.available)
        .map(|m| llm::CatalogModel {
            backend: m.backend.clone(),
            id: m.id.clone(),
            class: match m.class {
                registry::ModelClass::Light => llm::ModelClass::Light,
                registry::ModelClass::Mid => llm::ModelClass::Mid,
                registry::ModelClass::Heavy => llm::ModelClass::Heavy,
                registry::ModelClass::Reasoning => llm::ModelClass::Reasoning,
            },
        })
        .collect()
}

impl llm::Availability for BrainAvailability {
    fn is_available(&self, backend_id: &str) -> bool {
        // Unknown compute cannot be trusted as free or within an API budget.
        if usage::compute_class(backend_id) == usage::ComputeClass::Unknown {
            return false;
        }
        // Metered backends are cut off once the monthly budget is reached.
        // The router's classification decides, so a non-loopback Ollama that
        // the router treats as paid is cut off too.
        if llm::is_metered_backend(backend_id)
            && self.spent_cents.load(Ordering::Relaxed) >= self.budget_cents.load(Ordering::Relaxed)
        {
            return false;
        }
        self.registry
            .read()
            .map(|reg| reg.brains.iter().any(|b| b.id == backend_id && b.available))
            .unwrap_or(true)
    }

    /// OpenRouter fronts hundreds of models without a reviewed price, and the
    /// budget is only charged after a call. An unpriced model would be billed
    /// at a guess, so it is refused before the call instead.
    fn allows_model(&self, backend_id: &str, model: &str) -> bool {
        backend_id != "openrouter-api" || self.pricing.has_exact_price(backend_id, model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn livez_reports_alive() {
        let Json(body) = livez().await;
        assert_eq!(body["status"], "alive");
    }

    #[tokio::test]
    async fn root_reports_service_name() {
        let Json(body) = root().await;
        assert_eq!(body["service"], "jarvis-api");
    }

    #[test]
    fn unknown_compute_is_unavailable_even_when_registry_marks_it_available() {
        let availability = BrainAvailability {
            registry: Arc::new(RwLock::new(registry::Registry {
                host: registry::HostInfo {
                    os: "fixture".into(),
                    arch: "x86_64".into(),
                    cpu: "fixture".into(),
                    cpu_cores: 1,
                    mem_total_gb: 1.0,
                    gpu: String::new(),
                },
                software: vec![],
                brains: vec![registry::Brain {
                    id: "unreviewed".into(),
                    label: "fixture".into(),
                    cost: registry::CostTier::Local,
                    available: true,
                    note: String::new(),
                }],
                models: vec![],
                active_brain: "fixture".into(),
            })),
            spent_cents: Arc::new(AtomicU64::new(0)),
            budget_cents: Arc::new(AtomicU64::new(1_000)),
            pricing: Arc::new(usage::PricingRegistry::builtin()),
        };
        assert!(!llm::Availability::is_available(
            &availability,
            "unreviewed"
        ));
    }

    #[test]
    fn openrouter_models_without_an_exact_price_are_refused_before_the_call() {
        let mut pricing = usage::PricingRegistry::builtin();
        let mut priced = pricing.models[0].clone();
        priced.provider = "openrouter-api".into();
        priced.model = "vendor/priced".into();
        pricing.models.push(priced);
        let availability = BrainAvailability {
            registry: Arc::new(RwLock::new(registry::Registry {
                host: registry::HostInfo {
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
            spent_cents: Arc::new(AtomicU64::new(0)),
            budget_cents: Arc::new(AtomicU64::new(1_000)),
            pricing: Arc::new(pricing),
        };
        let allows =
            |backend, model| llm::Availability::allows_model(&availability, backend, model);
        assert!(allows("openrouter-api", "vendor/priced"));
        assert!(!allows("openrouter-api", "vendor/unpriced"));
        // Same model name under another provider is not a price for OpenRouter.
        assert!(!allows("openrouter-api", "gpt-4.1"));
        // Other providers keep their existing pricing fallbacks.
        assert!(allows("openai-api", "unreviewed-model"));
    }
}
