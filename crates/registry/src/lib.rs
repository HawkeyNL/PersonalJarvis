//! Resource & agent registry — Jarvis' "instant memory" of what it can use.
//!
//! Detects the host (hardware/software) and the available *brains* (the Claude
//! plan via the CLI, the metered API, local Ollama), with each one's cost tier
//! and availability. Feeds the cost-aware router (ADR-027) so work can go to the
//! cheapest capable backend, and gives the UI something to show.
//!
//! Probes are best-effort: a missing tool yields `present: false`, never an
//! error — collecting the registry always succeeds.

use serde::Serialize;
use tokio::process::Command;

mod telemetry;
pub use telemetry::live_host;

/// A full snapshot of what Jarvis can run and run on.
#[derive(Debug, Clone, Serialize)]
pub struct Registry {
    pub host: HostInfo,
    pub software: Vec<SoftwareItem>,
    pub brains: Vec<Brain>,
    /// The models Jarvis can pick from (catalog — ADR-028). Curated cloud models
    /// per keyed provider + the local Ollama models actually installed.
    pub models: Vec<ModelEntry>,
    /// Label of the brain currently wired as the router's primary chain.
    pub active_brain: String,
}

/// What a model is good for — drives "cheapest sufficient" model choice (ADR-028).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelClass {
    /// Small/fast — the default for most tasks.
    Light,
    /// Balanced general work.
    Mid,
    /// Strong — for hard tasks and planning.
    Heavy,
    /// Explicit reasoning models (o-series, deepseek-reasoner).
    Reasoning,
}

/// A rough cost band for a model (exact prices live in `jarvis-usage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelCost {
    /// Runs locally, no marginal cost.
    Local,
    /// Cheap per-token (e.g. DeepSeek, mini/haiku tiers).
    Cheap,
    /// Mid per-token.
    Mid,
    /// Expensive per-token (top models).
    Pricey,
}

/// One model in the catalog.
#[derive(Debug, Clone, Serialize)]
pub struct ModelEntry {
    pub id: String,
    /// Which backend serves it (`anthropic-api`, `openai-api`, `deepseek-api`,
    /// `ollama`).
    pub backend: String,
    pub class: ModelClass,
    pub cost: ModelCost,
    pub available: bool,
    /// Whether the model runs on this host: only an Ollama model that
    /// `ollama list` shows with a real size. An Ollama cloud model (size
    /// `-`: the daemon forwards it to ollama.com), any other backend and
    /// anything unknown is `false`.
    pub on_host: bool,
}

/// The machine Jarvis runs on.
#[derive(Debug, Clone, Serialize)]
pub struct HostInfo {
    pub os: String,
    pub arch: String,
    pub cpu: String,
    pub cpu_cores: usize,
    pub mem_total_gb: f32,
    pub gpu: String,
}

/// A relevant tool/model on the host.
#[derive(Debug, Clone, Serialize)]
pub struct SoftwareItem {
    pub name: String,
    pub present: bool,
    pub version: Option<String>,
    pub detail: Option<String>,
}

/// How a brain is paid for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CostTier {
    /// Flat subscription (your Claude plan).
    Plan,
    /// Per-token API billing.
    Metered,
    /// Runs locally, no marginal cost.
    Local,
}

/// A usable brain/agent and its economics.
#[derive(Debug, Clone, Serialize)]
pub struct Brain {
    pub id: String,
    pub label: String,
    pub cost: CostTier,
    pub available: bool,
    pub note: String,
}

/// What the api service already knows; the registry probes the rest.
#[derive(Debug, Clone, Default)]
pub struct CollectInput {
    pub llm_provider: String,
    pub claude_cli_bin: String,
    pub has_api_key: bool,
    pub anthropic_model: String,
    pub anthropic_model_hard: String,
    pub anthropic_model_cheap: String,
    pub ollama_model: String,
    /// OpenAI: whether a key is set + its per-tier models (for the catalog).
    pub has_openai_key: bool,
    pub openai_model: String,
    pub openai_model_hard: String,
    pub openai_model_cheap: String,
    /// DeepSeek: whether a key is set + its per-tier models.
    pub has_deepseek_key: bool,
    pub deepseek_model: String,
    pub deepseek_model_hard: String,
    pub deepseek_model_cheap: String,
    pub has_xai_key: bool,
    pub xai_model: String,
    pub xai_model_hard: String,
    pub xai_model_cheap: String,
    pub has_zai_key: bool,
    pub zai_model: String,
    pub zai_model_hard: String,
    pub zai_model_cheap: String,
    pub has_ollama_cloud_key: bool,
    pub ollama_cloud_model: String,
    pub ollama_cloud_model_hard: String,
    pub ollama_cloud_model_cheap: String,
    pub has_openrouter_key: bool,
    pub openrouter_model: String,
    pub openrouter_model_hard: String,
    pub openrouter_model_cheap: String,
    pub has_huggingface_key: bool,
    pub huggingface_model: String,
    pub huggingface_model_hard: String,
    pub huggingface_model_cheap: String,
    /// Root-policy models discovered outside static tier configuration.
    /// These are data-only identifiers; availability still depends on the
    /// corresponding credential/backend and router policy.
    pub policy_models: Vec<(String, String)>,
    pub speech_provider: String,
    pub whisper_model: Option<String>,
    /// The built router's label (e.g. `claude-cli:…→anthropic:…`).
    pub active_brain: String,
}

/// Collect a fresh registry snapshot. Always succeeds (probes degrade to absent).
pub async fn collect(input: &CollectInput) -> Registry {
    let host = host_info();

    let claude_ver = probe_version(&input.claude_cli_bin, "--version").await;
    let ollama_ver = probe_version("ollama", "--version").await;
    let ollama_listed = if ollama_ver.is_some() {
        probe_ollama_models().await
    } else {
        Vec::new()
    };
    let ollama_models: Vec<String> = ollama_listed.iter().map(|(name, _)| name.clone()).collect();
    let cmake_ver = probe_version("cmake", "--version").await;
    let whisper_present = input
        .whisper_model
        .as_deref()
        .map(|p| std::path::Path::new(p).exists())
        .unwrap_or(false);

    let software = vec![
        SoftwareItem {
            name: "claude CLI".into(),
            present: claude_ver.is_some(),
            version: claude_ver.clone(),
            detail: Some("brain via your subscription".into()),
        },
        SoftwareItem {
            name: "ollama".into(),
            present: ollama_ver.is_some(),
            version: ollama_ver,
            detail: (!ollama_models.is_empty())
                .then(|| format!("{} local model(s)", ollama_models.len())),
        },
        SoftwareItem {
            name: "cmake".into(),
            present: cmake_ver.is_some(),
            version: cmake_ver,
            detail: Some("needed for whisper STT".into()),
        },
        SoftwareItem {
            name: "whisper-model".into(),
            present: whisper_present,
            version: None,
            detail: input.whisper_model.clone(),
        },
    ];

    // The Codex chat worker socket exists only after the owner enabled it.
    let codex_chat_present = std::path::Path::new(CODEX_CHAT_SOCKET).exists();
    let brains = derive_brains(
        input,
        claude_ver.is_some(),
        codex_chat_present,
        &ollama_models,
    );
    let models = derive_models(input, claude_ver.is_some(), &ollama_listed);

    Registry {
        host,
        software,
        brains,
        models,
        active_brain: input.active_brain.clone(),
    }
}

/// Build the model catalog (pure — testable): curated cloud models per keyed
/// provider (class by tier role, cost by band) + the local Ollama models that
/// are actually installed. Deduplicated per backend (a provider often reuses the
/// same model across tiers). See ADR-028.
fn derive_models(
    input: &CollectInput,
    claude_present: bool,
    ollama_models: &[(String, bool)],
) -> Vec<ModelEntry> {
    let mut out = Vec::new();

    // Class from a model's tier role, sharpened to Reasoning by name.
    let class_of = |name: &str, role_default: ModelClass| {
        let n = name.to_ascii_lowercase();
        if n.contains("reason") || n.contains("-o1") || n.contains("-o3") || n.contains("o4-mini") {
            ModelClass::Reasoning
        } else {
            role_default
        }
    };

    // Add the cheap/default/hard trio for one keyed cloud provider.
    let mut add_cloud = |backend: &str,
                         available: bool,
                         cheap: &str,
                         default: &str,
                         hard: &str,
                         cheap_cost: ModelCost| {
        let trio = [
            (cheap, ModelClass::Light, cheap_cost),
            (default, ModelClass::Mid, ModelCost::Mid),
            (hard, ModelClass::Heavy, ModelCost::Pricey),
        ];
        for (id, role_class, cost) in trio {
            if id.is_empty()
                || out
                    .iter()
                    .any(|m: &ModelEntry| m.id == id && m.backend == backend)
            {
                continue; // skip blanks + duplicates (e.g. default == hard)
            }
            out.push(ModelEntry {
                id: id.to_string(),
                backend: backend.to_string(),
                class: class_of(id, role_class),
                // The plan route is free; DeepSeek is cheap across the board;
                // others keep the tier band.
                cost: match backend {
                    "claude-cli" => ModelCost::Local,
                    "deepseek-api" => ModelCost::Cheap,
                    _ => cost,
                },
                available,
                on_host: false,
            });
        }
    };

    // The Claude plan via the CLI runs the same Claude models, but free.
    add_cloud(
        "claude-cli",
        claude_present,
        &input.anthropic_model_cheap,
        &input.anthropic_model,
        &input.anthropic_model_hard,
        ModelCost::Local,
    );
    add_cloud(
        "anthropic-api",
        input.has_api_key,
        &input.anthropic_model_cheap,
        &input.anthropic_model,
        &input.anthropic_model_hard,
        ModelCost::Cheap,
    );
    add_cloud(
        "openai-api",
        input.has_openai_key,
        &input.openai_model_cheap,
        &input.openai_model,
        &input.openai_model_hard,
        ModelCost::Cheap,
    );
    add_cloud(
        "deepseek-api",
        input.has_deepseek_key,
        &input.deepseek_model_cheap,
        &input.deepseek_model,
        &input.deepseek_model_hard,
        ModelCost::Cheap,
    );
    add_cloud(
        "xai-api",
        input.has_xai_key,
        &input.xai_model_cheap,
        &input.xai_model,
        &input.xai_model_hard,
        ModelCost::Mid,
    );
    add_cloud(
        "zai-api",
        input.has_zai_key,
        &input.zai_model_cheap,
        &input.zai_model,
        &input.zai_model_hard,
        ModelCost::Cheap,
    );
    add_cloud(
        "ollama-cloud",
        input.has_ollama_cloud_key,
        &input.ollama_cloud_model_cheap,
        &input.ollama_cloud_model,
        &input.ollama_cloud_model_hard,
        ModelCost::Mid,
    );
    add_cloud(
        "openrouter-api",
        input.has_openrouter_key,
        &input.openrouter_model_cheap,
        &input.openrouter_model,
        &input.openrouter_model_hard,
        ModelCost::Mid,
    );
    add_cloud(
        "huggingface",
        input.has_huggingface_key,
        &input.huggingface_model_cheap,
        &input.huggingface_model,
        &input.huggingface_model_hard,
        ModelCost::Mid,
    );

    for (backend, id) in &input.policy_models {
        if id.is_empty()
            || out
                .iter()
                .any(|model| model.backend == *backend && model.id == *id)
        {
            continue;
        }
        let available = match backend.as_str() {
            "huggingface" => input.has_huggingface_key,
            "openai-api" => input.has_openai_key,
            "deepseek-api" => input.has_deepseek_key,
            "xai-api" => input.has_xai_key,
            "zai-api" => input.has_zai_key,
            "ollama-cloud" => input.has_ollama_cloud_key,
            "openrouter-api" => input.has_openrouter_key,
            "anthropic-api" => input.has_api_key,
            _ => false,
        };
        out.push(ModelEntry {
            id: id.clone(),
            backend: backend.clone(),
            class: class_of(id, ModelClass::Mid),
            cost: ModelCost::Mid,
            available,
            on_host: false,
        });
    }

    // Ollama models actually installed — treat as light by default. Only
    // those on this host are local; a cloud one is billed by ollama.com.
    for (id, on_host) in ollama_models {
        out.push(ModelEntry {
            id: id.clone(),
            backend: "ollama".into(),
            class: ModelClass::Light,
            cost: if *on_host {
                ModelCost::Local
            } else {
                ModelCost::Mid
            },
            available: true,
            on_host: *on_host,
        });
    }

    out
}

/// Mirrors `jarvis_llm::codex_chat_protocol::SOCKET`.
const CODEX_CHAT_SOCKET: &str = "/run/jarvis-codex-chat.sock";

/// Build the brain list (pure — testable) from config + probe results.
fn derive_brains(
    input: &CollectInput,
    claude_present: bool,
    codex_chat_present: bool,
    ollama_models: &[String],
) -> Vec<Brain> {
    let ollama_available = !ollama_models.is_empty();
    vec![
        Brain {
            id: "claude-cli".into(),
            label: format!("Claude subscription · {}", input.anthropic_model),
            cost: CostTier::Plan,
            available: claude_present,
            note: if claude_present {
                "headless `claude` CLI (plan)".into()
            } else {
                format!("`{}` not found", input.claude_cli_bin)
            },
        },
        Brain {
            id: "codex-cli".into(),
            label: "ChatGPT subscription (Codex)".into(),
            cost: CostTier::Plan,
            available: codex_chat_present,
            note: if codex_chat_present {
                "local Codex chat worker (subscription, text only)".into()
            } else {
                "Codex chat worker not enabled".into()
            },
        },
        Brain {
            id: "xai-api".into(),
            label: format!("xAI API · {}", input.xai_model),
            cost: CostTier::Metered,
            available: input.has_xai_key,
            note: if input.has_xai_key {
                "per-token".into()
            } else {
                "no API key set".into()
            },
        },
        Brain {
            id: "zai-api".into(),
            label: format!("Z.ai API · {}", input.zai_model),
            cost: CostTier::Metered,
            available: input.has_zai_key,
            note: if input.has_zai_key {
                "per-token".into()
            } else {
                "no API key set".into()
            },
        },
        Brain {
            id: "ollama-cloud".into(),
            label: format!("Ollama Cloud · {}", input.ollama_cloud_model),
            cost: CostTier::Metered,
            available: input.has_ollama_cloud_key,
            note: if input.has_ollama_cloud_key {
                "credentialed remote API".into()
            } else {
                "no API key set".into()
            },
        },
        Brain {
            id: "openrouter-api".into(),
            label: format!("OpenRouter · {}", input.openrouter_model),
            cost: CostTier::Metered,
            available: input.has_openrouter_key,
            note: if input.has_openrouter_key {
                "per-token; priced models only; requests no data collection and ZDR".into()
            } else {
                "no API key set".into()
            },
        },
        Brain {
            id: "huggingface".into(),
            label: format!("Hugging Face · {}", input.huggingface_model),
            cost: CostTier::Metered,
            available: input.has_huggingface_key,
            note: if input.has_huggingface_key {
                "Inference Providers router".into()
            } else {
                "no API key set".into()
            },
        },
        Brain {
            id: "anthropic-api".into(),
            label: format!("Anthropic API · {}", input.anthropic_model),
            cost: CostTier::Metered,
            available: input.has_api_key,
            note: if input.has_api_key {
                "per-token (vangnet)".into()
            } else {
                "no API key set".into()
            },
        },
        Brain {
            id: "openai-api".into(),
            label: format!("OpenAI API · {}", input.openai_model),
            cost: CostTier::Metered,
            available: input.has_openai_key,
            note: if input.has_openai_key {
                "per-token".into()
            } else {
                "no API key set".into()
            },
        },
        Brain {
            id: "deepseek-api".into(),
            label: format!("DeepSeek API · {}", input.deepseek_model),
            cost: CostTier::Metered,
            available: input.has_deepseek_key,
            note: if input.has_deepseek_key {
                "per-token (cheap)".into()
            } else {
                "no API key set".into()
            },
        },
        Brain {
            id: "ollama".into(),
            label: format!("Ollama local · {}", input.ollama_model),
            cost: CostTier::Local,
            available: ollama_available,
            note: if ollama_available {
                format!("{} local model(s)", ollama_models.len())
            } else {
                "ollama not running".into()
            },
        },
    ]
}

fn host_info() -> HostInfo {
    use sysinfo::System;
    let sys = System::new_all();
    let cpu = sys
        .cpus()
        .first()
        .map(|c| c.brand().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let cores = sys.cpus().len();
    let mem_gb = sys.total_memory() as f32 / 1024.0 / 1024.0 / 1024.0;
    let arch = std::env::consts::ARCH.to_string();
    let os = System::long_os_version()
        .or_else(System::name)
        .unwrap_or_else(|| std::env::consts::OS.to_string());
    let gpu = if std::env::consts::OS == "macos" && arch == "aarch64" {
        "Apple Silicon (integrated GPU)".into()
    } else {
        "unknown".into()
    };
    HostInfo {
        os,
        arch,
        cpu,
        cpu_cores: cores,
        mem_total_gb: (mem_gb * 10.0).round() / 10.0,
        gpu,
    }
}

/// Run `bin arg` and return its first stdout line, or `None` if it isn't there.
async fn probe_version(bin: &str, arg: &str) -> Option<String> {
    let out = Command::new(bin).arg(arg).output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

async fn probe_ollama_models() -> Vec<(String, bool)> {
    match Command::new("ollama").arg("list").output().await {
        Ok(out) if out.status.success() => parse_ollama_list(&String::from_utf8_lossy(&out.stdout)),
        _ => Vec::new(),
    }
}

/// Parse `ollama list` (header row then `NAME  ID  SIZE  MODIFIED`) → model
/// names, each with whether it is on this host. Per Ollama's `ListHandler`
/// (cmd/cmd.go, v0.40) SIZE is `-` for a model with a `remote_model` (a
/// cloud model) and `format.HumanBytes` (`2.0 GB`, `0 B`) otherwise: only a
/// positive size in MB, GB or TB counts as on this host. Any other header
/// than exactly `NAME ID SIZE MODIFIED` is a format this does not know: then
/// no model is on this host.
fn parse_ollama_list(stdout: &str) -> Vec<(String, bool)> {
    let mut lines = stdout.lines();
    let known = lines.next().is_some_and(|header| {
        header
            .split_whitespace()
            .eq(["NAME", "ID", "SIZE", "MODIFIED"])
    });
    lines
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let name = words.first()?;
            let on_host = known
                && match words.get(2..4) {
                    Some([size, unit]) => {
                        size.parse::<f64>().is_ok_and(|size| size > 0.0)
                            && matches!(*unit, "MB" | "GB" | "TB")
                    }
                    _ => false,
                };
            Some((name.to_string(), on_host))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> CollectInput {
        CollectInput {
            llm_provider: "claude-cli".into(),
            claude_cli_bin: "claude".into(),
            has_api_key: true,
            anthropic_model: "claude-sonnet-5".into(),
            anthropic_model_hard: "claude-opus-5".into(),
            anthropic_model_cheap: "claude-haiku-4-5".into(),
            ollama_model: "llama3.2".into(),
            has_openai_key: true,
            openai_model: "gpt-4o".into(),
            openai_model_hard: "gpt-4o".into(),
            openai_model_cheap: "gpt-4o-mini".into(),
            has_deepseek_key: true,
            deepseek_model: "deepseek-chat".into(),
            deepseek_model_hard: "deepseek-reasoner".into(),
            deepseek_model_cheap: "deepseek-chat".into(),
            has_xai_key: true,
            xai_model: "grok-test".into(),
            xai_model_hard: "grok-test".into(),
            xai_model_cheap: "grok-mini-test".into(),
            has_zai_key: true,
            zai_model: "glm-test".into(),
            zai_model_hard: "glm-test".into(),
            zai_model_cheap: "glm-mini-test".into(),
            has_ollama_cloud_key: false,
            ollama_cloud_model: String::new(),
            ollama_cloud_model_hard: String::new(),
            ollama_cloud_model_cheap: String::new(),
            has_openrouter_key: true,
            openrouter_model: "vendor/default".into(),
            openrouter_model_hard: "vendor/hard".into(),
            openrouter_model_cheap: "vendor/cheap".into(),
            has_huggingface_key: true,
            huggingface_model: "org/default".into(),
            huggingface_model_hard: "org/hard".into(),
            huggingface_model_cheap: "org/cheap".into(),
            policy_models: vec![],
            speech_provider: "whisper".into(),
            whisper_model: Some("models/ggml-base.bin".into()),
            active_brain: "claude-cli:…→anthropic:…".into(),
        }
    }

    fn brain<'a>(brains: &'a [Brain], id: &str) -> &'a Brain {
        brains.iter().find(|b| b.id == id).expect("brain present")
    }

    #[test]
    fn parses_ollama_list() {
        let out = "NAME            ID          SIZE    MODIFIED\nllama3.2:latest a1b2  2.0 GB  2 days ago\nqwen2.5:7b   c3d4  4.7 GB  1 week ago\n";
        let on_host = |name: &str| (name.to_string(), true);
        assert_eq!(
            parse_ollama_list(out),
            vec![on_host("llama3.2:latest"), on_host("qwen2.5:7b")]
        );
    }

    #[test]
    fn only_ollama_models_with_a_size_are_on_this_host() {
        let out = "NAME    ID    SIZE    MODIFIED\n\
                   gpt-oss:120b-cloud    569662207105    -    3 days ago\n\
                   llama3.2:latest    a80c4f17acd5    2.0 GB    2 weeks ago\n\
                   tiny:latest    b1    512 KB    1 day ago\n\
                   empty:latest    c2    0 B    1 day ago\n\
                   odd:latest    d3    12 XB    1 day ago\n\
                   short:latest\n";
        let listed = parse_ollama_list(out);
        let on_host = |name: &str| listed.iter().find(|(n, _)| n == name).unwrap().1;
        assert!(on_host("llama3.2:latest"));
        for cloud in [
            "gpt-oss:120b-cloud",
            "tiny:latest",
            "empty:latest",
            "odd:latest",
            "short:latest",
        ] {
            assert!(!on_host(cloud), "{cloud}");
        }
        // A header this does not know: nothing is on this host.
        for header in [
            "NAME    ID    SIZE    MODIFIED    REMOTE",
            "NAME    SIZE    MODIFIED",
            "name    id    size    modified",
            "",
        ] {
            let other =
                format!("{header}\nllama3.2:latest    a80c4f17acd5    2.0 GB    2 weeks ago\n");
            let listed = parse_ollama_list(&other);
            assert!(listed.iter().all(|(_, on_host)| !on_host), "{header}");
        }
        let models = derive_models(&input(), true, &listed);
        let entry = |id: &str| models.iter().find(|m| m.id == id).unwrap();
        assert!(entry("llama3.2:latest").on_host);
        assert_eq!(entry("llama3.2:latest").cost, ModelCost::Local);
        assert!(!entry("gpt-oss:120b-cloud").on_host);
        assert_ne!(entry("gpt-oss:120b-cloud").cost, ModelCost::Local);
        // No other backend is ever on this host, the plan route included.
        assert!(models
            .iter()
            .filter(|m| m.backend != "ollama")
            .all(|m| !m.on_host));
    }

    #[test]
    fn brains_reflect_availability_and_cost() {
        let brains = derive_brains(&input(), true, true, &["llama3.2:latest".to_string()]);
        let cli = brain(&brains, "claude-cli");
        assert_eq!(cli.cost, CostTier::Plan);
        assert!(cli.available);
        assert_eq!(brain(&brains, "anthropic-api").cost, CostTier::Metered);
        assert!(brain(&brains, "anthropic-api").available); // has_api_key
        assert!(brain(&brains, "openai-api").available); // has_openai_key
        assert!(brain(&brains, "deepseek-api").available); // has_deepseek_key
        assert_eq!(brain(&brains, "openrouter-api").cost, CostTier::Metered);
        assert!(brain(&brains, "openrouter-api").available); // has_openrouter_key
        assert_eq!(brain(&brains, "ollama").cost, CostTier::Local);
        assert!(brain(&brains, "ollama").available); // one ollama model present
        assert_eq!(brain(&brains, "codex-cli").cost, CostTier::Plan);
        assert!(brain(&brains, "codex-cli").available); // worker socket enabled
    }

    #[test]
    fn missing_tools_are_unavailable() {
        let mut i = input();
        i.has_api_key = false;
        i.has_openai_key = false;
        i.has_deepseek_key = false;
        let brains = derive_brains(&i, false, false, &[]);
        assert!(!brain(&brains, "claude-cli").available); // no claude binary
        assert!(!brain(&brains, "codex-cli").available); // worker socket off
        assert!(brain(&brains, "claude-cli").note.contains("not found"));
        assert!(!brain(&brains, "anthropic-api").available); // no api key
        assert!(!brain(&brains, "openai-api").available); // no openai key
        assert!(!brain(&brains, "deepseek-api").available); // no deepseek key
        assert!(!brain(&brains, "ollama").available); // no ollama models
    }

    #[test]
    fn model_catalog_classes_and_dedups() {
        let models = derive_models(&input(), true, &[("llama3.2:latest".to_string(), true)]);
        let get = |id: &str| models.iter().find(|m| m.id == id).expect("model present");
        // Class by tier role, sharpened for reasoners.
        assert_eq!(get("claude-haiku-4-5").class, ModelClass::Light);
        assert_eq!(get("claude-opus-5").class, ModelClass::Heavy);
        assert_eq!(get("deepseek-reasoner").class, ModelClass::Reasoning);
        // DeepSeek is cheap across the board; Ollama is local.
        assert_eq!(get("deepseek-chat").cost, ModelCost::Cheap);
        assert_eq!(get("llama3.2:latest").cost, ModelCost::Local);
        // gpt-4o is default==hard for this config → appears once.
        assert_eq!(models.iter().filter(|m| m.id == "gpt-4o").count(), 1);
    }

    #[test]
    fn model_catalog_marks_unkeyed_providers_unavailable() {
        let mut i = input();
        i.has_openai_key = false;
        let models = derive_models(&i, true, &[]);
        // Known models stay visible ("ecosystem"), just flagged unavailable.
        let openai: Vec<_> = models
            .iter()
            .filter(|m| m.backend == "openai-api")
            .collect();
        assert!(!openai.is_empty());
        assert!(openai.iter().all(|m| !m.available));
        assert!(models
            .iter()
            .filter(|m| m.backend == "anthropic-api")
            .all(|m| m.available));
    }

    #[tokio::test]
    async fn collect_always_succeeds() {
        // Even with bogus tool names, collection returns a populated registry.
        let mut i = input();
        i.claude_cli_bin = "definitely-not-a-real-binary-xyz".into();
        let reg = collect(&i).await;
        assert_eq!(reg.brains.len(), 11);
        assert!(reg.brains.iter().any(|brain| brain.id == "huggingface"));
        assert!(reg.host.cpu_cores >= 1);
        assert!(!reg.host.os.is_empty());
    }
}
