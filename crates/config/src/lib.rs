//! Typed, environment-driven configuration for Jarvis services.
//!
//! Values are loaded from an optional `jarvis.toml` and then overridden by
//! `JARVIS_`-prefixed environment variables. Secrets (e.g. database passwords) are
//! redacted from the `Debug` output so they never leak into logs.

// `figment::Error` is a large third-party error type that we surface directly
// from `load()` for ergonomics; boxing it would break `?` in anyhow callers.
#![allow(clippy::result_large_err)]

#[cfg(unix)]
pub mod activation;
pub mod env_template;

use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    path::Path,
};

use figment::{
    providers::{Env, Format, Toml},
    Figment,
};
use ipnet::IpNet;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Restricted first-device enrollment configuration. The raw secret is never
/// retained here: Core only receives a SHA-256 verifier from its restricted
/// systemd environment file.
#[derive(Clone)]
pub struct BootstrapEnrollment {
    secret_hash: [u8; 32],
    allowed_cidrs: Vec<IpNet>,
    expires_at: Option<u64>,
}

impl BootstrapEnrollment {
    pub fn expires_at(&self) -> Option<u64> {
        self.expires_at
    }
    pub fn allows(&self, ip: IpAddr) -> bool {
        self.allowed_cidrs.iter().any(|cidr| cidr.contains(&ip))
    }

    pub fn verifies(&self, supplied: &str) -> bool {
        if supplied.len() > 256
            || self.expires_at.is_some_and(|expires| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(true, |now| now.as_secs() >= expires)
            })
        {
            return false;
        }
        let actual = Sha256::digest(supplied.as_bytes());
        actual.as_slice().ct_eq(&self.secret_hash).into()
    }
}

/// Top-level application configuration.
#[derive(Clone, Deserialize)]
pub struct AppConfig {
    /// `host:port` the HTTP server binds to.
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,

    /// Private SurrealDB websocket endpoint. Never exposed publicly.
    pub surreal_endpoint: String,
    /// SurrealDB namespace and database selected by Core.
    #[serde(default = "default_surreal_namespace")]
    pub surreal_namespace: String,
    #[serde(default = "default_surreal_database")]
    pub surreal_database: String,
    /// Database-scoped Core principal. The root account is provisioning-only.
    pub surreal_username: String,
    /// Secret — redacted in `Debug`.
    pub surreal_password: String,

    /// Emit logs as JSON (recommended for production).
    #[serde(default)]
    pub log_json: bool,

    /// Deployment environment name (e.g. `development`, `production`),
    /// lowercased by [`AppConfig::load`] so every comparison is exact.
    #[serde(default = "default_environment")]
    pub environment: String,

    /// Dev-only `/v1/auth/enroll`. Off unless explicitly enabled, and refused
    /// in production: it registers any caller's key on the owner account.
    #[serde(default)]
    pub dev_enrollment: bool,

    /// Public DNS name served by the local HTTPS reverse proxy. This is
    /// deployment metadata for Caddy and must never contain a URL, path, or
    /// credential. Empty keeps a private/local deployment possible.
    #[serde(default)]
    pub public_hostname: String,

    /// LLM provider for the brain: `anthropic` (default) or `ollama`.
    #[serde(default = "default_llm_provider")]
    pub llm_provider: String,

    /// Anthropic API key. Secret — redacted in `Debug`; never sent to the
    /// client. Empty ⇒ Anthropic disabled and the local Ollama brain is used.
    #[serde(default)]
    pub llm_api_key: String,

    /// TypeSafe Jev's advisory intent-classifier credential.
    #[serde(default)]
    pub llm_jev_api_key: String,
    #[serde(default = "default_jev_model")]
    pub llm_jev_model: String,
    /// Optional local System-1 classifier: off, shadow, or primary.
    #[serde(default = "default_laya_mode")]
    pub laya_mode: String,
    #[serde(default = "default_laya_endpoint")]
    pub laya_endpoint: String,
    #[serde(default = "default_laya_timeout_ms")]
    pub laya_timeout_ms: u64,
    #[serde(default = "default_laya_confidence_threshold")]
    pub laya_confidence_threshold: f64,
    #[serde(default = "default_jev_confidence_threshold")]
    pub jev_confidence_threshold: f64,

    /// Anthropic API base URL (override for a proxy or tests).
    #[serde(default = "default_anthropic_base_url")]
    pub llm_anthropic_base_url: String,

    /// Default "brain" model (balanced).
    #[serde(default = "default_llm_model")]
    pub llm_model: String,

    /// Model for hard reasoning.
    #[serde(default = "default_llm_model_hard")]
    pub llm_model_hard: String,

    /// Model for cheap/fast tasks.
    #[serde(default = "default_llm_model_cheap")]
    pub llm_model_cheap: String,

    /// Max output tokens per reply.
    #[serde(default = "default_llm_max_tokens")]
    pub llm_max_tokens: u32,

    /// Base URL of the local Ollama server (fallback brain).
    #[serde(default = "default_ollama_url")]
    pub llm_ollama_url: String,

    /// Ollama model name (fallback brain).
    #[serde(default = "default_ollama_model")]
    pub llm_ollama_model: String,

    /// Root-owned JSON allowlist of exact provider/model pairs.  A credential
    /// alone never enables a remote model.  Missing/empty policy therefore
    /// leaves remote providers safely unavailable.
    #[serde(
        default = "default_llm_model_policy_path",
        deserialize_with = "model_policy_path"
    )]
    pub llm_model_policy_path: String,

    /// Root-owned owner routing (`routing.json`): per-tier provider/model
    /// order and the paid-API switch. Missing keeps the built-in order;
    /// unusable fails closed to the built-in order without paid APIs.
    #[serde(default = "default_llm_model_routing_path")]
    pub llm_model_routing_path: String,

    /// Root-owned, versioned provider pricing metadata. It is not a secret;
    /// malformed/missing input falls back to conservative built-in pricing.
    #[serde(default = "default_llm_pricing_registry_path")]
    pub llm_pricing_registry_path: String,

    /// Root-broker Unix socket. Empty keeps privileged app mutations disabled;
    /// Core never falls back to a direct filesystem write.
    #[serde(default)]
    pub privileged_broker_socket: String,

    /// Local-only Codex/OpenSandbox broker socket. Empty disables coding
    /// execution; Core never substitutes a host Codex process.
    #[serde(default)]
    pub codex_broker_socket: String,

    /// Privileged brokers also require the approving device's key to be
    /// pinned in the root-owned trusted device key file. `false` is only a
    /// rollback switch; it never relaxes the device signature check.
    #[serde(default = "default_broker_require_trusted_keys")]
    pub broker_require_trusted_keys: bool,

    /// Path/name of the `claude` CLI, used when `llm_provider = "claude-cli"`
    /// (runs the brain on your Claude subscription; see decisions/ADR-027).
    #[serde(default = "default_claude_cli_bin")]
    pub llm_claude_cli_bin: String,

    /// Path to Jarvis' protected canonical identity/persona doc (`/etc/jarvis/Jarvis.md`), loaded
    /// at startup as the system prompt. Missing/empty ⇒ a built-in fallback
    /// persona is used. This is the single source of truth for "what Jarvis is".
    #[serde(default = "default_llm_persona_path")]
    pub llm_persona_path: String,

    /// OpenAI API key. Secret — redacted in `Debug`. Empty ⇒ OpenAI disabled.
    #[serde(default)]
    pub llm_openai_api_key: String,
    #[serde(default = "default_openai_base_url")]
    pub llm_openai_base_url: String,
    #[serde(default = "default_openai_model")]
    pub llm_openai_model: String,
    #[serde(default = "default_openai_model")]
    pub llm_openai_model_hard: String,
    #[serde(default = "default_openai_model_cheap")]
    pub llm_openai_model_cheap: String,

    /// DeepSeek API key (OpenAI-compatible). Secret. Empty ⇒ DeepSeek disabled.
    #[serde(default)]
    pub llm_deepseek_api_key: String,
    #[serde(default = "default_deepseek_base_url")]
    pub llm_deepseek_base_url: String,
    #[serde(default = "default_deepseek_model")]
    pub llm_deepseek_model: String,
    #[serde(default = "default_deepseek_model_hard")]
    pub llm_deepseek_model_hard: String,
    #[serde(default = "default_deepseek_model")]
    pub llm_deepseek_model_cheap: String,

    /// xAI/Grok API (OpenAI-compatible). Empty key keeps it disabled.
    #[serde(default)]
    pub llm_xai_api_key: String,
    #[serde(default = "default_xai_base_url")]
    pub llm_xai_base_url: String,
    #[serde(default)]
    pub llm_xai_model: String,
    #[serde(default)]
    pub llm_xai_model_hard: String,
    #[serde(default)]
    pub llm_xai_model_cheap: String,

    /// Z.ai/GLM API (OpenAI-compatible only when the owner configures a
    /// supported endpoint/models). Empty key keeps it disabled.
    #[serde(default)]
    pub llm_zai_api_key: String,
    #[serde(default = "default_zai_base_url")]
    pub llm_zai_base_url: String,
    #[serde(default)]
    pub llm_zai_model: String,
    #[serde(default)]
    pub llm_zai_model_hard: String,
    #[serde(default)]
    pub llm_zai_model_cheap: String,

    /// Credentialed remote Ollama API.  Local Ollama remains a separate,
    /// loopback-only provider and needs no API key.
    #[serde(default)]
    pub llm_ollama_cloud_api_key: String,
    #[serde(default)]
    pub llm_ollama_cloud_base_url: String,
    #[serde(default)]
    pub llm_ollama_cloud_model: String,
    #[serde(default)]
    pub llm_ollama_cloud_model_hard: String,
    #[serde(default)]
    pub llm_ollama_cloud_model_cheap: String,

    /// OpenRouter (OpenAI-compatible). Empty key keeps it disabled; requests
    /// ask for no-data-collection, zero-data-retention endpoints.
    #[serde(default)]
    pub llm_openrouter_api_key: String,
    #[serde(default = "default_openrouter_base_url")]
    pub llm_openrouter_base_url: String,
    #[serde(default)]
    pub llm_openrouter_model: String,
    #[serde(default)]
    pub llm_openrouter_model_hard: String,
    #[serde(default)]
    pub llm_openrouter_model_cheap: String,

    /// Hugging Face Inference Providers. The token is opaque and backend-only;
    /// model authorization remains in the root-owned model policy.
    #[serde(default)]
    pub llm_huggingface_api_key: String,
    #[serde(default = "default_huggingface_base_url")]
    pub llm_huggingface_base_url: String,
    #[serde(default)]
    pub llm_huggingface_model: String,
    #[serde(default)]
    pub llm_huggingface_model_hard: String,
    #[serde(default)]
    pub llm_huggingface_model_cheap: String,
    #[serde(default = "default_huggingface_route")]
    pub llm_huggingface_route: String,
    #[serde(default = "default_huggingface_route_cheap")]
    pub llm_huggingface_route_cheap: String,
    #[serde(default = "default_huggingface_route_hard")]
    pub llm_huggingface_route_hard: String,
    #[serde(default = "default_huggingface_catalog_path")]
    pub llm_huggingface_catalog_path: String,

    /// Hard monthly spend cap (EUR) across all metered API backends. Once
    /// reached, the router refuses paid calls and falls back to the plan/Ollama.
    #[serde(default = "default_llm_monthly_budget_eur")]
    pub llm_monthly_budget_eur: f64,

    /// Soft monthly threshold.  Above it routing may prefer a cheaper model
    /// that still satisfies the task quality floor; it never downgrades below
    /// that floor.
    #[serde(default = "default_llm_monthly_soft_budget_eur")]
    pub llm_monthly_soft_budget_eur: f64,

    /// Hard cap for one request/task in EUR.  Zero disables paid requests
    /// rather than meaning unlimited.
    #[serde(default = "default_llm_request_hard_cap_eur")]
    pub llm_request_hard_cap_eur: f64,

    /// EUR per 1 USD, to convert provider (USD) pricing into the EUR budget.
    #[serde(default = "default_eur_per_usd")]
    pub llm_eur_per_usd: f64,

    /// Speech engine (STT + speaker verification): `stub` (default) until a real
    /// model is plugged in.
    #[serde(default = "default_speech_provider")]
    pub speech_provider: String,

    /// Cosine-similarity threshold above which a voice is accepted as the
    /// enrolled speaker. Model-dependent; tune per engine.
    #[serde(default = "default_speech_verify_threshold")]
    pub speech_verify_threshold: f32,

    /// Path to the Whisper GGML model (e.g. `models/ggml-base.bin`), used when
    /// `speech_provider = "whisper"`. Fetch via `scripts/fetch-whisper-model.sh`.
    #[serde(default)]
    pub speech_whisper_model: Option<String>,

    /// Whisper decode language: an ISO code like `nl`, or `auto` to detect.
    #[serde(default = "default_speech_whisper_language")]
    pub speech_whisper_language: String,

    /// Agentic execution kill switch (ADR-029). Default **false** — Jarvis has no
    /// hands until the owner deliberately enables it.
    #[serde(default)]
    pub agent_enabled: bool,

    /// Sandbox root for agentic actions. Empty ⇒ no workspace (actions refused).
    /// All file access is confined to this directory.
    #[serde(default)]
    pub agent_workspace_root: String,

    /// Second, deliberate opt-in for the Claude Code executor (ADR-029 fase 4c):
    /// letting Jarvis drive headless `claude` to *edit* files. Default **false** —
    /// even with the agent enabled, this stays off until switched on on purpose.
    #[serde(default)]
    pub agent_claude_code_enabled: bool,

    /// The `claude` binary used as the confined code-executor (4c).
    #[serde(default = "default_claude_code_bin")]
    pub agent_claude_code_bin: String,

    /// Model for the Claude Code executor. Empty ⇒ let `claude` pick its default.
    #[serde(default)]
    pub agent_claude_code_model: String,

    // --- Auth rate limiting (security hardening, Priority 2). Per client IP. ---
    /// Max device enrolments per minute.
    #[serde(default = "default_auth_rate_enroll")]
    pub auth_rate_enroll_per_min: u32,
    /// Max login challenges per minute.
    #[serde(default = "default_auth_rate_challenge")]
    pub auth_rate_challenge_per_min: u32,
    /// Max login attempts per minute.
    #[serde(default = "default_auth_rate_login")]
    pub auth_rate_login_per_min: u32,
    /// Failed logins that trip the lockout within the lockout window.
    #[serde(default = "default_auth_login_max_failures")]
    pub auth_login_max_failures: u32,
    /// Lockout window (seconds) for repeated failed logins.
    #[serde(default = "default_auth_login_lock_secs")]
    pub auth_login_lock_secs: u64,
    /// Max authenticated requests per device per minute.
    #[serde(default = "default_authenticated_rate")]
    pub authenticated_rate_per_min: u32,
    /// Max LLM/chat requests per authenticated device per minute.
    #[serde(default = "default_llm_rate")]
    pub llm_rate_per_min: u32,

    /// Unix socket, directly inside [`API_SOCKET_DIR`], on which Core serves
    /// the API for the local reverse proxy. Required in production, where the
    /// TCP listener answers only health probes. Forwarding headers are trusted
    /// only from the proxy's kernel-reported uid on this socket, never over TCP.
    #[serde(default)]
    pub api_unix_socket: String,

    /// SHA-256 verifier for the one-time first-owner bootstrap secret. Empty
    /// disables production bootstrap; the raw secret belongs only to the local
    /// root-operated provisioning/recovery procedure.
    #[serde(default)]
    pub bootstrap_secret_sha256: String,

    /// Explicit LAN ranges allowed to perform first-owner bootstrap. Empty
    /// disables bootstrap; public clients are never allowed implicitly.
    #[serde(default)]
    pub bootstrap_allowed_cidrs: String,

    /// Memecoin PAPER trader: a simulation on read-only market data with no
    /// wallet, signer or execution path. Default **false**.
    #[serde(default)]
    pub memecoin_paper_enabled: bool,
    /// Root-owned paper profile (watchlist, simulation inputs, strategy).
    #[serde(default = "default_memecoin_paper_profile_path")]
    pub memecoin_paper_profile_path: String,
    /// RFC 3339 `paused_at` of the one owner pause to clear at startup.
    /// Resuming is deliberately not possible over the API.
    #[serde(default)]
    pub memecoin_paper_resume_paused_at: String,
    /// Two independent Solana RPC endpoints (different hosts). The URLs
    /// usually embed a provider key. Secret — redacted in `Debug`.
    #[serde(default)]
    pub market_solana_rpc_a_url: String,
    #[serde(default)]
    pub market_solana_rpc_b_url: String,
    /// Optional Jupiter API key; keyless quotes are paced more slowly.
    /// Secret — redacted in `Debug`.
    #[serde(default)]
    pub market_jupiter_api_key: String,

    /// Read-only IBKR portfolio sync through the local IBKR broker. Default
    /// **false**. It never places orders and holds no IBKR credentials.
    #[serde(default)]
    pub ibkr_portfolio_sync_enabled: bool,
    /// The broker's Unix socket (absolute path).
    #[serde(default = "default_ibkr_broker_socket")]
    pub ibkr_broker_socket: String,
    /// The local Discord ingest's Unix socket (absolute path). Empty (the
    /// default) turns the signal copier off.
    #[serde(default)]
    pub signal_ingest_socket: String,
    /// The signal copier's broker, by its Unix socket (absolute path). Empty
    /// (the default) leaves it off.
    #[serde(default)]
    pub copier_broker_socket: String,
    /// Read one public web page in chat through the local page reader
    /// (docs/WEB_PAGES.md). Default **false**; the reader unit is never
    /// enabled by an install or update either.
    #[serde(default)]
    pub web_fetch_enabled: bool,
    /// Let a chat answer search the owner's earlier chats on this node.
    /// Default **false**.
    #[serde(default)]
    pub chat_search_enabled: bool,
    /// Summarise a long chat's turns older than the chat context in the
    /// background, and put that summary before them. Default **false**.
    #[serde(default)]
    pub chat_summary_enabled: bool,
    /// Jarvis's memory of lasting owner facts and the app's Memory page
    /// routes. Default **false**.
    #[serde(default)]
    pub memory_enabled: bool,
    /// Read-only crypto wallets (docs/CRYPTO_WALLETS.md): public balances
    /// and EUR prices, never a key or transaction. Default **false**.
    #[serde(default)]
    pub crypto_wallets_enabled: bool,
    /// JSON-RPC endpoint per EVM chain. Defaults to the keyless PublicNode
    /// endpoint; empty turns the chain off. A provider URL may embed a key,
    /// so these are redacted in `Debug`.
    #[serde(default = "default_crypto_evm_rpc_ethereum_url")]
    pub crypto_evm_rpc_ethereum_url: String,
    #[serde(default = "default_crypto_evm_rpc_base_url")]
    pub crypto_evm_rpc_base_url: String,
    #[serde(default = "default_crypto_evm_rpc_arbitrum_url")]
    pub crypto_evm_rpc_arbitrum_url: String,
    #[serde(default = "default_crypto_evm_rpc_optimism_url")]
    pub crypto_evm_rpc_optimism_url: String,
    #[serde(default = "default_crypto_evm_rpc_polygon_url")]
    pub crypto_evm_rpc_polygon_url: String,
}

/// The directory that holds Core's API socket, created by the Core unit.
pub const API_SOCKET_DIR: &str = "/run/jarvis-core";
/// The production API socket: the deploy assets point Caddy at this path.
pub const API_SOCKET_PATH: &str = "/run/jarvis-core/api.sock";

fn default_bind_addr() -> String {
    "127.0.0.1:8080".to_string()
}

fn default_surreal_namespace() -> String {
    "jarvis".to_string()
}

fn default_surreal_database() -> String {
    "core".to_string()
}

fn default_environment() -> String {
    "development".to_string()
}

fn default_llm_provider() -> String {
    "anthropic".to_string()
}

fn default_jev_model() -> String {
    "jev-latest".to_string()
}

fn default_laya_mode() -> String {
    "off".to_string()
}
fn default_laya_endpoint() -> String {
    "http://jarvis-laya.local/v1/systemone".to_string()
}
fn default_laya_timeout_ms() -> u64 {
    1_500
}
fn default_laya_confidence_threshold() -> f64 {
    0.95
}
fn default_jev_confidence_threshold() -> f64 {
    0.75
}

fn default_anthropic_base_url() -> String {
    "https://api.anthropic.com".to_string()
}

// DEC-001: Claude as the brain. Sonnet balanced, Opus for hard reasoning,
// Haiku for cheap/fast tasks.
fn default_llm_model() -> String {
    "claude-sonnet-5".to_string()
}

fn default_llm_model_hard() -> String {
    "claude-opus-5".to_string()
}

fn default_llm_model_cheap() -> String {
    "claude-haiku-4-5".to_string()
}

fn default_llm_max_tokens() -> u32 {
    1024
}

fn default_ollama_url() -> String {
    "http://localhost:11434".to_string()
}

fn default_ollama_model() -> String {
    "llama3.2".to_string()
}

fn default_llm_model_policy_path() -> String {
    "/etc/jarvis/model-policy/policy.json".to_string()
}

fn default_llm_model_routing_path() -> String {
    "/etc/jarvis/model-policy/routing.json".to_string()
}

fn model_policy_path<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let path = String::deserialize(deserializer)?;
    // Older core.env files explicitly set the former default. Keep that
    // spelling as a configuration alias, never as a stale-file fallback.
    Ok(if path == "/etc/jarvis/model-policy.json" {
        default_llm_model_policy_path()
    } else {
        path
    })
}

fn default_llm_pricing_registry_path() -> String {
    "/etc/jarvis/pricing-registry.json".to_string()
}

fn default_claude_cli_bin() -> String {
    "claude".to_string()
}

fn default_llm_persona_path() -> String {
    "/etc/jarvis/Jarvis.md".to_string()
}

fn default_auth_rate_enroll() -> u32 {
    10
}

fn default_auth_rate_challenge() -> u32 {
    30
}

fn default_auth_rate_login() -> u32 {
    20
}

fn default_auth_login_max_failures() -> u32 {
    5
}

fn default_auth_login_lock_secs() -> u64 {
    300
}

fn default_authenticated_rate() -> u32 {
    300
}

fn default_llm_rate() -> u32 {
    20
}

fn default_claude_code_bin() -> String {
    "claude".to_string()
}

fn default_openai_base_url() -> String {
    "https://api.openai.com/v1".to_string()
}

fn default_openai_model() -> String {
    "gpt-4o".to_string()
}

fn default_openai_model_cheap() -> String {
    "gpt-4o-mini".to_string()
}

fn default_deepseek_base_url() -> String {
    "https://api.deepseek.com/v1".to_string()
}

fn default_deepseek_model() -> String {
    "deepseek-chat".to_string()
}

fn default_deepseek_model_hard() -> String {
    "deepseek-reasoner".to_string()
}

fn default_xai_base_url() -> String {
    "https://api.x.ai/v1".to_string()
}

fn default_zai_base_url() -> String {
    "https://api.z.ai/api/paas/v4".to_string()
}

fn default_openrouter_base_url() -> String {
    "https://openrouter.ai/api/v1".to_string()
}

fn default_huggingface_base_url() -> String {
    "https://router.huggingface.co/v1".to_string()
}

fn default_huggingface_route() -> String {
    "fastest".to_string()
}

fn default_huggingface_route_cheap() -> String {
    "cheapest".to_string()
}

fn default_huggingface_route_hard() -> String {
    "preferred".to_string()
}

fn default_huggingface_catalog_path() -> String {
    "/etc/jarvis/huggingface-catalog.json".to_string()
}

fn default_ibkr_broker_socket() -> String {
    "/run/jarvis-ibkr-broker/broker.sock".to_string()
}

fn default_crypto_evm_rpc_ethereum_url() -> String {
    "https://ethereum-rpc.publicnode.com".to_string()
}

fn default_crypto_evm_rpc_base_url() -> String {
    "https://base-rpc.publicnode.com".to_string()
}

fn default_crypto_evm_rpc_arbitrum_url() -> String {
    "https://arbitrum-one-rpc.publicnode.com".to_string()
}

fn default_crypto_evm_rpc_optimism_url() -> String {
    "https://optimism-rpc.publicnode.com".to_string()
}

fn default_crypto_evm_rpc_polygon_url() -> String {
    "https://polygon-bor-rpc.publicnode.com".to_string()
}

fn default_memecoin_paper_profile_path() -> String {
    "/etc/jarvis/memecoin-paper.json".to_string()
}

fn default_llm_monthly_budget_eur() -> f64 {
    50.0
}

fn default_llm_monthly_soft_budget_eur() -> f64 {
    40.0
}

fn default_llm_request_hard_cap_eur() -> f64 {
    5.0
}

fn default_eur_per_usd() -> f64 {
    0.92
}

/// `<none>` for an empty secret, `<redacted>` otherwise — never the value.
fn redact(secret: &str) -> &'static str {
    if secret.trim().is_empty() {
        "<none>"
    } else {
        "<redacted>"
    }
}

fn default_broker_require_trusted_keys() -> bool {
    true
}

fn default_speech_provider() -> String {
    "stub".to_string()
}

fn default_speech_verify_threshold() -> f32 {
    0.5
}

fn default_speech_whisper_language() -> String {
    "auto".to_string()
}

impl AppConfig {
    /// The field names serde reads, in declaration order. Each is a
    /// `JARVIS_<NAME>` setting once upper-cased. AppConfig has no `flatten`,
    /// so this list is complete.
    pub fn field_names() -> &'static [&'static str] {
        use serde::de::{Error, Visitor};

        struct Capture<'a>(&'a mut &'static [&'static str]);
        impl<'de> serde::Deserializer<'de> for Capture<'_> {
            type Error = serde::de::value::Error;
            fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
                Err(Error::custom("field names only"))
            }
            fn deserialize_struct<V: Visitor<'de>>(
                self,
                _: &'static str,
                fields: &'static [&'static str],
                _: V,
            ) -> Result<V::Value, Self::Error> {
                *self.0 = fields;
                Err(Error::custom("field names only"))
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map enum identifier ignored_any
            }
        }

        let mut fields: &'static [&'static str] = &[];
        let _ = Self::deserialize(Capture(&mut fields));
        fields
    }

    /// Load configuration from `jarvis.toml` (optional) and `JARVIS_` env vars.
    ///
    /// Environment variables take precedence over the file.
    pub fn load() -> Result<Self, figment::Error> {
        let mut config: Self = Figment::new()
            .merge(Toml::file("jarvis.toml"))
            .merge(Env::prefixed("JARVIS_"))
            .extract()?;
        config.environment.make_ascii_lowercase();
        Ok(config)
    }

    /// Parse the opt-in LAN-only bootstrap policy. Supplying only one half is
    /// a configuration error; an absent policy intentionally means that no
    /// first-device bootstrap endpoint is available.
    pub fn bootstrap_enrollment(&self) -> Result<Option<BootstrapEnrollment>, String> {
        let secret = self.bootstrap_secret_sha256.trim();
        let ranges = self.bootstrap_allowed_cidrs.trim();
        if secret.is_empty() && ranges.is_empty() {
            return Ok(None);
        }
        if secret.is_empty() || ranges.is_empty() {
            return Err("JARVIS_BOOTSTRAP_SECRET_SHA256 and JARVIS_BOOTSTRAP_ALLOWED_CIDRS must be configured together".to_string());
        }
        let bytes = hex::decode(secret).map_err(|_| {
            "JARVIS_BOOTSTRAP_SECRET_SHA256 must be 32-byte hex SHA-256".to_string()
        })?;
        let secret_hash: [u8; 32] = bytes.try_into().map_err(|_| {
            "JARVIS_BOOTSTRAP_SECRET_SHA256 must be 32-byte hex SHA-256".to_string()
        })?;
        let allowed_cidrs = ranges
            .split(',')
            .map(str::trim)
            .filter(|cidr| !cidr.is_empty())
            .map(|cidr| {
                cidr.parse()
                    .map_err(|_| format!("invalid bootstrap CIDR: {cidr}"))
            })
            .collect::<Result<Vec<IpNet>, _>>()?;
        if allowed_cidrs.is_empty() {
            return Err("JARVIS_BOOTSTRAP_ALLOWED_CIDRS must not be empty".to_string());
        }
        Ok(Some(BootstrapEnrollment {
            secret_hash,
            allowed_cidrs,
            expires_at: None,
        }))
    }

    /// Validate deployment invariants that must fail closed before the server
    /// opens a socket. Public TLS terminates at Caddy; production Core is never
    /// allowed to become a directly reachable HTTP listener.
    pub fn validate_runtime_security(&self) -> Result<(), String> {
        // An unknown name (a typo such as "prod") would silently disable
        // every production-only check, so only known names start.
        if !matches!(
            self.environment.as_str(),
            "development" | "test" | "production"
        ) {
            return Err("JARVIS_ENVIRONMENT must be development, test, or production".to_string());
        }
        if !matches!(self.laya_mode.as_str(), "off" | "shadow" | "primary") {
            return Err("JARVIS_LAYA_MODE must be off, shadow, or primary".to_string());
        }
        if self.laya_endpoint != "http://jarvis-laya.local/v1/systemone" {
            return Err("Laya endpoint must be the fixed Unix-socket virtual URL".to_string());
        }
        if !(100..=5_000).contains(&self.laya_timeout_ms)
            || !self.laya_confidence_threshold.is_finite()
            || !(0.0..=1.0).contains(&self.laya_confidence_threshold)
            || !self.jev_confidence_threshold.is_finite()
            || !(0.0..=1.0).contains(&self.jev_confidence_threshold)
        {
            return Err("invalid System-1 timeout or confidence threshold".to_string());
        }
        if self.llm_jev_model.is_empty()
            || self.llm_jev_model.len() > 128
            || !self
                .llm_jev_model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:/-".contains(&byte))
        {
            return Err("invalid TypeSafe Jev model alias".to_string());
        }
        if self.environment.eq_ignore_ascii_case("production") {
            if self.dev_enrollment {
                return Err("JARVIS_DEV_ENROLLMENT must not be enabled in production".to_string());
            }
            let bind_addr: SocketAddr = self
                .bind_addr
                .parse()
                .map_err(|_| "JARVIS_BIND_ADDR must be an IP socket address in production")?;
            if !bind_addr.ip().is_loopback() {
                return Err(
                    "production JARVIS_BIND_ADDR must use a loopback address; expose HTTPS only through Caddy"
                        .to_string(),
                );
            }
            // Any other name would pass readiness while Caddy gets no API.
            if self.api_unix_socket != API_SOCKET_PATH {
                return Err(format!(
                    "production requires JARVIS_API_UNIX_SOCKET={API_SOCKET_PATH}; Caddy reaches the API only through it"
                ));
            }
        }

        if !self.api_unix_socket.is_empty()
            && Path::new(&self.api_unix_socket).parent() != Some(Path::new(API_SOCKET_DIR))
        {
            return Err(format!(
                "JARVIS_API_UNIX_SOCKET must name a socket directly inside {API_SOCKET_DIR}"
            ));
        }

        if !self.public_hostname.is_empty()
            && (!self.public_hostname.is_ascii()
                || self.public_hostname.contains(['/', ':', '@', ' ']))
        {
            return Err("JARVIS_PUBLIC_HOSTNAME must be a bare DNS hostname".to_string());
        }
        for route in [
            &self.llm_huggingface_route,
            &self.llm_huggingface_route_cheap,
            &self.llm_huggingface_route_hard,
        ] {
            if !matches!(
                route.as_str(),
                "auto" | "fastest" | "cheapest" | "preferred"
            ) && (route.is_empty()
                || route.len() > 64
                || !route.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'-'
                        || byte == b'_'
                }))
            {
                return Err("invalid Hugging Face inference provider route".to_string());
            }
        }
        Ok(())
    }
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("bind_addr", &self.bind_addr)
            .field("surreal_endpoint", &self.surreal_endpoint)
            .field("surreal_namespace", &self.surreal_namespace)
            .field("surreal_database", &self.surreal_database)
            .field("surreal_username", &self.surreal_username)
            .field("surreal_password", &redact(&self.surreal_password))
            .field("log_json", &self.log_json)
            .field("environment", &self.environment)
            .field("dev_enrollment", &self.dev_enrollment)
            .field("public_hostname", &self.public_hostname)
            .field("llm_provider", &self.llm_provider)
            .field("llm_jev_api_key", &redact(&self.llm_jev_api_key))
            .field("llm_jev_model", &self.llm_jev_model)
            .field("laya_mode", &self.laya_mode)
            .field("laya_endpoint", &self.laya_endpoint)
            .field("laya_timeout_ms", &self.laya_timeout_ms)
            .field("laya_confidence_threshold", &self.laya_confidence_threshold)
            .field("jev_confidence_threshold", &self.jev_confidence_threshold)
            .field(
                "llm_api_key",
                &if self.llm_api_key.is_empty() {
                    "<none>"
                } else {
                    "<redacted>"
                },
            )
            .field("llm_anthropic_base_url", &self.llm_anthropic_base_url)
            .field("llm_model", &self.llm_model)
            .field("llm_model_hard", &self.llm_model_hard)
            .field("llm_model_cheap", &self.llm_model_cheap)
            .field("llm_max_tokens", &self.llm_max_tokens)
            .field("llm_ollama_url", &self.llm_ollama_url)
            .field("llm_ollama_model", &self.llm_ollama_model)
            .field("llm_model_policy_path", &self.llm_model_policy_path)
            .field("llm_model_routing_path", &self.llm_model_routing_path)
            .field("llm_pricing_registry_path", &self.llm_pricing_registry_path)
            .field("privileged_broker_socket", &self.privileged_broker_socket)
            .field("codex_broker_socket", &self.codex_broker_socket)
            .field(
                "broker_require_trusted_keys",
                &self.broker_require_trusted_keys,
            )
            .field("llm_claude_cli_bin", &self.llm_claude_cli_bin)
            .field("llm_persona_path", &self.llm_persona_path)
            .field("llm_openai_api_key", &redact(&self.llm_openai_api_key))
            .field("llm_openai_base_url", &self.llm_openai_base_url)
            .field("llm_openai_model", &self.llm_openai_model)
            .field("llm_deepseek_api_key", &redact(&self.llm_deepseek_api_key))
            .field("llm_deepseek_base_url", &self.llm_deepseek_base_url)
            .field("llm_deepseek_model", &self.llm_deepseek_model)
            .field("llm_xai_api_key", &redact(&self.llm_xai_api_key))
            .field("llm_xai_base_url", &self.llm_xai_base_url)
            .field("llm_xai_model", &self.llm_xai_model)
            .field("llm_zai_api_key", &redact(&self.llm_zai_api_key))
            .field("llm_zai_base_url", &self.llm_zai_base_url)
            .field("llm_zai_model", &self.llm_zai_model)
            .field(
                "llm_ollama_cloud_api_key",
                &redact(&self.llm_ollama_cloud_api_key),
            )
            .field("llm_ollama_cloud_base_url", &self.llm_ollama_cloud_base_url)
            .field("llm_ollama_cloud_model", &self.llm_ollama_cloud_model)
            .field(
                "llm_openrouter_api_key",
                &redact(&self.llm_openrouter_api_key),
            )
            .field("llm_openrouter_base_url", &self.llm_openrouter_base_url)
            .field("llm_openrouter_model", &self.llm_openrouter_model)
            .field(
                "llm_huggingface_api_key",
                &redact(&self.llm_huggingface_api_key),
            )
            .field("llm_huggingface_base_url", &self.llm_huggingface_base_url)
            .field("llm_huggingface_model", &self.llm_huggingface_model)
            .field("llm_huggingface_route", &self.llm_huggingface_route)
            .field(
                "llm_huggingface_catalog_path",
                &self.llm_huggingface_catalog_path,
            )
            .field("llm_monthly_budget_eur", &self.llm_monthly_budget_eur)
            .field(
                "llm_monthly_soft_budget_eur",
                &self.llm_monthly_soft_budget_eur,
            )
            .field("llm_request_hard_cap_eur", &self.llm_request_hard_cap_eur)
            .field("llm_eur_per_usd", &self.llm_eur_per_usd)
            .field("speech_provider", &self.speech_provider)
            .field("speech_verify_threshold", &self.speech_verify_threshold)
            .field("speech_whisper_model", &self.speech_whisper_model)
            .field("speech_whisper_language", &self.speech_whisper_language)
            .field("agent_enabled", &self.agent_enabled)
            .field("agent_workspace_root", &self.agent_workspace_root)
            .field("agent_claude_code_enabled", &self.agent_claude_code_enabled)
            .field("agent_claude_code_bin", &self.agent_claude_code_bin)
            .field("agent_claude_code_model", &self.agent_claude_code_model)
            .field(
                "authenticated_rate_per_min",
                &self.authenticated_rate_per_min,
            )
            .field("llm_rate_per_min", &self.llm_rate_per_min)
            .field("api_unix_socket", &self.api_unix_socket)
            .field(
                "bootstrap_secret_sha256",
                &redact(&self.bootstrap_secret_sha256),
            )
            .field("bootstrap_allowed_cidrs", &self.bootstrap_allowed_cidrs)
            .field("memecoin_paper_enabled", &self.memecoin_paper_enabled)
            .field(
                "memecoin_paper_profile_path",
                &self.memecoin_paper_profile_path,
            )
            .field(
                "memecoin_paper_resume_paused_at",
                &self.memecoin_paper_resume_paused_at,
            )
            .field(
                "market_solana_rpc_a_url",
                &redact(&self.market_solana_rpc_a_url),
            )
            .field(
                "market_solana_rpc_b_url",
                &redact(&self.market_solana_rpc_b_url),
            )
            .field(
                "market_jupiter_api_key",
                &redact(&self.market_jupiter_api_key),
            )
            .field(
                "ibkr_portfolio_sync_enabled",
                &self.ibkr_portfolio_sync_enabled,
            )
            .field("ibkr_broker_socket", &self.ibkr_broker_socket)
            .field("signal_ingest_socket", &self.signal_ingest_socket)
            .field("copier_broker_socket", &self.copier_broker_socket)
            .field("web_fetch_enabled", &self.web_fetch_enabled)
            .field("chat_search_enabled", &self.chat_search_enabled)
            .field("chat_summary_enabled", &self.chat_summary_enabled)
            .field("memory_enabled", &self.memory_enabled)
            .field("crypto_wallets_enabled", &self.crypto_wallets_enabled)
            .field(
                "crypto_evm_rpc_ethereum_url",
                &redact(&self.crypto_evm_rpc_ethereum_url),
            )
            .field(
                "crypto_evm_rpc_base_url",
                &redact(&self.crypto_evm_rpc_base_url),
            )
            .field(
                "crypto_evm_rpc_arbitrum_url",
                &redact(&self.crypto_evm_rpc_arbitrum_url),
            )
            .field(
                "crypto_evm_rpc_optimism_url",
                &redact(&self.crypto_evm_rpc_optimism_url),
            )
            .field(
                "crypto_evm_rpc_polygon_url",
                &redact(&self.crypto_evm_rpc_polygon_url),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn legacy_policy_setting_maps_to_directory_without_file_fallback() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            #[serde(
                default = "super::default_llm_model_policy_path",
                deserialize_with = "super::model_policy_path"
            )]
            path: String,
        }
        let legacy: Fixture =
            serde_json::from_str(r#"{"path":"/etc/jarvis/model-policy.json"}"#).unwrap();
        let default: Fixture = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.path, "/etc/jarvis/model-policy/policy.json");
        assert_eq!(legacy.path, default.path);
        let custom: Fixture =
            serde_json::from_str(r#"{"path":"/tmp/fixture-policy.json"}"#).unwrap();
        assert_eq!(custom.path, "/tmp/fixture-policy.json");
    }
    use super::*;

    #[test]
    fn field_names_lists_every_setting() {
        let names = super::AppConfig::field_names();
        assert_eq!(names.first(), Some(&"bind_addr"));
        assert_eq!(names.last(), Some(&"crypto_evm_rpc_polygon_url"));
        assert!(names.contains(&"surreal_password"));
    }

    #[test]
    fn debug_redacts_the_database_password() {
        let cfg = AppConfig {
            bind_addr: "127.0.0.1:8080".to_string(),
            surreal_endpoint: "127.0.0.1:8000".to_string(),
            surreal_namespace: "jarvis".to_string(),
            surreal_database: "core".to_string(),
            surreal_username: "core".to_string(),
            surreal_password: "supersecret".to_string(),
            log_json: false,
            environment: "test".to_string(),
            dev_enrollment: false,
            public_hostname: String::new(),
            llm_provider: "anthropic".to_string(),
            llm_api_key: "sk-ant-supersecretkey".to_string(),
            llm_jev_api_key: "jev-supersecret".to_string(),
            llm_jev_model: default_jev_model(),
            laya_mode: default_laya_mode(),
            laya_endpoint: default_laya_endpoint(),
            laya_timeout_ms: default_laya_timeout_ms(),
            laya_confidence_threshold: default_laya_confidence_threshold(),
            jev_confidence_threshold: default_jev_confidence_threshold(),
            llm_anthropic_base_url: "https://api.anthropic.com".to_string(),
            llm_model: "claude-sonnet-5".to_string(),
            llm_model_hard: "claude-opus-5".to_string(),
            llm_model_cheap: "claude-haiku-4-5".to_string(),
            llm_max_tokens: 1024,
            llm_ollama_url: "http://localhost:11434".to_string(),
            llm_ollama_model: "llama3.2".to_string(),
            llm_model_policy_path: "/etc/jarvis/model-policy.json".to_string(),
            llm_model_routing_path: default_llm_model_routing_path(),
            llm_pricing_registry_path: "/etc/jarvis/pricing-registry.json".to_string(),
            privileged_broker_socket: String::new(),
            codex_broker_socket: String::new(),
            broker_require_trusted_keys: true,
            llm_claude_cli_bin: "claude".to_string(),
            llm_persona_path: "/etc/jarvis/Jarvis.md".to_string(),
            llm_openai_api_key: "sk-openai-supersecret".to_string(),
            llm_openai_base_url: "https://api.openai.com/v1".to_string(),
            llm_openai_model: "gpt-4o".to_string(),
            llm_openai_model_hard: "gpt-4o".to_string(),
            llm_openai_model_cheap: "gpt-4o-mini".to_string(),
            llm_deepseek_api_key: "sk-deepseek-supersecret".to_string(),
            llm_deepseek_base_url: "https://api.deepseek.com/v1".to_string(),
            llm_deepseek_model: "deepseek-chat".to_string(),
            llm_deepseek_model_hard: "deepseek-reasoner".to_string(),
            llm_deepseek_model_cheap: "deepseek-chat".to_string(),
            llm_xai_api_key: "xai-supersecret".to_string(),
            llm_xai_base_url: "https://api.x.ai/v1".to_string(),
            llm_xai_model: String::new(),
            llm_xai_model_hard: String::new(),
            llm_xai_model_cheap: String::new(),
            llm_zai_api_key: "zai-supersecret".to_string(),
            llm_zai_base_url: "https://api.z.ai/api/paas/v4".to_string(),
            llm_zai_model: String::new(),
            llm_zai_model_hard: String::new(),
            llm_zai_model_cheap: String::new(),
            llm_ollama_cloud_api_key: "ollama-supersecret".to_string(),
            llm_ollama_cloud_base_url: String::new(),
            llm_ollama_cloud_model: String::new(),
            llm_ollama_cloud_model_hard: String::new(),
            llm_ollama_cloud_model_cheap: String::new(),
            llm_openrouter_api_key: "openrouter-supersecret".to_string(),
            llm_openrouter_base_url: default_openrouter_base_url(),
            llm_openrouter_model: String::new(),
            llm_openrouter_model_hard: String::new(),
            llm_openrouter_model_cheap: String::new(),
            llm_huggingface_api_key: "hf-supersecret".to_string(),
            llm_huggingface_base_url: default_huggingface_base_url(),
            llm_huggingface_model: String::new(),
            llm_huggingface_model_hard: String::new(),
            llm_huggingface_model_cheap: String::new(),
            llm_huggingface_route: default_huggingface_route(),
            llm_huggingface_route_cheap: default_huggingface_route_cheap(),
            llm_huggingface_route_hard: default_huggingface_route_hard(),
            llm_huggingface_catalog_path: default_huggingface_catalog_path(),
            llm_monthly_budget_eur: 50.0,
            llm_monthly_soft_budget_eur: 40.0,
            llm_request_hard_cap_eur: 5.0,
            llm_eur_per_usd: 0.92,
            speech_provider: "stub".to_string(),
            speech_verify_threshold: 0.5,
            speech_whisper_model: None,
            speech_whisper_language: "auto".to_string(),
            agent_enabled: false,
            agent_workspace_root: String::new(),
            agent_claude_code_enabled: false,
            agent_claude_code_bin: "claude".to_string(),
            agent_claude_code_model: String::new(),
            auth_rate_enroll_per_min: 10,
            auth_rate_challenge_per_min: 30,
            auth_rate_login_per_min: 20,
            auth_login_max_failures: 5,
            auth_login_lock_secs: 300,
            authenticated_rate_per_min: 300,
            llm_rate_per_min: 20,
            api_unix_socket: String::new(),
            bootstrap_secret_sha256: String::new(),
            bootstrap_allowed_cidrs: String::new(),
            memecoin_paper_enabled: false,
            memecoin_paper_profile_path: default_memecoin_paper_profile_path(),
            memecoin_paper_resume_paused_at: String::new(),
            market_solana_rpc_a_url: "https://rpc-a.example/?api-key=rpc-supersecret".to_string(),
            market_solana_rpc_b_url: String::new(),
            market_jupiter_api_key: "jupiter-supersecret".to_string(),
            ibkr_portfolio_sync_enabled: false,
            ibkr_broker_socket: default_ibkr_broker_socket(),
            signal_ingest_socket: String::new(),
            copier_broker_socket: String::new(),
            web_fetch_enabled: false,
            chat_search_enabled: false,
            chat_summary_enabled: false,
            memory_enabled: false,
            crypto_wallets_enabled: false,
            crypto_evm_rpc_ethereum_url: "https://ethereum-rpc.publicnode.com/?key=rpc-supersecret"
                .to_string(),
            crypto_evm_rpc_base_url: "https://base-rpc.publicnode.com/?key=rpc-supersecret"
                .to_string(),
            crypto_evm_rpc_arbitrum_url:
                "https://arbitrum-one-rpc.publicnode.com/?key=rpc-supersecret".to_string(),
            crypto_evm_rpc_optimism_url: "https://optimism-rpc.publicnode.com/?key=rpc-supersecret"
                .to_string(),
            crypto_evm_rpc_polygon_url:
                "https://polygon-bor-rpc.publicnode.com/?key=rpc-supersecret".to_string(),
        };

        let rendered = format!("{cfg:?}");

        assert!(
            !rendered.contains("supersecret"),
            "secret leaked into Debug output: {rendered}"
        );
        assert!(
            !rendered.contains("sk-ant-supersecretkey"),
            "llm_api_key secret leaked into Debug output: {rendered}"
        );
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn env_overrides_are_applied() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("JARVIS_SURREAL_ENDPOINT", "127.0.0.1:8000");
            jail.set_env("JARVIS_SURREAL_USERNAME", "core");
            jail.set_env("JARVIS_SURREAL_PASSWORD", "test-password");
            jail.set_env("JARVIS_BIND_ADDR", "127.0.0.1:9999");
            jail.set_env("JARVIS_LOG_JSON", "true");
            jail.set_env("JARVIS_LLM_HUGGINGFACE_API_KEY", "hf-fixture-secret");
            jail.set_env("JARVIS_LLM_JEV_API_KEY", "jev-fixture-secret");
            jail.set_env("JARVIS_LLM_HUGGINGFACE_ROUTE", "groq");

            let cfg = AppConfig::load()?;
            assert_eq!(cfg.bind_addr, "127.0.0.1:9999");
            assert_eq!(cfg.surreal_endpoint, "127.0.0.1:8000");
            assert!(cfg.log_json);
            assert_eq!(cfg.llm_huggingface_api_key, "hf-fixture-secret");
            assert_eq!(cfg.llm_jev_api_key, "jev-fixture-secret");
            assert_eq!(cfg.llm_jev_model, "jev-latest");
            assert_eq!(
                cfg.llm_huggingface_base_url,
                "https://router.huggingface.co/v1"
            );
            assert_eq!(cfg.llm_huggingface_route, "groq");
            assert_eq!(cfg.environment, "development"); // default
            assert!(!cfg.memecoin_paper_enabled); // off unless deliberately enabled
            assert!(!cfg.ibkr_portfolio_sync_enabled);
            assert!(cfg.signal_ingest_socket.is_empty());
            assert!(cfg.copier_broker_socket.is_empty());
            assert!(!cfg.web_fetch_enabled);
            assert!(!cfg.chat_search_enabled);
            assert!(!cfg.chat_summary_enabled);
            assert!(!cfg.memory_enabled);
            assert!(!cfg.crypto_wallets_enabled);
            assert_eq!(
                cfg.crypto_evm_rpc_polygon_url,
                "https://polygon-bor-rpc.publicnode.com"
            );
            assert_eq!(
                cfg.ibkr_broker_socket,
                "/run/jarvis-ibkr-broker/broker.sock"
            );
            Ok(())
        });
    }

    #[test]
    fn bootstrap_policy_requires_both_inputs_and_limits_to_configured_lan() {
        let mut cfg = AppConfig {
            bind_addr: "127.0.0.1:8080".to_string(),
            surreal_endpoint: "127.0.0.1:8000".to_string(),
            surreal_namespace: "jarvis".to_string(),
            surreal_database: "core".to_string(),
            surreal_username: "core".to_string(),
            surreal_password: "x".to_string(),
            log_json: false,
            environment: "production".to_string(),
            dev_enrollment: false,
            public_hostname: String::new(),
            llm_provider: String::new(),
            llm_api_key: String::new(),
            llm_jev_api_key: String::new(),
            llm_jev_model: default_jev_model(),
            laya_mode: default_laya_mode(),
            laya_endpoint: default_laya_endpoint(),
            laya_timeout_ms: default_laya_timeout_ms(),
            laya_confidence_threshold: default_laya_confidence_threshold(),
            jev_confidence_threshold: default_jev_confidence_threshold(),
            llm_anthropic_base_url: String::new(),
            llm_model: String::new(),
            llm_model_hard: String::new(),
            llm_model_cheap: String::new(),
            llm_max_tokens: 1,
            llm_ollama_url: String::new(),
            llm_ollama_model: String::new(),
            llm_model_policy_path: String::new(),
            llm_model_routing_path: String::new(),
            llm_pricing_registry_path: String::new(),
            privileged_broker_socket: String::new(),
            codex_broker_socket: String::new(),
            broker_require_trusted_keys: true,
            llm_claude_cli_bin: String::new(),
            llm_persona_path: String::new(),
            llm_openai_api_key: String::new(),
            llm_openai_base_url: String::new(),
            llm_openai_model: String::new(),
            llm_openai_model_hard: String::new(),
            llm_openai_model_cheap: String::new(),
            llm_deepseek_api_key: String::new(),
            llm_deepseek_base_url: String::new(),
            llm_deepseek_model: String::new(),
            llm_deepseek_model_hard: String::new(),
            llm_deepseek_model_cheap: String::new(),
            llm_xai_api_key: String::new(),
            llm_xai_base_url: String::new(),
            llm_xai_model: String::new(),
            llm_xai_model_hard: String::new(),
            llm_xai_model_cheap: String::new(),
            llm_zai_api_key: String::new(),
            llm_zai_base_url: String::new(),
            llm_zai_model: String::new(),
            llm_zai_model_hard: String::new(),
            llm_zai_model_cheap: String::new(),
            llm_ollama_cloud_api_key: String::new(),
            llm_ollama_cloud_base_url: String::new(),
            llm_ollama_cloud_model: String::new(),
            llm_ollama_cloud_model_hard: String::new(),
            llm_ollama_cloud_model_cheap: String::new(),
            llm_openrouter_api_key: String::new(),
            llm_openrouter_base_url: String::new(),
            llm_openrouter_model: String::new(),
            llm_openrouter_model_hard: String::new(),
            llm_openrouter_model_cheap: String::new(),
            llm_huggingface_api_key: String::new(),
            llm_huggingface_base_url: default_huggingface_base_url(),
            llm_huggingface_model: String::new(),
            llm_huggingface_model_hard: String::new(),
            llm_huggingface_model_cheap: String::new(),
            llm_huggingface_route: default_huggingface_route(),
            llm_huggingface_route_cheap: default_huggingface_route_cheap(),
            llm_huggingface_route_hard: default_huggingface_route_hard(),
            llm_huggingface_catalog_path: default_huggingface_catalog_path(),
            llm_monthly_budget_eur: 0.0,
            llm_monthly_soft_budget_eur: 0.0,
            llm_request_hard_cap_eur: 0.0,
            llm_eur_per_usd: 0.0,
            speech_provider: String::new(),
            speech_verify_threshold: 0.0,
            speech_whisper_model: None,
            speech_whisper_language: String::new(),
            agent_enabled: false,
            agent_workspace_root: String::new(),
            agent_claude_code_enabled: false,
            agent_claude_code_bin: String::new(),
            agent_claude_code_model: String::new(),
            auth_rate_enroll_per_min: 1,
            auth_rate_challenge_per_min: 1,
            auth_rate_login_per_min: 1,
            auth_login_max_failures: 1,
            auth_login_lock_secs: 1,
            authenticated_rate_per_min: 1,
            llm_rate_per_min: 1,
            api_unix_socket: String::new(),
            bootstrap_secret_sha256: "00".repeat(32),
            bootstrap_allowed_cidrs: String::new(),
            memecoin_paper_enabled: false,
            memecoin_paper_profile_path: default_memecoin_paper_profile_path(),
            memecoin_paper_resume_paused_at: String::new(),
            market_solana_rpc_a_url: "https://rpc-a.example/?api-key=rpc-supersecret".to_string(),
            market_solana_rpc_b_url: String::new(),
            market_jupiter_api_key: "jupiter-supersecret".to_string(),
            ibkr_portfolio_sync_enabled: false,
            ibkr_broker_socket: default_ibkr_broker_socket(),
            signal_ingest_socket: String::new(),
            copier_broker_socket: String::new(),
            web_fetch_enabled: false,
            chat_search_enabled: false,
            chat_summary_enabled: false,
            memory_enabled: false,
            crypto_wallets_enabled: false,
            crypto_evm_rpc_ethereum_url: "https://ethereum-rpc.publicnode.com/?key=rpc-supersecret"
                .to_string(),
            crypto_evm_rpc_base_url: "https://base-rpc.publicnode.com/?key=rpc-supersecret"
                .to_string(),
            crypto_evm_rpc_arbitrum_url:
                "https://arbitrum-one-rpc.publicnode.com/?key=rpc-supersecret".to_string(),
            crypto_evm_rpc_optimism_url: "https://optimism-rpc.publicnode.com/?key=rpc-supersecret"
                .to_string(),
            crypto_evm_rpc_polygon_url:
                "https://polygon-bor-rpc.publicnode.com/?key=rpc-supersecret".to_string(),
        };
        assert!(cfg.bootstrap_enrollment().is_err());
        cfg.bootstrap_allowed_cidrs = "192.168.10.0/24".to_string();
        let policy = cfg.bootstrap_enrollment().unwrap().unwrap();
        assert!(policy.allows("192.168.10.8".parse().unwrap()));
        assert!(!policy.allows("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn brokers_require_trusted_keys_unless_explicitly_disabled() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("JARVIS_SURREAL_ENDPOINT", "127.0.0.1:8000");
            jail.set_env("JARVIS_SURREAL_USERNAME", "core");
            jail.set_env("JARVIS_SURREAL_PASSWORD", "test-password");
            assert!(AppConfig::load()?.broker_require_trusted_keys);
            jail.set_env("JARVIS_BROKER_REQUIRE_TRUSTED_KEYS", "false");
            assert!(!AppConfig::load()?.broker_require_trusted_keys);
            jail.set_env("JARVIS_BROKER_REQUIRE_TRUSTED_KEYS", "maybe");
            assert!(AppConfig::load().is_err());
            Ok(())
        });
    }

    #[test]
    fn production_requires_a_loopback_listener() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("JARVIS_SURREAL_ENDPOINT", "127.0.0.1:8000");
            jail.set_env("JARVIS_SURREAL_USERNAME", "core");
            jail.set_env("JARVIS_SURREAL_PASSWORD", "test-password");
            jail.set_env("JARVIS_ENVIRONMENT", "production");
            jail.set_env("JARVIS_BIND_ADDR", "0.0.0.0:8080");
            assert!(AppConfig::load()?.validate_runtime_security().is_err());

            jail.set_env("JARVIS_BIND_ADDR", "127.0.0.1:8080");
            // Without the API socket Caddy has no way in, so Core refuses.
            assert!(AppConfig::load()?.validate_runtime_security().is_err());
            jail.set_env("JARVIS_API_UNIX_SOCKET", "");
            assert!(AppConfig::load()?.validate_runtime_security().is_err());

            for outside in [
                "/run/jarvis-core/other.sock",
                "run/jarvis-core/api.sock",
                "/tmp/api.sock",
                "/run/jarvis-core/../api.sock",
                "/run/jarvis-core/sub/api.sock",
                "/run/jarvis-core",
            ] {
                jail.set_env("JARVIS_API_UNIX_SOCKET", outside);
                assert!(AppConfig::load()?.validate_runtime_security().is_err());
            }
            jail.set_env("JARVIS_API_UNIX_SOCKET", "/run/jarvis-core/api.sock");
            assert!(AppConfig::load()?.validate_runtime_security().is_ok());

            // Leftover lines for the removed proxy-trust settings are ignored.
            jail.set_env("JARVIS_TRUSTED_PROXY_HOPS", "1");
            jail.set_env("JARVIS_TRUSTED_PROXY_IPS", "127.0.0.1");
            assert!(AppConfig::load()?.validate_runtime_security().is_ok());
            Ok(())
        });
    }

    #[test]
    fn environment_is_case_insensitive_and_dev_enrollment_never_runs_in_production() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("JARVIS_SURREAL_ENDPOINT", "127.0.0.1:8000");
            jail.set_env("JARVIS_SURREAL_USERNAME", "core");
            jail.set_env("JARVIS_SURREAL_PASSWORD", "test-password");
            jail.set_env("JARVIS_BIND_ADDR", "127.0.0.1:8080");
            jail.set_env("JARVIS_API_UNIX_SOCKET", "/run/jarvis-core/api.sock");
            jail.set_env("JARVIS_ENVIRONMENT", "Production");
            let cfg = AppConfig::load()?;
            assert_eq!(cfg.environment, "production");
            assert!(!cfg.dev_enrollment);
            assert!(cfg.validate_runtime_security().is_ok());

            jail.set_env("JARVIS_DEV_ENROLLMENT", "true");
            assert!(AppConfig::load()?.validate_runtime_security().is_err());

            jail.set_env("JARVIS_ENVIRONMENT", "development");
            assert!(AppConfig::load()?.dev_enrollment);

            jail.set_env("JARVIS_DEV_ENROLLMENT", "false");
            for unknown in ["prod", "staging"] {
                jail.set_env("JARVIS_ENVIRONMENT", unknown);
                assert!(
                    AppConfig::load()?.validate_runtime_security().is_err(),
                    "{unknown}"
                );
            }
            Ok(())
        });
    }

    #[test]
    fn laya_is_off_by_default_and_cannot_point_at_remote_or_unbounded_runtime() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("JARVIS_SURREAL_ENDPOINT", "127.0.0.1:8000");
            jail.set_env("JARVIS_SURREAL_USERNAME", "core");
            jail.set_env("JARVIS_SURREAL_PASSWORD", "test-password");
            let cfg = AppConfig::load()?;
            assert_eq!(cfg.laya_mode, "off");
            assert!(cfg.validate_runtime_security().is_ok());
            jail.set_env("JARVIS_LAYA_MODE", "shadow");
            assert!(AppConfig::load()?.validate_runtime_security().is_ok());
            jail.set_env(
                "JARVIS_LAYA_ENDPOINT",
                "http://192.0.2.10:8091/v1/systemone",
            );
            assert!(AppConfig::load()?.validate_runtime_security().is_err());
            jail.set_env(
                "JARVIS_LAYA_ENDPOINT",
                "http://jarvis-laya.local/v1/systemone",
            );
            jail.set_env("JARVIS_LAYA_TIMEOUT_MS", "60000");
            assert!(AppConfig::load()?.validate_runtime_security().is_err());
            jail.set_env("JARVIS_LAYA_TIMEOUT_MS", "1500");
            jail.set_env("JARVIS_LAYA_CONFIDENCE_THRESHOLD", "-0.2");
            assert!(AppConfig::load()?.validate_runtime_security().is_err());
            Ok(())
        });
    }
}
