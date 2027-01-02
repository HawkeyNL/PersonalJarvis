//! Jarvis API / BFF — process entrypoint.
//!
//! Loads config, opens SurrealDB, applies the versioned baseline, and serves the
//! router from `jarvis_api::build_router`.

use std::fs;
use std::future::IntoFuture;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock};

use jarvis_api::{build_router, build_tcp_router, AppState, BrainAvailability};
use jarvis_config::AppConfig;

/// `Some(trimmed)` for a non-empty secret, `None` otherwise — so an unset key
/// disables its backend instead of building a provider that always 401s.
fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn load_huggingface_catalog(
    path: &str,
    enforce_production_boundary: bool,
) -> Result<jarvis_llm::HuggingFaceCatalog, String> {
    if enforce_production_boundary {
        let path = Path::new(path);
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("Hugging Face catalog is unavailable: {error}"))?;
        let parent = path
            .parent()
            .ok_or_else(|| "Hugging Face catalog has no trusted parent".to_string())?;
        let parent_metadata = fs::symlink_metadata(parent)
            .map_err(|error| format!("Hugging Face catalog parent is unavailable: {error}"))?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || metadata.uid() != 0
            || metadata.gid() != parent_metadata.gid()
            || metadata.permissions().mode() & 0o777 != 0o640
        {
            return Err("Hugging Face catalog permissions are unsafe".into());
        }
    }
    jarvis_llm::HuggingFaceCatalog::load(path)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // A production service reads only its root-managed EnvironmentFile. Loading
    // a nearby `.env` there would turn a release-directory file into a secret
    // source. Development may still use the convenient local file.
    let mut config = AppConfig::load()?;
    if !config.environment.eq_ignore_ascii_case("production") {
        let _ = dotenvy::dotenv();
        config = AppConfig::load()?;
    }
    config
        .validate_runtime_security()
        .map_err(anyhow::Error::msg)?;
    jarvis_observability::init(config.log_json);

    // Load Jarvis' protected identity (/etc/jarvis/Jarvis.md) as the system
    // prompt: the single source of truth for "what Jarvis is". Production
    // refuses to start without a valid persona, before touching the database;
    // development falls back to a built-in one.
    let jarvis_system = jarvis_api::startup_persona(
        Path::new(&config.llm_persona_path),
        config.environment.eq_ignore_ascii_case("production"),
    )
    .map_err(anyhow::Error::msg)?;

    // `config`'s Debug impl redacts database credentials, so this is safe to log.
    tracing::info!(?config, "starting jarvis-api");

    // Core requires an authenticated, private SurrealDB connection. It never
    // receives a root credential and refuses startup if the schema is unknown.
    let db = jarvis_store::connect(
        &config.surreal_endpoint,
        &config.surreal_namespace,
        &config.surreal_database,
        &config.surreal_username,
        &config.surreal_password,
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    tracing::info!("SurrealDB schema verified");

    // Server-side speech (STT + speaker verification). `stub` by default; set
    // provider to `whisper` (with --features speech-whisper) for real STT.
    let speech = jarvis_speech::build_engine(&jarvis_speech::EngineConfig {
        provider: config.speech_provider.clone(),
        whisper_model: config.speech_whisper_model.clone(),
        whisper_language: config.speech_whisper_language.clone(),
    });
    tracing::info!(speech = %speech.label(), "speech engine configured");

    let mut model_policy = match jarvis_llm::ModelAccessPolicy::load(&config.llm_model_policy_path)
    {
        Ok(policy) => policy,
        Err(error) => {
            tracing::warn!(path = %config.llm_model_policy_path, %error, "model access policy unavailable; remote models disabled");
            jarvis_llm::ModelAccessPolicy::deny_by_default()
        }
    };
    let hf_catalog = load_huggingface_catalog(
        &config.llm_huggingface_catalog_path,
        config.environment.eq_ignore_ascii_case("production"),
    )
    .map_err(|error| {
        tracing::info!(%error, "Hugging Face catalog unavailable");
        error
    })
    .ok();
    let unavailable_hf_routes: Vec<String> = model_policy
        .models
        .iter()
        .filter(|entry| entry.provider == "huggingface")
        .filter(|entry| {
            let routes = entry.route.as_deref().map_or(
                vec![
                    config.llm_huggingface_route.as_str(),
                    config.llm_huggingface_route_cheap.as_str(),
                    config.llm_huggingface_route_hard.as_str(),
                ],
                |route| vec![route],
            );
            routes.iter().any(|route| {
                !matches!(*route, "auto" | "fastest" | "cheapest" | "preferred")
                    && !hf_catalog
                        .as_ref()
                        .is_some_and(|catalog| catalog.route_available(&entry.model, route))
            })
        })
        .map(|entry| entry.model.clone())
        .collect();
    for entry in model_policy
        .models
        .iter_mut()
        .filter(|entry| entry.provider == "huggingface" && entry.enabled)
    {
        let route = entry
            .route
            .as_deref()
            .unwrap_or(&config.llm_huggingface_route);
        if !matches!(route, "auto" | "fastest" | "cheapest" | "preferred")
            && !hf_catalog
                .as_ref()
                .is_some_and(|catalog| catalog.route_available(&entry.model, route))
        {
            tracing::warn!(model = %entry.model, requested_hf_route = %route, "disabled unavailable explicit Hugging Face route");
            entry.enabled = false;
        }
    }

    // Resource/agent registry — Jarvis' "instant memory" of brains + host
    // (ADR-027). Collected first so the router can consult live availability
    // through it; `active_brain` is filled in once the brain is wired.
    let mut registry_input = jarvis_registry::CollectInput {
        llm_provider: config.llm_provider.clone(),
        claude_cli_bin: config.llm_claude_cli_bin.clone(),
        has_api_key: !config.llm_api_key.trim().is_empty(),
        anthropic_model: config.llm_model.clone(),
        anthropic_model_hard: config.llm_model_hard.clone(),
        anthropic_model_cheap: config.llm_model_cheap.clone(),
        ollama_model: config.llm_ollama_model.clone(),
        has_openai_key: !config.llm_openai_api_key.trim().is_empty(),
        openai_model: config.llm_openai_model.clone(),
        openai_model_hard: config.llm_openai_model_hard.clone(),
        openai_model_cheap: config.llm_openai_model_cheap.clone(),
        has_deepseek_key: !config.llm_deepseek_api_key.trim().is_empty(),
        deepseek_model: config.llm_deepseek_model.clone(),
        deepseek_model_hard: config.llm_deepseek_model_hard.clone(),
        deepseek_model_cheap: config.llm_deepseek_model_cheap.clone(),
        has_xai_key: !config.llm_xai_api_key.trim().is_empty(),
        xai_model: config.llm_xai_model.clone(),
        xai_model_hard: config.llm_xai_model_hard.clone(),
        xai_model_cheap: config.llm_xai_model_cheap.clone(),
        has_zai_key: !config.llm_zai_api_key.trim().is_empty(),
        zai_model: config.llm_zai_model.clone(),
        zai_model_hard: config.llm_zai_model_hard.clone(),
        zai_model_cheap: config.llm_zai_model_cheap.clone(),
        has_ollama_cloud_key: !config.llm_ollama_cloud_api_key.trim().is_empty(),
        ollama_cloud_model: config.llm_ollama_cloud_model.clone(),
        ollama_cloud_model_hard: config.llm_ollama_cloud_model_hard.clone(),
        ollama_cloud_model_cheap: config.llm_ollama_cloud_model_cheap.clone(),
        has_openrouter_key: !config.llm_openrouter_api_key.trim().is_empty(),
        openrouter_model: config.llm_openrouter_model.clone(),
        openrouter_model_hard: config.llm_openrouter_model_hard.clone(),
        openrouter_model_cheap: config.llm_openrouter_model_cheap.clone(),
        has_huggingface_key: !config.llm_huggingface_api_key.trim().is_empty(),
        huggingface_model: config.llm_huggingface_model.clone(),
        huggingface_model_hard: config.llm_huggingface_model_hard.clone(),
        huggingface_model_cheap: config.llm_huggingface_model_cheap.clone(),
        policy_models: model_policy
            .models
            .iter()
            .map(|entry| (entry.provider.clone(), entry.model.clone()))
            .collect(),
        speech_provider: config.speech_provider.clone(),
        whisper_model: config.speech_whisper_model.clone(),
        active_brain: String::new(),
    };
    let registry = jarvis_registry::collect(&registry_input).await;
    tracing::info!(
        cpu_cores = registry.host.cpu_cores,
        brains = registry.brains.len(),
        "resource registry collected"
    );
    let registry = Arc::new(RwLock::new(registry));

    // Wire up the brain (DEC-001). The API key never leaves the backend. In
    // `router`/`auto` mode the router routes per task, consulting the registry
    // for live availability (ADR-027) via `RegistryAvailability`.
    let provider_cfg = jarvis_llm::ProviderConfig {
        provider: config.llm_provider.clone(),
        api_key: {
            let key = config.llm_api_key.trim();
            (!key.is_empty()).then(|| key.to_string())
        },
        anthropic_base_url: config.llm_anthropic_base_url.clone(),
        model_default: config.llm_model.clone(),
        model_hard: config.llm_model_hard.clone(),
        model_cheap: config.llm_model_cheap.clone(),
        ollama_url: config.llm_ollama_url.clone(),
        ollama_model: config.llm_ollama_model.clone(),
        claude_cli_bin: config.llm_claude_cli_bin.clone(),
        openai: jarvis_llm::OpenAiBackend {
            api_key: non_empty(&config.llm_openai_api_key),
            base_url: config.llm_openai_base_url.clone(),
            model_default: config.llm_openai_model.clone(),
            model_hard: config.llm_openai_model_hard.clone(),
            model_cheap: config.llm_openai_model_cheap.clone(),
        },
        deepseek: jarvis_llm::OpenAiBackend {
            api_key: non_empty(&config.llm_deepseek_api_key),
            base_url: config.llm_deepseek_base_url.clone(),
            model_default: config.llm_deepseek_model.clone(),
            model_hard: config.llm_deepseek_model_hard.clone(),
            model_cheap: config.llm_deepseek_model_cheap.clone(),
        },
        xai: jarvis_llm::OpenAiBackend {
            api_key: non_empty(&config.llm_xai_api_key),
            base_url: config.llm_xai_base_url.clone(),
            model_default: config.llm_xai_model.clone(),
            model_hard: config.llm_xai_model_hard.clone(),
            model_cheap: config.llm_xai_model_cheap.clone(),
        },
        zai: jarvis_llm::OpenAiBackend {
            api_key: non_empty(&config.llm_zai_api_key),
            base_url: config.llm_zai_base_url.clone(),
            model_default: config.llm_zai_model.clone(),
            model_hard: config.llm_zai_model_hard.clone(),
            model_cheap: config.llm_zai_model_cheap.clone(),
        },
        ollama_cloud: jarvis_llm::OpenAiBackend {
            api_key: non_empty(&config.llm_ollama_cloud_api_key),
            base_url: config.llm_ollama_cloud_base_url.clone(),
            model_default: config.llm_ollama_cloud_model.clone(),
            model_hard: config.llm_ollama_cloud_model_hard.clone(),
            model_cheap: config.llm_ollama_cloud_model_cheap.clone(),
        },
        openrouter: jarvis_llm::OpenAiBackend {
            api_key: non_empty(&config.llm_openrouter_api_key),
            base_url: config.llm_openrouter_base_url.clone(),
            model_default: config.llm_openrouter_model.clone(),
            model_hard: config.llm_openrouter_model_hard.clone(),
            model_cheap: config.llm_openrouter_model_cheap.clone(),
        },
        huggingface: jarvis_llm::HuggingFaceBackend {
            api_key: non_empty(&config.llm_huggingface_api_key),
            base_url: config.llm_huggingface_base_url.clone(),
            model_default: config.llm_huggingface_model.clone(),
            model_hard: config.llm_huggingface_model_hard.clone(),
            model_cheap: config.llm_huggingface_model_cheap.clone(),
            route_default: config.llm_huggingface_route.clone(),
            route_hard: config.llm_huggingface_route_hard.clone(),
            route_cheap: config.llm_huggingface_route_cheap.clone(),
        },
    };
    // Cost guardrail (ADR-027): a hard monthly EUR cap on metered API backends.
    // Seed the in-memory spend counter from this month's DB total so the gate is
    // correct across restarts; the router refuses paid calls once it's reached.
    // A signed `budget.json` next to the model policy overrides core.env;
    // an unusable one fails closed to 0/0 until a signed write repairs it.
    let env_budget = jarvis_client_core::model_control::MonthlyBudget {
        monthly_hard_cents: (config.llm_monthly_budget_eur * 100.0).round().max(0.0) as u64,
        monthly_soft_cents: (config.llm_monthly_soft_budget_eur * 100.0)
            .round()
            .max(0.0) as u64,
    };
    let budget_file =
        jarvis_api::model_control::budget_path(std::path::Path::new(&config.llm_model_policy_path))
            .ok_or("budget_unavailable")
            .and_then(|path| jarvis_api::model_control::load_budget(&path));
    let (startup_budget, budget_source) =
        jarvis_api::model_control::startup_budget(budget_file, env_budget);
    match budget_source {
        Ok(source) => tracing::info!(
            source = source.as_str(),
            hard_cents = startup_budget.monthly_hard_cents,
            soft_cents = startup_budget.monthly_soft_cents,
            "monthly budget loaded"
        ),
        Err(reason) => tracing::warn!(
            reason,
            "monthly budget file unusable; paid APIs are off until it is repaired"
        ),
    }
    let budget_cents = Arc::new(AtomicU64::new(startup_budget.monthly_hard_cents));
    let spent_eur = jarvis_usage::month_total_eur(&db).await.unwrap_or(0.0);
    let spent_cents = Arc::new(AtomicU64::new((spent_eur * 100.0).round().max(0.0) as u64));
    let budget_book = jarvis_usage::BudgetBook::new(
        jarvis_usage::BudgetLimits {
            monthly_soft_cents: startup_budget.monthly_soft_cents,
            monthly_hard_cents: startup_budget.monthly_hard_cents,
            per_request_hard_cents: (config.llm_request_hard_cap_eur * 100.0).round().max(0.0)
                as u64,
        },
        spent_cents.load(std::sync::atomic::Ordering::Relaxed),
    );
    let budget_gate = Arc::new(jarvis_api::budget_gate::BudgetGate::new(
        budget_book,
        Arc::new(db.clone()),
    ));
    // Re-adopt holds that survived a restart before any new reservation.
    budget_gate.reconcile().await?;
    tracing::info!(
        budget_eur = startup_budget.monthly_hard_cents as f64 / 100.0,
        spent_eur,
        "llm monthly budget"
    );

    let mut pricing_registry = match jarvis_usage::PricingRegistry::load_with_builtin(
        &config.llm_pricing_registry_path,
    ) {
        Ok(registry) => registry,
        Err(error) => {
            tracing::warn!(path = %config.llm_pricing_registry_path, %error, "pricing registry unavailable; using conservative built-in pricing");
            jarvis_usage::PricingRegistry::builtin()
        }
    };
    match hf_catalog.as_ref() {
        Some(hf_catalog) => {
            let mut remaining_hf_prices = 2_000_usize.saturating_sub(pricing_registry.models.len());
            for entry in model_policy
                .models
                .iter()
                .filter(|entry| entry.provider == "huggingface")
            {
                let price = entry.route.as_deref().map_or_else(
                    || {
                        hf_catalog.conservative_price_for_routes(
                            &entry.model,
                            [
                                config.llm_huggingface_route.as_str(),
                                config.llm_huggingface_route_cheap.as_str(),
                                config.llm_huggingface_route_hard.as_str(),
                            ],
                        )
                    },
                    |route| hf_catalog.conservative_price(&entry.model, route),
                );
                if let Some((input, output)) = price {
                    if !pricing_registry
                        .models
                        .iter()
                        .any(|price| price.provider == "huggingface" && price.model == entry.model)
                        && remaining_hf_prices > 0
                    {
                        pricing_registry.models.push(jarvis_usage::PricingEntry {
                            provider: "huggingface".into(),
                            model: entry.model.clone(),
                            input_per_million_usd: input,
                            output_per_million_usd: output,
                            cache_read_per_million_usd: Some(input),
                            pricing_source: Some("https://router.huggingface.co/v1/models".into()),
                            pricing_updated_at: Some(hf_catalog.discovered_at.clone()),
                            pricing_notes: Some(
                                "Discovered route estimate; no cache discount assumed".into(),
                            ),
                            long_context: None,
                            owner_override: false,
                            price_status: if entry.route.as_deref().is_some_and(|route| {
                                !matches!(route, "auto" | "fastest" | "cheapest" | "preferred")
                            }) {
                                jarvis_usage::PriceStatus::Estimated
                            } else {
                                jarvis_usage::PriceStatus::Conservative
                            },
                        });
                        remaining_hf_prices -= 1;
                    }
                }
            }
            pricing_registry.source =
                format!("{} + huggingface-conservative", pricing_registry.source);
        }
        None => tracing::info!(
            "Hugging Face catalog unavailable; conservative unknown pricing remains active"
        ),
    }
    // OpenRouter models without an exact price are refused before any call
    // (see `BrainAvailability::allows_model`); say which, so the owner can
    // price them in the pricing registry.
    let openrouter_models = [
        &config.llm_openrouter_model,
        &config.llm_openrouter_model_hard,
        &config.llm_openrouter_model_cheap,
    ]
    .into_iter()
    .chain(
        model_policy
            .models
            .iter()
            .filter(|entry| entry.provider == "openrouter-api" && entry.enabled)
            .map(|entry| &entry.model),
    )
    .filter(|model| !model.trim().is_empty())
    .collect::<std::collections::BTreeSet<_>>();
    if !config.llm_openrouter_api_key.trim().is_empty() {
        for model in openrouter_models {
            if !pricing_registry.has_exact_price("openrouter-api", model) {
                tracing::warn!(%model, path = %config.llm_pricing_registry_path, "OpenRouter model has no exact price in the pricing registry; it is refused until priced");
            }
        }
    }
    let pricing_registry = Arc::new(pricing_registry);
    // All production requests go through this one router.  Keeping legacy
    // single-provider configuration values must not create an allowlist or
    // budget bypass around the owner model policy.
    let availability = Arc::new(BrainAvailability {
        registry: registry.clone(),
        spent_cents: spent_cents.clone(),
        budget_cents: budget_cents.clone(),
        pricing: pricing_registry.clone(),
    });
    let catalog = jarvis_api::router_catalog(&registry);
    let model_policy = Arc::new(jarvis_llm::LiveModelPolicy::new(model_policy));
    // Owner routing is loaded once; it changes only through a verified
    // activation or a restart. Unusable input fails closed without paid APIs.
    let model_routing = Arc::new(jarvis_llm::LiveRouting::new(
        jarvis_api::model_control::startup_routing(std::path::Path::new(
            &config.llm_model_routing_path,
        )),
    ));
    let llm = jarvis_llm::build_router_with_live_policy(
        provider_cfg,
        availability,
        catalog,
        model_policy.clone(),
        model_routing.clone(),
    );
    tracing::info!(brain = %llm.label(), "llm brain configured");

    // Private agent definitions are installed by the owner as an immutable
    // bundle. Public releases never contain them. Production fails closed when
    // the registry is absent or malformed; development can still run without a
    // private checkout and uses the generic Core only.
    let agent_bundle_path = std::env::var("JARVIS_AGENT_BUNDLE_PATH")
        .unwrap_or_else(|_| "/var/lib/jarvis/agents/current".to_string());
    let agent_registry = match jarvis_core::AgentLoader::load(&agent_bundle_path) {
        Ok(loader) => {
            let snapshot = loader.snapshot();
            tracing::info!(
                bundle = %snapshot.registry.bundle_id(),
                agent_count = snapshot.registry.agents().len(),
                "private AgentRegistry loaded"
            );
            let loader = Arc::new(loader);
            reload_agents_on_sighup(loader.clone())?;
            Some(loader)
        }
        Err(error) if config.environment.eq_ignore_ascii_case("production") => {
            anyhow::bail!("protected AgentRegistry is unavailable: {error}");
        }
        Err(error) => {
            tracing::warn!(path = %agent_bundle_path, %error, "private AgentRegistry unavailable in development");
            None
        }
    };

    // Record the resolved brain for display (Status "AI-RESOURCES") and refresh.
    let active_brain = llm.label().to_string();
    registry_input.active_brain = active_brain.clone();
    if let Ok(mut reg) = registry.write() {
        reg.active_brain = active_brain;
    }

    // Agentic execution (ADR-029 4a) — off by default. Build the sandbox only
    // when a workspace root is configured and valid; otherwise actions are refused.
    let agent_sandbox = {
        let root = config.agent_workspace_root.trim();
        if root.is_empty() {
            None
        } else {
            match jarvis_agent::Sandbox::new(root) {
                Ok(sb) => {
                    // Direct host-process Claude Code is intentionally retired.
                    // A future approved OpenSandbox-backed broker owns coding
                    // execution; the flag cannot re-enable a host fallback.
                    if config.agent_claude_code_enabled {
                        tracing::warn!(
                            "JARVIS_AGENT_CLAUDE_CODE_ENABLED is ignored: direct execution requires OpenSandbox"
                        );
                    }
                    tracing::info!(
                        root = %sb.root().display(),
                        enabled = config.agent_enabled,
                        claude_code = false,
                        "agent sandbox ready"
                    );
                    Some(Arc::new(sb))
                }
                Err(e) => {
                    tracing::warn!(root, error = %e, "invalid agent workspace root; agent disabled");
                    None
                }
            }
        }
    };
    if config.agent_enabled && agent_sandbox.is_some() {
        tracing::warn!(
            "AGENTIC EXECUTION IS ENABLED (mutations behind signed approval, ADR-029 4a/4b)"
        );
    }

    let unix_proxy = if config.api_unix_socket.is_empty() {
        None
    } else {
        Some(jarvis_api::proxy_identity()?)
    };
    let bootstrap_enrollment = config.bootstrap_enrollment().map_err(anyhow::Error::msg)?;
    let update_mirror_root = std::env::var("JARVIS_APP_UPDATE_MIRROR_ROOT")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let update_public_base = std::env::var("JARVIS_APP_UPDATE_PUBLIC_BASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let app_update_mirror = match (update_mirror_root, update_public_base) {
        (None, None) => None,
        (Some(root), Some(public_base)) => Some(
            jarvis_api::AppUpdateMirror::new(root, &public_base)
                .map_err(anyhow::Error::msg)?,
        ),
        _ => anyhow::bail!(
            "JARVIS_APP_UPDATE_MIRROR_ROOT and JARVIS_APP_UPDATE_PUBLIC_BASE_URL must be configured together"
        ),
    };
    let app_update_mirror = match std::env::var("JARVIS_MOBILE_APP_UPDATE_MIRROR_ROOT")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        Some(root) => Some(
            app_update_mirror
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "mobile mirror requires the application update origin configuration"
                    )
                })?
                .with_mobile_root(root)
                .map_err(anyhow::Error::msg)?,
        ),
        None => app_update_mirror,
    };

    // Owner notifications and app push are optional; an unusable
    // configuration is logged and leaves that channel off rather than
    // stopping Core.
    let ntfy = match std::env::var(jarvis_api::notify::URL_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        None => None,
        Some(url) => match jarvis_api::notify::Ntfy::parse(
            &url,
            &std::env::var(jarvis_api::notify::TOKEN_ENV).unwrap_or_default(),
        ) {
            Ok(ntfy) => {
                tracing::info!("owner notifications enabled");
                Some(ntfy)
            }
            Err(reason) => {
                tracing::error!(reason, "owner notifications disabled");
                None
            }
        },
    };
    let apns = match jarvis_api::notify::apns::Config::from_env() {
        Ok(None) => None,
        Ok(Some(config)) => {
            tracing::info!("app push enabled");
            Some((config, db.clone()))
        }
        Err(reason) => {
            tracing::error!(reason, "app push disabled");
            None
        }
    };
    let notifier = jarvis_api::notify::Notifier::start(ntfy, apns).unwrap_or_else(|reason| {
        tracing::error!(reason, "owner notifications disabled");
        jarvis_api::notify::Notifier::default()
    });
    notifier.seed_budget(
        spent_cents.load(std::sync::atomic::Ordering::Relaxed),
        budget_cents.load(std::sync::atomic::Ordering::Relaxed),
    );

    // Chat photos live beside Core's other state. A directory that fails its
    // checks turns the photo routes off (503); Core keeps running.
    let photos = Arc::new(
        tokio::task::spawn_blocking(|| {
            jarvis_api::photos::PhotoStore::open(std::path::Path::new("/var/lib/jarvis/photos"))
        })
        .await?,
    );

    // Off by default. A configuration problem leaves the trading routes
    // answering "not configured"; Core keeps running.
    let page_reader = match jarvis_api::page_read::PageReader::configured(
        config.web_fetch_enabled,
        &config.public_hostname,
    ) {
        Ok(reader) => reader.map(Arc::new),
        Err(refused) => {
            tracing::warn!(%refused, "reading web pages stays off");
            None
        }
    };
    let copier = match jarvis_api::copier::Copier::configured(&config.signal_ingest_socket) {
        Ok(copier) => copier.map(Arc::new),
        Err(refused) => {
            tracing::error!(%refused, "the signal copier stays off");
            None
        }
    };
    let copier_broker = match jarvis_api::copier::configured_broker(&config.copier_broker_socket) {
        Ok(broker) => broker.map(Arc::new),
        Err(refused) => {
            tracing::error!(%refused, "the copier broker stays off");
            None
        }
    };
    let (ibkr_broker, ibkr_mode) = if config.ibkr_portfolio_sync_enabled {
        match jarvis_api::ibkr::client(&config.ibkr_broker_socket) {
            Ok(client) => (Some(Arc::new(client)), jarvis_api::ibkr::SyncMode::On),
            Err(refusal) => {
                tracing::error!(reason = %refusal, "IBKR portfolio sync disabled");
                (None, jarvis_api::ibkr::SyncMode::Refused(refusal.code()))
            }
        }
    } else {
        (None, jarvis_api::ibkr::SyncMode::Off)
    };
    // The GitHub poller for roadmap links is off unless both the repo
    // allowlist and the systemd credential are there (docs/ROADMAPS.md); a
    // bad value is logged and leaves it off. The token is never an env var.
    let (github, github_token) = jarvis_api::roadmaps::github::configure(
        &std::env::var(jarvis_api::roadmaps::github::REPOS_ENV).unwrap_or_default(),
        std::env::var_os("CREDENTIALS_DIRECTORY")
            .as_deref()
            .map(Path::new),
    );
    // Off by default (docs/CRYPTO_WALLETS.md); a refused RPC URL turns only
    // that chain off.
    let (crypto, crypto_sources) = {
        use jarvis_market_data::wallet::Chain;
        jarvis_api::crypto::configure(
            config.crypto_wallets_enabled,
            &config.market_solana_rpc_a_url,
            [
                (Chain::Ethereum, config.crypto_evm_rpc_ethereum_url.as_str()),
                (Chain::Base, config.crypto_evm_rpc_base_url.as_str()),
                (Chain::Arbitrum, config.crypto_evm_rpc_arbitrum_url.as_str()),
                (Chain::Optimism, config.crypto_evm_rpc_optimism_url.as_str()),
                (Chain::Polygon, config.crypto_evm_rpc_polygon_url.as_str()),
            ],
        )
    };
    let state = AppState {
        realtime: Default::default(),
        db,
        environment: config.environment.clone(),
        require_https: config.environment.eq_ignore_ascii_case("production"),
        dev_enrollment: config.dev_enrollment,
        ibkr: ibkr_broker.clone(),
        ibkr_status: Arc::new(jarvis_api::ibkr::SyncStatusHandle::new(ibkr_mode)),
        llm,
        fast_intent_router: {
            use jarvis_api::intent::{
                FastIntentProvider, IntentRouterChain, JevRouter, LayaMode, LayaRouter,
            };
            let mode = LayaMode::parse(&config.laya_mode).map_err(anyhow::Error::msg)?;
            let jev = (!config.llm_jev_api_key.is_empty())
                .then(|| {
                    JevRouter::new(config.llm_jev_api_key.clone(), config.llm_jev_model.clone())
                        .map(|provider| Arc::new(provider) as Arc<dyn FastIntentProvider>)
                })
                .transpose()
                .map_err(anyhow::Error::msg)?;
            let laya = (mode != LayaMode::Off)
                .then(|| {
                    LayaRouter::new(config.laya_timeout_ms)
                        .map(|provider| Arc::new(provider) as Arc<dyn FastIntentProvider>)
                })
                .transpose()
                .map_err(anyhow::Error::msg)?;
            (jev.is_some() || laya.is_some()).then(|| {
                Arc::new(IntentRouterChain::new(
                    laya,
                    jev,
                    mode,
                    config.laya_confidence_threshold,
                    config.jev_confidence_threshold,
                ))
            })
        },
        llm_max_tokens: config.llm_max_tokens,
        jarvis_system,
        speech,
        speech_verify_threshold: config.speech_verify_threshold,
        registry,
        registry_input: Arc::new(registry_input),
        model_policy,
        model_routing,
        model_control: Arc::new(
            jarvis_api::model_control::ModelControl::new(Some(PathBuf::from(
                &config.llm_model_policy_path,
            )))
            .with_routing_path(PathBuf::from(&config.llm_model_routing_path))
            .with_env_budget(env_budget)
            .with_unavailable_hf_routes(unavailable_hf_routes),
        ),
        pricing_registry,
        usage_snapshot_path: Some(Arc::new(PathBuf::from(
            "/var/lib/jarvis/usage-summary.json",
        ))),
        privileged_broker_socket: (!config.privileged_broker_socket.trim().is_empty())
            .then(|| Arc::<str>::from(config.privileged_broker_socket.trim())),
        codex_broker_socket: (!config.codex_broker_socket.trim().is_empty())
            .then(|| Arc::<str>::from(config.codex_broker_socket.trim())),
        budget_cents,
        spent_cents,
        budget_gate: budget_gate.clone(),
        eur_per_usd: config.llm_eur_per_usd,
        agent_enabled: config.agent_enabled,
        agent_registry,
        agent_sandbox,
        rate_limiter: std::sync::Arc::new(jarvis_api::RateLimiter::new()),
        auth_limits: jarvis_api::AuthLimits {
            enroll_per_min: config.auth_rate_enroll_per_min,
            challenge_per_min: config.auth_rate_challenge_per_min,
            login_per_min: config.auth_rate_login_per_min,
            login_max_failures: config.auth_login_max_failures,
            login_lock_secs: config.auth_login_lock_secs,
            authenticated_per_min: config.authenticated_rate_per_min,
            llm_per_min: config.llm_rate_per_min,
        },
        unix_proxy_uid: unix_proxy.map(|proxy| proxy.uid),
        bootstrap_enrollment,
        app_update_mirror,
        notifier,
        memecoin: Arc::new(jarvis_api::memecoin::PaperHandle::new(
            config.memecoin_paper_enabled,
        )),
        auto_research: Default::default(),
        copier,
        copier_broker,
        page_reader,
        public_hostname: Some(config.public_hostname.trim())
            .filter(|host| !host.is_empty())
            .map(Arc::from),
        // One cross-chat search at a time, 20 an hour, 100 a day.
        chat_search: config
            .chat_search_enabled
            .then(|| Arc::new(jarvis_api::auto_research::RunCaps::with_caps(20, 100))),
        // One chat summary at a time, 10 an hour, 60 a day.
        chat_summary: config
            .chat_summary_enabled
            .then(|| Arc::new(jarvis_api::auto_research::RunCaps::with_caps(10, 60))),
        memory_enabled: config.memory_enabled,
        github,
        jobs: Arc::new(jarvis_api::jobs::JobsHandle::new()),
        photos,
        crypto: Arc::new(crypto),
    };

    jarvis_api::refresh_usage_snapshot(&state).await;
    let usage_snapshot_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(60),
        );
        loop {
            interval.tick().await;
            jarvis_api::refresh_usage_snapshot(&usage_snapshot_state).await;
        }
    });
    // One sweep at a time; each database call inside is bounded by a timeout.
    tokio::spawn(async move {
        let period = jarvis_api::budget_gate::SWEEP_INTERVAL;
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        loop {
            interval.tick().await;
            budget_gate.sweep().await;
        }
    });
    // Hourly audit housekeeping (dropped-event summary, retention); one run
    // at a time, each bounded by a timeout.
    let audit_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60 * 60));
        loop {
            interval.tick().await;
            jarvis_api::run_audit_maintenance(&audit_state).await;
        }
    });
    if let Some(client) = &ibkr_broker {
        jarvis_api::ibkr::start(
            state.db.clone(),
            client.as_ref().clone(),
            config.ibkr_broker_socket.clone().into(),
            state.ibkr_status.clone(),
        );
    }
    if let (Some(copier), Some(broker)) = (&state.copier, &state.copier_broker) {
        jarvis_api::copier::worker::start(
            state.db.clone(),
            copier.clone(),
            broker.clone(),
            state.notifier.clone(),
            Default::default(),
        );
    }
    if let Some(copier) = &state.copier {
        jarvis_api::copier::reader::start(state.db.clone(), copier.clone());
    }
    if let Some(sources) = crypto_sources {
        jarvis_api::crypto::start(
            state.db.clone(),
            state.crypto.clone(),
            sources,
            state.realtime.clone(),
        );
    }
    // Scheduled jobs (docs/SCHEDULED_JOBS.md); off when the time zone
    // database cannot be read. The dependency review reads GitHub with the
    // poller's token and allowlist.
    jarvis_api::jobs::start(
        state.db.clone(),
        state.jobs.clone(),
        state.realtime.clone(),
        jarvis_api::jobs::Work {
            github: state.github.clone(),
            token: github_token.clone(),
            // One typed task per run, straight to the Claude subscription
            // worker, never through the router or a paid API.
            brain: Arc::new(jarvis_llm::ClaudeCliProvider::new(
                &config.llm_claude_cli_bin,
                &config.llm_model,
                &config.llm_model_hard,
                &config.llm_model_cheap,
            )),
            app: Some(state.clone()),
        },
    );
    if let Some(token) = github_token {
        if let Err(reason) = jarvis_api::roadmaps::github::start(
            state.db.clone(),
            state.github.clone(),
            token,
            state.realtime.clone(),
        ) {
            tracing::error!(reason, "GitHub roadmap sync disabled");
        }
    }
    if config.memecoin_paper_enabled {
        if let Err(reason) = start_memecoin_paper(&config, &state).await {
            tracing::error!(%reason, "memecoin paper trader disabled");
            state.memecoin.note_start_failure();
        }
    }
    let _local_device_admin = if state.environment == "production" {
        Some(jarvis_api::local_devices::start(state.clone())?)
    } else {
        None
    };
    let listener = tokio::net::TcpListener::bind(&config.bind_addr).await?;
    tracing::info!(addr = %config.bind_addr, "jarvis-api listening");
    // Connect info carries the transport peer (TCP address or Unix peer uid)
    // that decides the client IP and whether forwarding headers are trusted.
    // Production TCP serves only the health probes; the API is socket-only.
    let tcp = axum::serve(
        listener,
        build_tcp_router(state.clone()).into_make_service_with_connect_info::<jarvis_api::Peer>(),
    );
    if let Some(proxy) = unix_proxy {
        let socket = Path::new(&config.api_unix_socket);
        let unix = jarvis_api::bind_api_socket(socket, proxy.gid)?;
        tracing::info!(path = %socket.display(), "jarvis-api listening on Unix socket");
        let unix = axum::serve(
            unix,
            build_router(state).into_make_service_with_connect_info::<jarvis_api::Peer>(),
        );
        tokio::try_join!(tcp.into_future(), unix.into_future())?;
    } else {
        tcp.await?;
    }

    Ok(())
}

/// The paper trader is optional: any configuration problem leaves it off and
/// Core running. It never receives a wallet, signer or execution path.
async fn start_memecoin_paper(
    config: &AppConfig,
    state: &jarvis_api::AppState,
) -> Result<(), String> {
    use jarvis_api::memecoin;
    let profile = memecoin::PaperProfile::load(
        Path::new(&config.memecoin_paper_profile_path),
        config.environment.eq_ignore_ascii_case("production"),
    )?;
    let market = memecoin::LiveMarket::new(
        &config.market_solana_rpc_a_url,
        &config.market_solana_rpc_b_url,
        &config.market_jupiter_api_key,
    )
    .map_err(|error| format!("market data: {error}"))?;
    let resume = config.memecoin_paper_resume_paused_at.trim();
    let resume_paused_at = (!resume.is_empty())
        .then(|| {
            time::OffsetDateTime::parse(resume, &time::format_description::well_known::Rfc3339)
                .map_err(|_| "JARVIS_MEMECOIN_PAPER_RESUME_PAUSED_AT is not RFC 3339".to_string())
        })
        .transpose()?;
    memecoin::start(
        state.db.clone(),
        state.memecoin.clone(),
        memecoin::StartConfig {
            profile,
            market: Box::new(market),
            resume_paused_at,
            // Typed tasks go straight to the Claude subscription worker,
            // never through the router or a paid API.
            brain: Some(Arc::new(jarvis_llm::ClaudeCliProvider::new(
                &config.llm_claude_cli_bin,
                &config.llm_model,
                &config.llm_model_hard,
                &config.llm_model_cheap,
            ))),
            events: Some(state.realtime.clone()),
        },
    )
    .await
}

/// `systemctl reload jarvis-core` sends SIGHUP: re-read the staged agent
/// bundle. A failed reload keeps the previous snapshot and marks the loader
/// degraded until a later reload succeeds.
fn reload_agents_on_sighup(loader: Arc<jarvis_core::AgentLoader>) -> anyhow::Result<()> {
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    tokio::spawn(async move {
        while hangup.recv().await.is_some() {
            let loader = loader.clone();
            match tokio::task::spawn_blocking(move || loader.reload()).await {
                Ok(Ok(snapshot)) => tracing::info!(
                    bundle = %snapshot.registry.bundle_id(),
                    generation = snapshot.generation,
                    agent_count = snapshot.registry.agents().len(),
                    "private AgentRegistry reloaded"
                ),
                Ok(Err(error)) => tracing::error!(
                    %error,
                    "private AgentRegistry reload failed; keeping the previous bundle"
                ),
                Err(error) => tracing::error!(%error, "private AgentRegistry reload task failed"),
            }
        }
    });
    Ok(())
}
