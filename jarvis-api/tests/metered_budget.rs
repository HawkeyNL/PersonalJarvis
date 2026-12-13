//! The budget gate and the router must agree on what is paid. Whether `ollama`
//! is metered depends on the configured URL, a process-wide fact, so this runs
//! in its own test binary.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, RwLock,
};

use jarvis_api::BrainAvailability;
use jarvis_llm::{
    build_provider, is_metered_backend, Availability, HuggingFaceBackend, OpenAiBackend,
    ProviderConfig, ROUTING_PROVIDERS,
};
use jarvis_registry::{Brain, CostTier, HostInfo, Registry};
use jarvis_usage::{compute_class, ComputeClass, PricingRegistry};

fn build_with_ollama(url: &str) {
    build_provider(ProviderConfig {
        provider: "ollama".into(),
        api_key: None,
        anthropic_base_url: "https://api.anthropic.com".into(),
        model_default: "claude-sonnet-5".into(),
        model_hard: "claude-opus-5".into(),
        model_cheap: "claude-haiku-4-5".into(),
        ollama_url: url.into(),
        ollama_model: "llama3.2".into(),
        claude_cli_bin: "claude".into(),
        openai: OpenAiBackend::default(),
        deepseek: OpenAiBackend::default(),
        xai: OpenAiBackend::default(),
        zai: OpenAiBackend::default(),
        ollama_cloud: OpenAiBackend::default(),
        openrouter: OpenAiBackend::default(),
        huggingface: HuggingFaceBackend::default(),
    });
}

fn availability(spent_cents: u64) -> BrainAvailability {
    let brain = |id: &str| Brain {
        id: id.into(),
        label: "fixture".into(),
        cost: CostTier::Local,
        available: true,
        note: String::new(),
    };
    BrainAvailability {
        registry: Arc::new(RwLock::new(Registry {
            host: HostInfo {
                os: "fixture".into(),
                arch: "x86_64".into(),
                cpu: "fixture".into(),
                cpu_cores: 1,
                mem_total_gb: 1.0,
                gpu: String::new(),
            },
            software: vec![],
            brains: ["ollama", "ollama-cloud", "openrouter-api", "claude-cli"]
                .into_iter()
                .map(brain)
                .collect(),
            models: vec![],
            active_brain: "fixture".into(),
        })),
        spent_cents: Arc::new(AtomicU64::new(spent_cents)),
        budget_cents: Arc::new(AtomicU64::new(1_000)),
        pricing: Arc::new(PricingRegistry::builtin()),
    }
}

// One test: the Ollama URL is process-wide state.
#[test]
fn exhausted_budget_refuses_every_backend_the_router_meters() {
    let (under, over) = (availability(999), availability(1_000));

    build_with_ollama("http://192.168.1.20:11434");
    for backend in ["ollama", "ollama-cloud", "openrouter-api"] {
        assert!(under.is_available(backend), "{backend}");
        assert!(!over.is_available(backend), "{backend}");
    }
    assert!(over.is_available("claude-cli"));

    build_with_ollama("http://127.0.0.1:11434");
    assert!(over.is_available("ollama"));
    assert!(!over.is_available("ollama-cloud"));

    // The pricing class must match the router for every routable provider,
    // or spend on a paid route is recorded as free.
    for provider in ROUTING_PROVIDERS {
        assert_eq!(
            compute_class(provider) == ComputeClass::MeteredApi,
            is_metered_backend(provider),
            "{provider}"
        );
    }

    // A live budget change applies to the next routing decision on the same
    // instance, with no restart.
    under.budget_cents.store(500, Ordering::Relaxed);
    assert!(!under.is_available("openrouter-api"));
    assert!(under.is_available("claude-cli"));
    under.budget_cents.store(2_000, Ordering::Relaxed);
    assert!(under.is_available("openrouter-api"));
}
