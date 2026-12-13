use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    io::{self, IsTerminal, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use wait_timeout::ChildExt;

use crate::devices;
use crate::logs::{parse_lines, sanitize, LogRecord};
use crate::session::{BrokerRequest, SessionManager};

const ADMIN: &str = "/usr/local/sbin/jarvis";
const CORE_ADMIN_BINARY: &str = "/usr/bin/jarvis-core-admin";
const CORE_ADMIN_VERSION: &str = "/usr/share/jarvis-core-admin/version";
const HOUSEKEEPING_STATE: &str = "/var/lib/jarvis-housekeeping/last-run.json";
const PKEXEC: &str = "/usr/bin/pkexec";
const PTYXIS: &str = "/usr/bin/ptyxis";
const GNOME_TERMINAL: &str = "/usr/bin/gnome-terminal";
const OUTPUT_LIMIT: usize = 1_048_576;
// Deliberately unbounded in practice: after pkexec the child runs as root, so
// this unprivileged app cannot kill it (EPERM) and a timeout would only
// misreport a migration that keeps running. The updater bounds its own steps.
const MIGRATE_WAIT: Duration = Duration::from_secs(u32::MAX as u64);

type AdminResult<T> = Result<T, String>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogService {
    Core,
    Surrealdb,
    ConfigBroker,
    CodexBroker,
    Opensandbox,
    Updater,
    AgentsUpdater,
}

impl LogService {
    fn cli_name(&self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Surrealdb => "surrealdb",
            Self::ConfigBroker => "config-broker",
            Self::CodexBroker => "codex-broker",
            Self::Opensandbox => "opensandbox",
            Self::Updater => "updater",
            Self::AgentsUpdater => "agents-updater",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LogQuery {
    pub service: LogService,
    pub lines: u16,
}

#[derive(Debug, Serialize)]
pub struct LogResponse {
    pub unit: String,
    pub records: Vec<LogRecord>,
}

#[derive(Debug, Serialize)]
pub struct RuntimeStatus {
    pub running_version: String,
    pub installed_version: Option<String>,
    pub restart_required: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum UpdateMutation {
    Latest,
    InstallVersion { version: String },
    Rollback,
    Migrate { version: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelProvider {
    AnthropicApi,
    OpenaiApi,
    DeepseekApi,
    XaiApi,
    ZaiApi,
    OllamaCloud,
    OpenrouterApi,
    OllamaLocal,
    ClaudeCli,
    CodexCli,
    Huggingface,
}

impl ModelProvider {
    fn cli_name(&self) -> &'static str {
        match self {
            Self::AnthropicApi => "anthropic-api",
            Self::OpenaiApi => "openai-api",
            Self::DeepseekApi => "deepseek-api",
            Self::XaiApi => "xai-api",
            Self::ZaiApi => "zai-api",
            Self::OllamaCloud => "ollama-cloud",
            Self::OpenrouterApi => "openrouter-api",
            Self::OllamaLocal => "ollama-local",
            Self::ClaudeCli => "claude-cli",
            Self::CodexCli => "codex-cli",
            Self::Huggingface => "huggingface",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ModelMutation {
    Refresh {
        #[serde(default)]
        provider: Option<ModelProvider>,
    },
    Enable {
        provider: ModelProvider,
        model: String,
    },
    Disable {
        provider: ModelProvider,
        model: String,
    },
    SetRoute {
        provider: ModelProvider,
        model: String,
        route: String,
    },
    /// Record an exact subscription pair as discovered (disabled).
    Register {
        provider: ModelProvider,
        model: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteTier {
    Cheap,
    Default,
    Hard,
}

impl RouteTier {
    fn cli_name(self) -> &'static str {
        match self {
            Self::Cheap => "cheap",
            Self::Default => "default",
            Self::Hard => "hard",
        }
    }
}

/// Providers a routed chain may name (`jarvis_llm::ROUTING_PROVIDERS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RouteProvider {
    AnthropicApi,
    OpenaiApi,
    DeepseekApi,
    XaiApi,
    ZaiApi,
    Ollama,
    OllamaCloud,
    OpenrouterApi,
    Huggingface,
    ClaudeCli,
    CodexCli,
}

impl RouteProvider {
    fn cli_name(self) -> &'static str {
        match self {
            Self::AnthropicApi => "anthropic-api",
            Self::OpenaiApi => "openai-api",
            Self::DeepseekApi => "deepseek-api",
            Self::XaiApi => "xai-api",
            Self::ZaiApi => "zai-api",
            Self::Ollama => "ollama",
            Self::OllamaCloud => "ollama-cloud",
            Self::OpenrouterApi => "openrouter-api",
            Self::Huggingface => "huggingface",
            Self::ClaudeCli => "claude-cli",
            Self::CodexCli => "codex-cli",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouteEntry {
    pub provider: RouteProvider,
    pub model: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PaidApi {
    Allowed,
    Off,
}

impl PaidApi {
    fn cli_name(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Off => "off",
        }
    }
}

/// Owner opt-in for provider-hosted web search: `on` for explicit Research
/// requests, `auto` also after an answer the classifier marks as research.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResearchWebSearch {
    #[default]
    Off,
    On,
    Auto,
}

impl ResearchWebSearch {
    fn cli_name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TierRoute {
    pub chain: Vec<RouteEntry>,
    pub metered_after_subscription: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRouting {
    pub version: u32,
    pub paid_api: PaidApi,
    pub tiers: BTreeMap<RouteTier, TierRoute>,
    /// Omitted by the CLI when off.
    #[serde(default)]
    pub research_web_search: ResearchWebSearch,
}

/// `jarvis --json models route list`: the stored document, or why Core
/// cannot use it (Core then runs the built-in order without paid APIs).
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingReport {
    pub routing: Option<ModelRouting>,
    pub routing_unavailable_reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum RouteMutation {
    Set {
        tier: RouteTier,
        chain: Vec<RouteEntry>,
        metered_after_subscription: bool,
    },
    Reset {
        tier: RouteTier,
    },
    PaidApi {
        state: PaidApi,
    },
    ResearchWebSearch {
        state: ResearchWebSearch,
    },
}

const MAX_ROUTE_CHAIN: usize = 9;

/// Fixed `jarvis models register …` argv. Subscriptions have no model
/// catalog, so the owner records the exact pair; it stays disabled.
fn register_arguments(provider: ModelProvider, model: String) -> AdminResult<Vec<String>> {
    if !matches!(provider, ModelProvider::ClaudeCli | ModelProvider::CodexCli) {
        return Err("only claude-cli and codex-cli models can be registered".to_owned());
    }
    // Same rule as the subscription worker request; never option-like.
    if model.is_empty()
        || model.len() > 80
        || model.starts_with('-')
        || !model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err("model identifier contains unsupported characters".to_owned());
    }
    Ok(vec![
        "models".to_owned(),
        "register".to_owned(),
        provider.cli_name().to_owned(),
        model,
    ])
}

/// Fixed `jarvis models route …` argv. The trusted helper validates the full
/// document again and requires every pair to be discovered.
fn route_mutation_arguments(request: RouteMutation) -> AdminResult<Vec<String>> {
    let mut args = vec!["models".to_owned(), "route".to_owned()];
    match request {
        RouteMutation::Set {
            tier,
            chain,
            metered_after_subscription,
        } => {
            if chain.is_empty() || chain.len() > MAX_ROUTE_CHAIN {
                return Err("a tier chain has 1 to 9 entries".to_owned());
            }
            args.extend(["set".to_owned(), tier.cli_name().to_owned()]);
            for (index, entry) in chain.iter().enumerate() {
                validate_model(&entry.model)?;
                // Never let a model id look like an option to the CLI.
                if entry.model.starts_with('-') {
                    return Err("model identifier contains unsupported characters".to_owned());
                }
                if chain[..index].contains(entry) {
                    return Err("a tier chain cannot repeat a model".to_owned());
                }
                args.extend([entry.provider.cli_name().to_owned(), entry.model.clone()]);
            }
            if metered_after_subscription {
                args.push("--metered-after-subscription".to_owned());
            }
        }
        RouteMutation::Reset { tier } => {
            args.extend(["reset".to_owned(), tier.cli_name().to_owned()]);
        }
        RouteMutation::PaidApi { state } => {
            args.extend(["paid-api".to_owned(), state.cli_name().to_owned()]);
        }
        RouteMutation::ResearchWebSearch { state } => {
            args.extend([
                "research-web-search".to_owned(),
                state.cli_name().to_owned(),
            ]);
        }
    }
    Ok(args)
}

#[derive(Debug, Serialize)]
pub struct OperationResult {
    pub success: bool,
    pub summary: String,
    pub detail: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AgentBundle {
    pub id: String,
    pub agent_count: usize,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct StatusReport {
    pub release: Option<String>,
    pub services: BTreeMap<String, String>,
    pub updater_enabled: String,
    pub agent_bundle: Option<AgentBundle>,
}

#[derive(Debug, Serialize)]
pub struct OverviewResponse {
    pub status: StatusReport,
    pub update: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub checks: BTreeMap<String, String>,
    pub verification: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ServiceRecord {
    pub name: String,
    pub state: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ModelRecord {
    pub provider: String,
    pub model: String,
    pub enabled: bool,
    pub source: String,
    #[serde(default)]
    pub route: Option<String>,
    #[serde(default = "unknown_price_status")]
    pub price_status: String,
    #[serde(default)]
    pub input_per_million_usd: Option<f64>,
    #[serde(default)]
    pub cache_read_per_million_usd: Option<f64>,
    #[serde(default)]
    pub output_per_million_usd: Option<f64>,
    #[serde(default)]
    pub pricing_source: String,
    #[serde(default)]
    pub pricing_updated_at: String,
    #[serde(default)]
    pub pricing_notes: String,
}

fn unknown_price_status() -> String {
    "unknown".to_owned()
}

#[derive(Debug, Deserialize)]
struct ModelPolicy {
    models: Vec<ModelRecord>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct UsageReport {
    pub period: String,
    pub generated_at_unix: u64,
    pub budget_eur: f64,
    pub spent_eur: f64,
    pub remaining_eur: f64,
    pub over_budget: bool,
    pub reserved_eur: f64,
    pub remaining_hard_eur: f64,
    pub above_soft_budget: bool,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    pub by_backend: Vec<UsageRow>,
    pub by_model: Vec<UsageRow>,
    pub daily: Vec<DailyUsageRow>,
    /// Analysis fields from newer Core releases. `None` (absent on an older
    /// Core, or `null` for a dimension Core does not instrument yet) means
    /// "not measured", never a measured zero.
    #[serde(default)]
    pub failures: Option<u64>,
    #[serde(default)]
    pub fallbacks: Option<u64>,
    #[serde(default)]
    pub latency_p50_ms: Option<u64>,
    #[serde(default)]
    pub latency_p95_ms: Option<u64>,
    #[serde(default)]
    pub by_agent: Option<Vec<AgentUsageRow>>,
    #[serde(default)]
    pub failures_by_category: Option<Vec<FailureCountRow>>,
    pub pricing: PricingSummary,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct UsageRow {
    pub backend: String,
    pub model: Option<String>,
    pub spent_eur: f64,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub failures: Option<u64>,
    #[serde(default)]
    pub fallbacks: Option<u64>,
    /// Per backend only; model rows carry no latency.
    #[serde(default)]
    pub latency_p50_ms: Option<u64>,
    #[serde(default)]
    pub latency_p95_ms: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct AgentUsageRow {
    pub agent_id: String,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub spent_eur: f64,
    #[serde(default)]
    pub failures: Option<u64>,
    #[serde(default)]
    pub fallbacks: Option<u64>,
    #[serde(default)]
    pub latency_p50_ms: Option<u64>,
    #[serde(default)]
    pub latency_p95_ms: Option<u64>,
    #[serde(default)]
    pub last_used: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct FailureCountRow {
    pub category: String,
    pub requests: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct DailyUsageRow {
    pub day: String,
    pub spent_eur: f64,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PricingSummary {
    pub source: String,
    pub updated_at: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CredentialRecord {
    pub provider: String,
    pub configured: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AiAccountRecord {
    pub provider: String,
    pub worker: String,
    pub state: String,
    pub billing: String,
    pub runtime: String,
    /// The retired `jarvis-codex-chat` identity or state still exists.
    #[serde(default)]
    pub legacy_identity: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AiAccountProvider {
    Claude,
    Codex,
}

impl AiAccountProvider {
    fn cli_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AiAccountAction {
    Connect,
    Test,
    Reconnect,
    Disconnect,
}

impl AiAccountAction {
    fn cli_name(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Test => "test",
            Self::Reconnect => "reconnect",
            Self::Disconnect => "disconnect",
        }
    }
}

/// Only the Claude worker socket is managed from the app.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AiWorkerProvider {
    Claude,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AiWorkerAction {
    Enable,
    Disable,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AiWorkerRequest {
    pub provider: AiWorkerProvider,
    pub action: AiWorkerAction,
}

impl AiWorkerRequest {
    fn arguments(self) -> Vec<&'static str> {
        let action = match self.action {
            AiWorkerAction::Enable => "enable",
            AiWorkerAction::Disable => "disable",
        };
        let provider = match self.provider {
            AiWorkerProvider::Claude => "claude",
        };
        vec![ADMIN, "accounts", "worker", action, provider]
    }
}

/// Sanitized official Claude Code runtime state; versions are strict
/// `MAJOR.MINOR.PATCH` and nothing else from the release service is kept.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeRuntimeStatus {
    pub provider: String,
    pub installed: bool,
    pub version: Option<String>,
    pub gate_ok: bool,
    pub safe_ownership: bool,
    pub latest_stable: Option<String>,
    pub update_available: bool,
    pub rollback_available: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeChannel {
    Stable,
    Latest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ClaudeRuntimeMutation {
    Install { channel: RuntimeChannel },
    // A struct variant so `deny_unknown_fields` also rejects extra fields here.
    Rollback {},
}

/// `jarvis --json laya status`. The CLI compiles in the reviewed pins, so
/// unknown fields and unexpected values are rejected.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LayaStatus {
    pub installed: bool,
    pub laya_version: String,
    pub model_revision: String,
    pub socket_enabled: String,
    pub socket_active: String,
    pub service_active: String,
    pub mode: String,
    pub last_probe: Option<LayaProbe>,
    pub download_bytes: u64,
    pub disk_bytes: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LayaProbe {
    pub at: u64,
    pub ok: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LayaMode {
    Off,
    Shadow,
    Primary,
}

/// Sanitized official Codex CLI runtime state; versions are strict
/// `MAJOR.MINOR.PATCH` and nothing else from the release service is kept.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexRuntimeStatus {
    pub provider: String,
    pub installed: bool,
    pub version: Option<String>,
    pub safe_ownership: bool,
    pub latest: Option<String>,
    pub update_available: bool,
    pub rollback_available: bool,
    pub cosign_available: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum LayaMutation {
    // Struct variants so `deny_unknown_fields` also rejects extra fields.
    Install {},
    Enable {},
    Disable {},
    Mode { mode: LayaMode },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum CodexRuntimeMutation {
    InstallLatest {},
    InstallVersion { version: String },
    Rollback {},
}

/// `jarvis --json persona status`: hashes, sizes, times and fixed validation
/// messages only. The CLI never emits persona text; unknown fields are
/// rejected so nothing else can reach the webview.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaStatus {
    pub max_bytes: u64,
    pub installed: Option<PersonaVersion>,
    pub candidate: Option<PersonaCandidate>,
    pub candidate_error: Option<String>,
    pub history: Vec<PersonaVersion>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaVersion {
    pub sha256: String,
    pub bytes: u64,
    /// Unix time of the last change; for history entries, the last use.
    pub modified: u64,
    /// A problem code from `persona_problem_code` once validated.
    pub problem: Option<String>,
    /// Only history entries carry this flag.
    #[serde(default)]
    pub installed: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaCandidate {
    pub commit: String,
    pub signature: PersonaSignature,
    pub sha256: Option<String>,
    pub bytes: Option<u64>,
    pub problem: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonaSignature {
    Verified,
    Untrusted,
    NoAllowedSigners,
}

/// Owner persona mutations. The only input is a full SHA-256 the owner saw in
/// `persona_status`; the source checkout is fixed on the privileged side.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum PersonaMutation {
    Install { expect_sha256: String },
    Rollback { to_sha256: String },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialProvider {
    Anthropic,
    Openai,
    Deepseek,
    Xai,
    Zai,
    OllamaCloud,
    Openrouter,
    Huggingface,
    Jev,
}

impl CredentialProvider {
    fn cli_name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Openai => "openai",
            Self::Deepseek => "deepseek",
            Self::Xai => "xai",
            Self::Zai => "zai",
            Self::OllamaCloud => "ollama-cloud",
            Self::Openrouter => "openrouter",
            Self::Huggingface => "huggingface",
            Self::Jev => "jev",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::Openai => "OpenAI",
            Self::Deepseek => "DeepSeek",
            Self::Xai => "xAI",
            Self::Zai => "Z.ai",
            Self::OllamaCloud => "Ollama Cloud",
            Self::Openrouter => "OpenRouter",
            Self::Huggingface => "Hugging Face",
            Self::Jev => "TypeSafe Jev",
        }
    }

    fn from_os(value: &OsStr) -> Option<Self> {
        match value.to_str()? {
            "anthropic" => Some(Self::Anthropic),
            "openai" => Some(Self::Openai),
            "deepseek" => Some(Self::Deepseek),
            "xai" => Some(Self::Xai),
            "zai" => Some(Self::Zai),
            "ollama-cloud" => Some(Self::OllamaCloud),
            "openrouter" => Some(Self::Openrouter),
            "huggingface" => Some(Self::Huggingface),
            "jev" => Some(Self::Jev),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct UpdateEnvelope {
    values: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct RawLogResponse {
    unit: String,
    lines: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SafeManifest {
    version: u32,
    bundle_id: String,
    agents: Vec<SafeManifestEntry>,
}

#[derive(Debug, Deserialize)]
struct SafeManifestEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    model_policy: Option<String>,
    #[serde(default)]
    profile_lines: Option<u32>,
    #[serde(default)]
    source_updated_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AgentRecord {
    pub id: String,
    pub name: String,
    pub group: String,
    pub model_policy: Option<String>,
    pub profile_lines: Option<u32>,
    pub source_updated_at: Option<String>,
    pub state: String,
}

#[derive(Debug, Serialize)]
pub struct AgentsResponse {
    pub bundle: AgentBundle,
    pub manifest_bundle: Option<String>,
    pub agents: Vec<AgentRecord>,
}

#[derive(Debug, Serialize)]
pub struct SystemResponse {
    pub values: Vec<(String, String)>,
}

pub fn root_guard() -> AdminResult<()> {
    if unsafe { libc::geteuid() } == 0 {
        Err(
            "Jarvis Core Administration must run as the normal desktop user, never as root"
                .to_owned(),
        )
    } else {
        Ok(())
    }
}

/// The app holds the pipes of the authenticated root broker. A dumpable process
/// lets any other process of the desktop user reopen them through
/// `/proc/<pid>/fd` and send root operations without the password.
pub fn mark_non_dumpable() -> AdminResult<()> {
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(format!(
            "could not protect the administration session: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

pub fn overview(session: &SessionManager) -> AdminResult<OverviewResponse> {
    let status = status(session)?;
    let update = update_values(session, false).ok();
    Ok(OverviewResponse { status, update })
}

pub fn health(session: &SessionManager, run_verification: bool) -> AdminResult<HealthResponse> {
    let status = status(session)?;
    let verification = if run_verification {
        let output = session.run(BrokerRequest::Health)?;
        let value: serde_json::Value = parse_json(&output.stdout)?;
        Some(
            if value.get("healthy").and_then(serde_json::Value::as_bool) == Some(true) {
                "passed".to_owned()
            } else {
                "failed".to_owned()
            },
        )
    } else {
        None
    };
    let mut checks = status.services;
    checks.insert("Updater".to_owned(), status.updater_enabled);
    Ok(HealthResponse {
        checks,
        verification,
    })
}

pub fn services(session: &SessionManager) -> AdminResult<Vec<ServiceRecord>> {
    Ok(status(session)?
        .services
        .into_iter()
        .map(|(name, state)| ServiceRecord { name, state })
        .collect())
}

pub fn update_status(
    session: &SessionManager,
    check: bool,
) -> AdminResult<BTreeMap<String, String>> {
    update_values(session, check)
}

pub fn update_mutation(
    session: &SessionManager,
    request: UpdateMutation,
) -> AdminResult<OperationResult> {
    if let UpdateMutation::Migrate { version } = &request {
        return migrate(session, version);
    }
    operation(
        session.run(BrokerRequest::UpdateMutation { request })?,
        "Core operation completed",
    )
}

/// A schema migration never uses the retained broker grant: like device
/// management it starts a fresh PolicyKit authentication (`auth_admin`, never
/// `_keep`), even while this application's session is unlocked.
fn migrate(session: &SessionManager, version: &str) -> AdminResult<OperationResult> {
    root_guard()?;
    session.require_active()?;
    let args = migrate_arguments(version)?;
    verify_root_executable(ADMIN)?;
    devices::verify_installed_policy()?;
    operation(
        run_checked_command(PKEXEC, &args, MIGRATE_WAIT)?,
        "Core schema migration completed",
    )
}

fn migrate_arguments(version: &str) -> AdminResult<Vec<&str>> {
    validate_version(version)?;
    Ok(vec![ADMIN, "update", "--migrate", version, "--yes"])
}

pub fn agents(session: &SessionManager) -> AdminResult<AgentsResponse> {
    let bundle: AgentBundle = parse_json(&session.run(BrokerRequest::AgentsStatus)?.stdout)?;
    let output = session.run(BrokerRequest::AgentTree)?;
    let manifest: SafeManifest = parse_json(&output.stdout)?;
    let (manifest_bundle, agents) = safe_agent_records(&bundle, manifest)?;
    Ok(AgentsResponse {
        bundle,
        manifest_bundle: Some(manifest_bundle),
        agents,
    })
}

fn safe_agent_records(
    bundle: &AgentBundle,
    manifest: SafeManifest,
) -> AdminResult<(String, Vec<AgentRecord>)> {
    if manifest.version != 1 || manifest.agents.len() > 512 || !safe_id(&manifest.bundle_id) {
        return Err("active agent manifest metadata is invalid".to_owned());
    }
    if manifest.bundle_id != bundle.id {
        return Err("active agent manifest does not match the active bundle".to_owned());
    }
    let agents = manifest
        .agents
        .into_iter()
        .map(|entry| {
            if !safe_id(&entry.id)
                || entry
                    .name
                    .as_deref()
                    .is_some_and(|value| !safe_label(value))
                || entry
                    .group
                    .as_deref()
                    .is_some_and(|value| !safe_label(value))
                || entry
                    .model_policy
                    .as_deref()
                    .is_some_and(|value| !safe_label(value))
                || entry
                    .profile_lines
                    .is_some_and(|value| value == 0 || value > 100_000)
                || entry
                    .source_updated_at
                    .as_deref()
                    .is_some_and(|value| !safe_source_timestamp(value))
            {
                return Err("active agent manifest contains unsafe display metadata".to_owned());
            }
            Ok(AgentRecord {
                name: entry.name.unwrap_or_else(|| entry.id.clone()),
                id: entry.id,
                group: entry.group.unwrap_or_else(|| "Ungrouped".to_owned()),
                model_policy: entry.model_policy,
                profile_lines: entry.profile_lines,
                source_updated_at: entry.source_updated_at,
                state: "active".to_owned(),
            })
        })
        .collect::<AdminResult<Vec<_>>>()?;
    Ok((manifest.bundle_id, agents))
}

pub fn agent_action(session: &SessionManager, update: bool) -> AdminResult<OperationResult> {
    operation(
        session.run(BrokerRequest::AgentAction { update })?,
        if update {
            "Agent update completed"
        } else {
            "Agent check completed"
        },
    )
}

pub fn models(session: &SessionManager) -> AdminResult<Vec<ModelRecord>> {
    Ok(parse_json::<ModelPolicy>(&session.run(BrokerRequest::Models)?.stdout)?.models)
}

#[derive(Debug, Deserialize, Serialize)]
pub struct HfProvidersResponse {
    pub model: String,
    pub routes: Vec<String>,
    pub providers: Vec<HfProviderRecord>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct HfProviderRecord {
    pub provider: String,
    pub status: String,
    pub context_length: Option<u64>,
    pub input_per_million_usd: Option<f64>,
    pub output_per_million_usd: Option<f64>,
    pub supports_tools: Option<bool>,
    pub supports_structured_output: Option<bool>,
    pub first_token_latency_ms: Option<f64>,
    pub throughput: Option<f64>,
}

pub fn model_providers(
    session: &SessionManager,
    model: String,
) -> AdminResult<HfProvidersResponse> {
    validate_model(&model)?;
    parse_json(&session.run(BrokerRequest::ModelProviders { model })?.stdout)
}

pub fn usage(session: &SessionManager) -> AdminResult<UsageReport> {
    parse_json(&session.run(BrokerRequest::Usage)?.stdout)
}

pub fn model_mutation(
    session: &SessionManager,
    request: ModelMutation,
) -> AdminResult<OperationResult> {
    operation(
        session.run(BrokerRequest::ModelMutation { request })?,
        "Model policy updated",
    )
}

pub fn model_routes(session: &SessionManager) -> AdminResult<RoutingReport> {
    parse_json(&session.run(BrokerRequest::ModelRoutes)?.stdout)
}

pub fn model_route_mutation(
    session: &SessionManager,
    request: RouteMutation,
) -> AdminResult<OperationResult> {
    operation(
        session.run(BrokerRequest::ModelRouteMutation { request })?,
        "Model routing updated",
    )
}

pub fn credentials(session: &SessionManager) -> AdminResult<Vec<CredentialRecord>> {
    parse_json(&session.run(BrokerRequest::Credentials)?.stdout)
}

pub fn ai_accounts(session: &SessionManager) -> AdminResult<Vec<AiAccountRecord>> {
    validate_ai_accounts(parse_json(&session.run(BrokerRequest::Accounts)?.stdout)?)
}

/// Exactly one row per known login, each with its fixed worker identity.
fn validate_ai_accounts(rows: Vec<AiAccountRecord>) -> AdminResult<Vec<AiAccountRecord>> {
    let providers: std::collections::BTreeSet<&str> =
        rows.iter().map(|row| row.provider.as_str()).collect();
    if rows.len() != 2
        || providers.len() != rows.len()
        || rows.iter().any(|row| {
            !matches!(
                (row.provider.as_str(), row.worker.as_str()),
                ("claude", "jarvis-claude") | ("codex", "jarvis-codex")
            ) || (row.legacy_identity && row.provider != "codex")
                || !matches!(
                    row.state.as_str(),
                    "connected"
                        | "logged_out"
                        | "runtime_missing"
                        | "wrong_auth_mode"
                        | "incompatible_runtime"
                        | "host_unsupported"
                        | "unhealthy"
                )
                || !matches!(
                    row.billing.as_str(),
                    "subscription" | "unverified" | "overage_unverified"
                )
                || !matches!(
                    row.runtime.as_str(),
                    "inactive" | "socket_ready" | "active" | "unavailable"
                )
        })
    {
        return Err("AI account status contained unexpected metadata".to_owned());
    }
    Ok(rows)
}

pub fn claude_runtime(session: &SessionManager) -> AdminResult<ClaudeRuntimeStatus> {
    validate_claude_runtime(parse_json(
        &session.run(BrokerRequest::ClaudeRuntime)?.stdout,
    )?)
}

/// `MAJOR.MINOR.PATCH`, ASCII digits only.
fn strict_runtime_version(version: &str) -> bool {
    let parts = version.split('.').collect::<Vec<_>>();
    parts.len() == 3
        && parts.iter().all(|part| {
            (1..=9).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn validate_claude_runtime(status: ClaudeRuntimeStatus) -> AdminResult<ClaudeRuntimeStatus> {
    let strict = |version: &Option<String>| version.as_deref().is_none_or(strict_runtime_version);
    if status.provider != "claude" || !strict(&status.version) || !strict(&status.latest_stable) {
        return Err("Claude runtime status contained unexpected metadata".to_owned());
    }
    Ok(status)
}

pub fn claude_runtime_mutation(
    session: &SessionManager,
    request: ClaudeRuntimeMutation,
) -> AdminResult<OperationResult> {
    let summary = match request {
        ClaudeRuntimeMutation::Install { .. } => "Claude Code runtime installed and verified",
        ClaudeRuntimeMutation::Rollback {} => "Previous Claude Code runtime restored",
    };
    operation(
        session.run(BrokerRequest::ClaudeRuntimeMutation { request })?,
        summary,
    )
}

/// Fixed argv for each typed runtime request; the channel is the only input.
fn claude_runtime_arguments(request: &ClaudeRuntimeMutation) -> (Vec<String>, Duration) {
    let fixed = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    match request {
        ClaudeRuntimeMutation::Install { channel } => (
            fixed(&[
                "accounts",
                "runtime",
                "install",
                "claude",
                "--channel",
                match channel {
                    RuntimeChannel::Stable => "stable",
                    RuntimeChannel::Latest => "latest",
                },
            ]),
            // Download (bounded by curl at 15 minutes) plus verification and copy.
            Duration::from_secs(1_200),
        ),
        ClaudeRuntimeMutation::Rollback {} => (
            fixed(&["accounts", "runtime", "rollback", "claude"]),
            Duration::from_secs(300),
        ),
    }
}

pub fn laya(session: &SessionManager) -> AdminResult<LayaStatus> {
    validate_laya(parse_json(&session.run(BrokerRequest::Laya)?.stdout)?)
}

fn validate_laya(status: LayaStatus) -> AdminResult<LayaStatus> {
    let state = |value: &str| {
        (1..=32).contains(&value.len())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
    };
    let valid = (1..=16).contains(&status.laya_version.len())
        && status
            .laya_version
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        && status.model_revision.len() == 40
        && status
            .model_revision
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && [
            &status.socket_enabled,
            &status.socket_active,
            &status.service_active,
        ]
        .into_iter()
        .all(|value| state(value))
        && ["off", "shadow", "primary", "unreadable"].contains(&status.mode.as_str());
    if !valid {
        return Err("Laya status contained unexpected metadata".to_owned());
    }
    Ok(status)
}

pub fn codex_runtime(session: &SessionManager) -> AdminResult<CodexRuntimeStatus> {
    validate_codex_runtime(parse_json(
        &session.run(BrokerRequest::CodexRuntime)?.stdout,
    )?)
}

fn validate_codex_runtime(status: CodexRuntimeStatus) -> AdminResult<CodexRuntimeStatus> {
    let strict = |version: &Option<String>| version.as_deref().is_none_or(strict_runtime_version);
    if status.provider != "codex" || !strict(&status.version) || !strict(&status.latest) {
        return Err("Codex runtime status contained unexpected metadata".to_owned());
    }
    Ok(status)
}

pub fn laya_mutation(
    session: &SessionManager,
    request: LayaMutation,
) -> AdminResult<OperationResult> {
    let summary = match request {
        LayaMutation::Install {} => "Laya installed, verified and enabled",
        LayaMutation::Enable {} => "Laya enabled",
        LayaMutation::Disable {} => "Laya turned off",
        LayaMutation::Mode { .. } => "Laya routing mode updated",
    };
    operation(
        session.run(BrokerRequest::LayaMutation { request })?,
        summary,
    )
}

pub fn codex_runtime_mutation(
    session: &SessionManager,
    request: CodexRuntimeMutation,
) -> AdminResult<OperationResult> {
    let summary = match request {
        CodexRuntimeMutation::InstallLatest {} | CodexRuntimeMutation::InstallVersion { .. } => {
            "Codex CLI runtime installed and verified"
        }
        CodexRuntimeMutation::Rollback {} => "Previous Codex CLI runtime restored",
    };
    operation(
        session.run(BrokerRequest::CodexRuntimeMutation { request })?,
        summary,
    )
}

/// Well above the ten versions the history keeps; more are not shown.
const PERSONA_HISTORY_LIMIT: usize = 32;

pub fn persona(session: &SessionManager) -> AdminResult<PersonaStatus> {
    validate_persona_status(parse_json(
        &session.run(BrokerRequest::PersonaStatus)?.stdout,
    )?)
}

fn validate_persona_status(mut status: PersonaStatus) -> AdminResult<PersonaStatus> {
    let invalid = || Err("persona status contained unexpected metadata".to_owned());
    for version in status.installed.iter_mut().chain(&mut status.history) {
        if !valid_sha256(&version.sha256) {
            return invalid();
        }
        version.problem = version.problem.as_deref().map(persona_problem_code);
    }
    if let Some(candidate) = &mut status.candidate {
        if !(1..=40).contains(&candidate.commit.len())
            || !candidate
                .commit
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || candidate
                .sha256
                .as_deref()
                .is_some_and(|hash| !valid_sha256(hash))
        {
            return invalid();
        }
        candidate.problem = candidate.problem.as_deref().map(persona_problem_code);
    }
    status.candidate_error = status.candidate_error.as_deref().map(persona_source_code);
    status.history.truncate(PERSONA_HISTORY_LIMIT);
    Ok(status)
}

/// Maps the CLI's fixed validation messages to stable codes. Anything else
/// becomes `unrecognized`, so no other text is passed on.
fn persona_problem_code(message: &str) -> String {
    match message {
        "persona is empty" => "empty",
        "persona is not valid UTF-8" => "not_utf8",
        "persona contains a control or invisible formatting character" => "control_character",
        "persona must start with a \"# \" heading" => "missing_heading",
        "persona appears to contain a key or token" => "secret_like",
        "content does not match its hash" => "hash_mismatch",
        "persona is writable by group or others" => "unsafe_mode",
        message if message.starts_with("persona exceeds ") => "too_large",
        _ => "unrecognized",
    }
    .to_owned()
}

/// Maps why the CLI could not read the candidate to a stable code; the
/// messages can name host paths, so none of their text is passed on.
fn persona_source_code(message: &str) -> String {
    let code = if message.starts_with("private agent configuration is unavailable")
        || message.starts_with("read private agent configuration")
    {
        "configuration_unavailable"
    } else if message.starts_with("private agent configuration")
        || message.starts_with("private agent checkout path is invalid")
    {
        "configuration_invalid"
    } else if message.starts_with("private agent checkout is unavailable") {
        "checkout_unavailable"
    } else if message.starts_with("private agent checkout path is not root-controlled")
        || message.starts_with("private agent checkout is not root-controlled")
    {
        "checkout_not_root_controlled"
    } else if message.starts_with("private agent checkout is not a Git checkout") {
        "checkout_not_git"
    } else if message.starts_with("private agent checkout has no valid commit") {
        "no_commit"
    } else if message.starts_with("commit ") && message.contains(" has no persona") {
        "no_persona"
    } else {
        "unavailable"
    };
    code.to_owned()
}

pub fn persona_mutation(
    session: &SessionManager,
    request: PersonaMutation,
) -> AdminResult<OperationResult> {
    // Validate before the request reaches the broker; it validates again.
    persona_request(&request)?;
    let rollback = matches!(request, PersonaMutation::Rollback { .. });
    persona_outcome(
        rollback,
        session.run(BrokerRequest::PersonaMutation { request }),
    )
}

/// The CLI prints `jarvis persona: <outcome>` on success and fails with a
/// message that says whether the previous persona was restored.
fn persona_outcome(
    rollback: bool,
    result: AdminResult<ProgramOutput>,
) -> AdminResult<OperationResult> {
    match result {
        Ok(output) if output.stdout.contains("is already installed") => {
            operation(output, "This persona is already installed; nothing changed")
        }
        Ok(output) => operation(
            output,
            if rollback {
                "Persona rolled back and Core is ready"
            } else {
                "Persona installed and Core is ready"
            },
        ),
        // A failed final audit record also quotes the outcome; keep it an error.
        Err(message)
            if message.contains("restored the previous persona")
                && !message.contains("persona audit event failed") =>
        {
            Ok(OperationResult {
                success: false,
                summary: "Core did not become ready; the previous persona was restored".to_owned(),
                detail: message,
            })
        }
        Err(message) => Err(message),
    }
}

/// Fixed argv and wait for a persona mutation. Like a migration it is never
/// killed: the CLI ignores interruptions so that a failed activation still
/// restores the previous persona and writes the final audit record, and a
/// SIGKILL would skip both. The CLI bounds its own steps (installer, Core
/// restart and readiness polling).
fn persona_request(request: &PersonaMutation) -> AdminResult<(Vec<String>, Duration)> {
    let (args, hash) = match request {
        PersonaMutation::Install { expect_sha256 } => {
            (["persona", "install", "--expect-sha256"], expect_sha256)
        }
        PersonaMutation::Rollback { to_sha256 } => (["persona", "rollback", "--to"], to_sha256),
    };
    if !valid_sha256(hash) {
        return Err("persona hash must be a full lowercase SHA-256".to_owned());
    }
    let args = args
        .into_iter()
        .map(str::to_owned)
        .chain([hash.clone(), "--yes".to_owned()])
        .collect();
    Ok((args, MIGRATE_WAIT))
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Fixed argv for each typed Laya request; the mode is the only input.
fn laya_arguments(request: &LayaMutation) -> (Vec<String>, Duration) {
    let fixed = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    match request {
        // About 1.8 GB of downloads (each bounded by curl) plus provisioning.
        LayaMutation::Install {} => (fixed(&["laya", "install"]), Duration::from_secs(3_600)),
        LayaMutation::Enable {} => (fixed(&["laya", "enable"]), Duration::from_secs(600)),
        LayaMutation::Disable {} => (fixed(&["laya", "disable"]), Duration::from_secs(600)),
        LayaMutation::Mode { mode } => (
            fixed(&[
                "laya",
                "mode",
                match mode {
                    LayaMode::Off => "off",
                    LayaMode::Shadow => "shadow",
                    LayaMode::Primary => "primary",
                },
            ]),
            Duration::from_secs(600),
        ),
    }
}

/// Fixed argv for each typed runtime request; a strict version is the only
/// input, re-checked here because the request crosses the broker boundary.
fn codex_runtime_arguments(request: &CodexRuntimeMutation) -> AdminResult<(Vec<String>, Duration)> {
    let mut args = ["accounts", "runtime"].map(str::to_owned).to_vec();
    match request {
        CodexRuntimeMutation::InstallLatest {} => {
            args.extend(["install", "codex", "--channel", "latest"].map(str::to_owned));
        }
        CodexRuntimeMutation::InstallVersion { version } => {
            if !strict_runtime_version(version) {
                return Err("Codex version must be MAJOR.MINOR.PATCH".to_owned());
            }
            args.extend(["install", "codex", "--version", version].map(str::to_owned));
        }
        CodexRuntimeMutation::Rollback {} => {
            args.extend(["rollback", "codex"].map(str::to_owned));
            return Ok((args, Duration::from_secs(300)));
        }
    }
    // Downloads (bounded by curl at 15 minutes), cosign (3 minutes) and copy.
    Ok((args, Duration::from_secs(1_500)))
}

pub fn ai_account_action(
    session: &SessionManager,
    provider: AiAccountProvider,
    action: AiAccountAction,
) -> AdminResult<OperationResult> {
    session.require_active()?;
    let entry_binary = credential_entry_binary()?;
    let mut args = vec![
        entry_binary.into_os_string(),
        OsString::from("--account-entry"),
        OsString::from(action.cli_name()),
        OsString::from(provider.cli_name()),
    ];
    let (program, mut terminal_args) = if Path::new(PTYXIS).exists() {
        verify_root_executable(PTYXIS)?;
        (
            PTYXIS,
            vec![
                OsString::from("--title=Jarvis AI account"),
                OsString::from("--"),
            ],
        )
    } else if Path::new(GNOME_TERMINAL).exists() {
        verify_root_executable(GNOME_TERMINAL)?;
        (
            GNOME_TERMINAL,
            vec![
                OsString::from("--wait"),
                OsString::from("--title=Jarvis AI account"),
                OsString::from("--"),
            ],
        )
    } else {
        return Err("no supported GNOME account terminal is installed".to_owned());
    };
    terminal_args.append(&mut args);
    let mut command = Command::new(program);
    command
        .args(terminal_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_desktop_environment(&mut command);
    if !command
        .status()
        .map_err(|_| "could not open trusted account terminal".to_owned())?
        .success()
    {
        return Err("AI account operation was cancelled or did not complete".to_owned());
    }
    Ok(OperationResult {
        success: true,
        summary: format!("{} account operation finished", provider.cli_name()),
        detail: "The trusted terminal closed; refresh the status to verify the result.".to_owned(),
    })
}

pub fn ai_account_entry(action: &OsStr, provider: &OsStr) -> AdminResult<()> {
    root_guard()?;
    let action = match action.to_str() {
        Some("connect") => AiAccountAction::Connect,
        Some("test") => AiAccountAction::Test,
        Some("reconnect") => AiAccountAction::Reconnect,
        Some("disconnect") => AiAccountAction::Disconnect,
        _ => return Err("unsupported AI account operation".to_owned()),
    };
    let provider = match provider.to_str() {
        Some("claude") => AiAccountProvider::Claude,
        Some("codex") => AiAccountProvider::Codex,
        _ => return Err("unsupported AI account provider".to_owned()),
    };
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() || !io::stderr().is_terminal() {
        return Err("AI account operation requires a controlling terminal".to_owned());
    }
    verify_root_executable(PKEXEC)?;
    verify_root_executable(ADMIN)?;
    println!(
        "Jarvis AI account · {} · {}",
        provider.cli_name(),
        action.cli_name()
    );
    println!("Provider authentication stays inside the dedicated worker identity.");
    let status = Command::new(PKEXEC)
        .arg(ADMIN)
        .arg("accounts")
        .arg(action.cli_name())
        .arg(provider.cli_name())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .status()
        .map_err(|_| "could not start trusted AI account operation".to_owned())?;
    if status.success() {
        Ok(())
    } else {
        Err("AI account operation did not complete".to_owned())
    }
}

/// Like `migrate`, never uses the retained broker grant: every change starts a
/// fresh PolicyKit authentication (`auth_admin`, never `_keep`). The CLI runs
/// the login, release and runtime checks before it touches the socket.
pub fn ai_worker_action(
    session: &SessionManager,
    request: AiWorkerRequest,
) -> AdminResult<OperationResult> {
    root_guard()?;
    session.require_active()?;
    let args = request.arguments();
    verify_root_executable(ADMIN)?;
    devices::verify_installed_policy()?;
    operation(
        run_checked_command(PKEXEC, &args, Duration::from_secs(120))?,
        match request.action {
            AiWorkerAction::Enable => "Claude worker socket enabled",
            AiWorkerAction::Disable => "Claude worker socket disabled",
        },
    )
}

pub fn credential_set(
    session: &SessionManager,
    provider: CredentialProvider,
) -> AdminResult<OperationResult> {
    session.require_active()?;
    launch_credential_terminal(provider)?;
    Ok(OperationResult {
        success: true,
        summary: format!("{} credential setup finished", provider.label()),
        detail: "The trusted terminal closed. Credential status has been refreshed.".to_owned(),
    })
}

pub fn credential_entry(provider: &OsStr) -> AdminResult<()> {
    root_guard()?;
    let provider = CredentialProvider::from_os(provider)
        .ok_or_else(|| "unsupported credential provider".to_owned())?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() || !io::stderr().is_terminal() {
        return Err("credential entry requires an interactive controlling terminal".to_owned());
    }
    verify_root_executable(PKEXEC)?;
    verify_root_executable(ADMIN)?;

    println!("Jarvis credential setup · {}", provider.label());
    println!("The secret is read invisibly by the trusted Jarvis credential helper.");
    let status = Command::new(PKEXEC)
        .arg(ADMIN)
        .arg("credentials")
        .arg("set")
        .arg(provider.cli_name())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .status()
        .map_err(|_| "could not start the trusted credential operation".to_owned())?;
    if status.success() {
        Ok(())
    } else {
        Err("credential setup was cancelled or did not complete".to_owned())
    }
}

fn launch_credential_terminal(provider: CredentialProvider) -> AdminResult<()> {
    let entry_binary = credential_entry_binary()?;
    let (program, arguments) = credential_terminal_command(provider, &entry_binary)?;
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_desktop_environment(&mut command);
    let status = command
        .status()
        .map_err(|_| "could not open the protected credential terminal".to_owned())?;
    if status.success() {
        Ok(())
    } else {
        Err("credential setup was cancelled or did not complete".to_owned())
    }
}

fn configure_desktop_environment(command: &mut Command) {
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8");
    for name in [
        "HOME",
        "USER",
        "LOGNAME",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

fn credential_terminal_command(
    provider: CredentialProvider,
    entry_binary: &Path,
) -> AdminResult<(&'static str, Vec<OsString>)> {
    let common = credential_entry_arguments(provider, entry_binary);
    if Path::new(PTYXIS).exists() {
        verify_root_executable(PTYXIS)?;
        return Ok((
            PTYXIS,
            vec![
                OsString::from("--title=Jarvis credential setup"),
                OsString::from("--"),
            ]
            .into_iter()
            .chain(common)
            .collect(),
        ));
    }
    if Path::new(GNOME_TERMINAL).exists() {
        verify_root_executable(GNOME_TERMINAL)?;
        return Ok((
            GNOME_TERMINAL,
            vec![
                OsString::from("--wait"),
                OsString::from("--title=Jarvis credential setup"),
                OsString::from("--"),
            ]
            .into_iter()
            .chain(common)
            .collect(),
        ));
    }
    Err("no supported GNOME credential terminal is installed".to_owned())
}

fn credential_entry_binary() -> AdminResult<PathBuf> {
    let path = std::env::current_exe()
        .map_err(|_| "could not resolve the active Core Admin executable".to_owned())?;
    let metadata = fs::symlink_metadata(&path)
        .map_err(|_| "active Core Admin executable is unavailable".to_owned())?;
    let owner = metadata.uid();
    let current_user = unsafe { libc::geteuid() };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || (owner != 0 && owner != current_user)
        || metadata.permissions().mode() & 0o022 != 0
        || metadata.permissions().mode() & 0o111 == 0
    {
        return Err("active Core Admin executable has unsafe ownership or permissions".to_owned());
    }
    Ok(path)
}

fn credential_entry_arguments(provider: CredentialProvider, entry_binary: &Path) -> Vec<OsString> {
    vec![
        entry_binary.as_os_str().to_owned(),
        OsString::from("--credential-entry"),
        OsString::from(provider.cli_name()),
    ]
}

pub fn wait_for_credential_terminal() {
    print!("\nPress Enter to close this trusted terminal…");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
}

pub fn logs(session: &SessionManager, query: LogQuery) -> AdminResult<LogResponse> {
    if !(1..=2_000).contains(&query.lines) {
        return Err("log line count must be between 1 and 2000".to_owned());
    }
    let response: RawLogResponse = parse_json(&session.run(BrokerRequest::Logs { query })?.stdout)?;
    Ok(LogResponse {
        unit: sanitize(&response.unit, 128),
        records: parse_lines(&response.lines),
    })
}

pub fn system() -> AdminResult<SystemResponse> {
    let release = read_fixed("/opt/jarvis/current/release.json", 64 * 1024)
        .ok()
        .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok());
    let provenance = read_fixed("/opt/jarvis/current/build-provenance.json", 64 * 1024)
        .ok()
        .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok());
    let installed_app_version = read_fixed(CORE_ADMIN_VERSION, 128)
        .ok()
        .map(|value| sanitize(value.trim(), 64))
        .unwrap_or_else(|| "not installed".to_owned());
    let os = read_fixed("/etc/os-release", 64 * 1024).unwrap_or_default();
    let os_name = os
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map(|value| value.trim_matches('"').to_owned())
        .unwrap_or_else(|| "Ubuntu Linux".to_owned());
    let mut values = vec![
        ("Active release".to_owned(), json_field(&release, "tag")),
        (
            "Core component".to_owned(),
            json_nested_field(&release, "components", "core"),
        ),
        (
            "Admin CLI component".to_owned(),
            json_nested_field(&release, "components", "cli"),
        ),
        ("Installed Core Admin App".to_owned(), installed_app_version),
        (
            "Release revision".to_owned(),
            json_field(&release, "revision"),
        ),
        ("Build Rust".to_owned(), json_field(&provenance, "rustc")),
        ("Build target".to_owned(), json_field(&provenance, "target")),
        ("Operating system".to_owned(), os_name),
        (
            "Kernel".to_owned(),
            local_command("/usr/bin/uname", &["-r"]),
        ),
        (
            "Architecture".to_owned(),
            local_command("/usr/bin/uname", &["-m"]),
        ),
        (
            "Hostname".to_owned(),
            local_command("/usr/bin/hostname", &[]),
        ),
        (
            "Running Core Admin App".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
        ),
    ];
    values.extend(housekeeping_values(
        read_fixed(HOUSEKEEPING_STATE, 64 * 1024).ok().as_deref(),
    ));
    Ok(SystemResponse { values })
}

pub fn runtime_status() -> RuntimeStatus {
    let running_version = env!("CARGO_PKG_VERSION").to_owned();
    let installed_version = trusted_installed_version();
    let version_changed = installed_version
        .as_deref()
        .is_some_and(|installed| installed != running_version);
    let executable_replaced = active_executable_was_replaced().unwrap_or(false);
    RuntimeStatus {
        running_version,
        installed_version,
        restart_required: restart_required(
            cfg!(feature = "custom-protocol"),
            version_changed,
            executable_replaced,
        ),
    }
}

fn status(session: &SessionManager) -> AdminResult<StatusReport> {
    parse_json(&session.run(BrokerRequest::Status)?.stdout)
}

fn update_values(session: &SessionManager, check: bool) -> AdminResult<BTreeMap<String, String>> {
    Ok(
        parse_json::<UpdateEnvelope>(&session.run(BrokerRequest::UpdateStatus { check })?.stdout)?
            .values,
    )
}

fn parse_json<T: DeserializeOwned>(value: &str) -> AdminResult<T> {
    serde_json::from_str(value)
        .map_err(|_| "trusted admin boundary returned invalid structured output".to_owned())
}

pub(crate) struct ProgramOutput {
    pub(crate) success: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

fn run_direct(program: &str, args: &[&str], timeout: Duration) -> AdminResult<ProgramOutput> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("trusted administration broker is not privileged".to_owned());
    }
    run_checked_command(program, args, timeout)
}

pub(crate) fn run_checked_command(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> AdminResult<ProgramOutput> {
    verify_root_executable(program)?;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8");
    let mut child = command
        .spawn()
        .map_err(|_| "could not start trusted administration operation".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing protected stdout channel".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "missing protected stderr channel".to_owned())?;
    let stdout_reader = thread::spawn(move || read_bounded(stdout));
    let stderr_reader = thread::spawn(move || read_bounded(stderr));
    let status = child
        .wait_timeout(timeout)
        .map_err(|_| "could not monitor trusted admin operation".to_owned())?;
    let timed_out = status.is_none();
    let status = match status {
        Some(status) => Some(status),
        None => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| "protected stdout reader failed".to_owned())??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| "protected stderr reader failed".to_owned())??;
    if timed_out {
        return Err("trusted admin operation timed out".to_owned());
    }
    let status = status.ok_or_else(|| "trusted admin operation timed out".to_owned())?;
    let output = ProgramOutput {
        success: status.success(),
        stdout: safe_text(&stdout),
        stderr: safe_text(&stderr),
    };
    if output.success {
        Ok(output)
    } else {
        Err(if output.stderr.trim().is_empty() {
            "authorization was cancelled or the trusted operation failed".to_owned()
        } else {
            output.stderr.clone()
        })
    }
}

pub(crate) fn run_broker_request(request: BrokerRequest) -> AdminResult<ProgramOutput> {
    let (program, args, timeout) = match request {
        BrokerRequest::Devices { pending } => (
            ADMIN,
            vec![
                "--json".into(),
                "devices".into(),
                if pending { "pending" } else { "list" }.into(),
            ],
            Duration::from_secs(20),
        ),
        BrokerRequest::Status => (
            ADMIN,
            vec!["--json".to_owned(), "status".to_owned()],
            Duration::from_secs(120),
        ),
        BrokerRequest::Health => (
            ADMIN,
            vec!["--json".to_owned(), "health".to_owned()],
            Duration::from_secs(180),
        ),
        BrokerRequest::UpdateStatus { check } => (
            ADMIN,
            vec![
                "--json".to_owned(),
                "update".to_owned(),
                if check { "--check" } else { "--status" }.to_owned(),
            ],
            Duration::from_secs(180),
        ),
        BrokerRequest::UpdateMutation { request } => {
            let args = match request {
                UpdateMutation::Latest => vec!["update".to_owned(), "--latest".to_owned()],
                UpdateMutation::InstallVersion { version } => {
                    validate_version(&version)?;
                    vec!["update".to_owned(), "--version".to_owned(), version]
                }
                UpdateMutation::Rollback => vec![
                    "update".to_owned(),
                    "--rollback".to_owned(),
                    "--yes".to_owned(),
                ],
                UpdateMutation::Migrate { .. } => {
                    return Err(
                        "schema migration requires fresh administrator authentication".to_owned(),
                    )
                }
            };
            (ADMIN, args, Duration::from_secs(1_800))
        }
        BrokerRequest::AgentsStatus => (
            ADMIN,
            vec![
                "--json".to_owned(),
                "agents".to_owned(),
                "status".to_owned(),
            ],
            Duration::from_secs(120),
        ),
        BrokerRequest::AgentTree => (
            ADMIN,
            vec!["--json".to_owned(), "agents".to_owned(), "tree".to_owned()],
            Duration::from_secs(120),
        ),
        BrokerRequest::AgentAction { update } => (
            ADMIN,
            vec![
                "agents".to_owned(),
                if update { "update" } else { "check" }.to_owned(),
            ],
            Duration::from_secs(900),
        ),
        BrokerRequest::Models => (
            ADMIN,
            vec!["--json".to_owned(), "models".to_owned(), "list".to_owned()],
            Duration::from_secs(120),
        ),
        BrokerRequest::ModelProviders { model } => {
            validate_model(&model)?;
            (
                ADMIN,
                vec![
                    "--json".to_owned(),
                    "models".to_owned(),
                    "providers".to_owned(),
                    "huggingface".to_owned(),
                    model,
                ],
                Duration::from_secs(120),
            )
        }
        BrokerRequest::Usage => (
            ADMIN,
            vec!["--json".to_owned(), "usage".to_owned()],
            Duration::from_secs(120),
        ),
        BrokerRequest::ModelMutation { request } => {
            let args = match request {
                ModelMutation::Refresh { provider } => {
                    vec!["models".to_owned(), "refresh".to_owned()]
                        .into_iter()
                        .chain(provider.map(|provider| provider.cli_name().to_owned()))
                        .collect()
                }
                ModelMutation::Enable { provider, model } => {
                    validate_model(&model)?;
                    vec![
                        "models".to_owned(),
                        "enable".to_owned(),
                        provider.cli_name().to_owned(),
                        model,
                    ]
                }
                ModelMutation::Disable { provider, model } => {
                    validate_model(&model)?;
                    vec![
                        "models".to_owned(),
                        "disable".to_owned(),
                        provider.cli_name().to_owned(),
                        model,
                    ]
                }
                ModelMutation::SetRoute {
                    provider,
                    model,
                    route,
                } => {
                    validate_model(&model)?;
                    validate_hf_route(&route)?;
                    if !matches!(provider, ModelProvider::Huggingface) {
                        return Err("routes are supported only for huggingface".to_owned());
                    }
                    vec![
                        "models".to_owned(),
                        "set-route".to_owned(),
                        provider.cli_name().to_owned(),
                        model,
                        route,
                    ]
                }
                ModelMutation::Register { provider, model } => register_arguments(provider, model)?,
            };
            (ADMIN, args, Duration::from_secs(900))
        }
        BrokerRequest::ModelRoutes => (
            ADMIN,
            vec![
                "--json".to_owned(),
                "models".to_owned(),
                "route".to_owned(),
                "list".to_owned(),
            ],
            Duration::from_secs(120),
        ),
        BrokerRequest::ModelRouteMutation { request } => (
            ADMIN,
            route_mutation_arguments(request)?,
            Duration::from_secs(900),
        ),
        BrokerRequest::Credentials => (
            ADMIN,
            vec![
                "--json".to_owned(),
                "credentials".to_owned(),
                "list".to_owned(),
            ],
            Duration::from_secs(120),
        ),
        BrokerRequest::Accounts => (
            ADMIN,
            vec![
                "--json".to_owned(),
                "accounts".to_owned(),
                "list".to_owned(),
            ],
            Duration::from_secs(30),
        ),
        BrokerRequest::ClaudeRuntime => (
            ADMIN,
            vec![
                "--json".to_owned(),
                "accounts".to_owned(),
                "runtime".to_owned(),
                "status".to_owned(),
                "claude".to_owned(),
            ],
            Duration::from_secs(60),
        ),
        BrokerRequest::ClaudeRuntimeMutation { request } => {
            let (args, timeout) = claude_runtime_arguments(&request);
            (ADMIN, args, timeout)
        }
        BrokerRequest::Laya => (
            ADMIN,
            vec!["--json".to_owned(), "laya".to_owned(), "status".to_owned()],
            Duration::from_secs(60),
        ),
        BrokerRequest::LayaMutation { request } => {
            let (args, timeout) = laya_arguments(&request);
            (ADMIN, args, timeout)
        }
        BrokerRequest::CodexRuntime => (
            ADMIN,
            ["--json", "accounts", "runtime", "status", "codex"]
                .map(str::to_owned)
                .to_vec(),
            Duration::from_secs(60),
        ),
        BrokerRequest::CodexRuntimeMutation { request } => {
            let (args, timeout) = codex_runtime_arguments(&request)?;
            (ADMIN, args, timeout)
        }
        BrokerRequest::PersonaStatus => (
            ADMIN,
            ["--json", "persona", "status"].map(str::to_owned).to_vec(),
            Duration::from_secs(120),
        ),
        BrokerRequest::PersonaMutation { request } => {
            let (args, wait) = persona_request(&request)?;
            (ADMIN, args, wait)
        }
        BrokerRequest::Logs { query } => {
            if !(1..=2_000).contains(&query.lines) {
                return Err("log line count must be between 1 and 2000".to_owned());
            }
            (
                ADMIN,
                vec![
                    "--json".to_owned(),
                    "logs".to_owned(),
                    query.service.cli_name().to_owned(),
                    "--lines".to_owned(),
                    query.lines.to_string(),
                ],
                Duration::from_secs(120),
            )
        }
        BrokerRequest::Touch | BrokerRequest::Shutdown => {
            return Err("invalid privileged operation".to_owned())
        }
    };
    let borrowed = args.iter().map(String::as_str).collect::<Vec<_>>();
    run_direct(program, &borrowed, timeout)
}

fn read_bounded(mut reader: impl Read) -> AdminResult<Vec<u8>> {
    let mut result = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|_| "could not read trusted operation output".to_owned())?;
        if count == 0 {
            break;
        }
        if result.len() < OUTPUT_LIMIT {
            let remaining = OUTPUT_LIMIT - result.len();
            result.extend_from_slice(&buffer[..count.min(remaining)]);
        }
    }
    Ok(result)
}

pub(crate) fn verify_root_executable(path: &str) -> AdminResult<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|_| "trusted administration executable is unavailable".to_owned())?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.uid() != 0
        || metadata.permissions().mode() & 0o022 != 0
        || metadata.permissions().mode() & 0o111 == 0
    {
        return Err(
            "trusted administration executable has unsafe ownership or permissions".to_owned(),
        );
    }
    Ok(())
}

fn operation(output: ProgramOutput, summary: &str) -> AdminResult<OperationResult> {
    let detail = output
        .stderr
        .lines()
        .chain(output.stdout.lines())
        .filter(|line| !line.trim().is_empty())
        .take(40)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(OperationResult {
        success: true,
        summary: summary.to_owned(),
        detail: if detail.is_empty() {
            "The trusted operation completed successfully.".to_owned()
        } else {
            detail
        },
    })
}

pub(crate) fn safe_text(bytes: &[u8]) -> String {
    sanitize(&String::from_utf8_lossy(bytes), OUTPUT_LIMIT)
}

pub(crate) fn sanitize_error(value: &str) -> String {
    sanitize(value, 4096)
}

fn validate_version(value: &str) -> AdminResult<()> {
    let mut parts = value
        .strip_prefix('v')
        .ok_or_else(|| "version must use vMAJOR.MINOR.PATCH".to_owned())?
        .split('.');
    let valid = (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    }) && parts.next().is_none();
    if valid {
        Ok(())
    } else {
        Err("version must use vMAJOR.MINOR.PATCH".to_owned())
    }
}

fn validate_model(value: &str) -> AdminResult<()> {
    if !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':' | b'/')
        })
    {
        Ok(())
    } else {
        Err("model identifier contains unsupported characters".to_owned())
    }
}

fn validate_hf_route(value: &str) -> AdminResult<()> {
    if matches!(value, "auto" | "fastest" | "cheapest" | "preferred")
        || (!value.is_empty()
            && value.len() <= 64
            && value.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
            }))
    {
        Ok(())
    } else {
        Err("invalid Hugging Face route".to_owned())
    }
}

fn safe_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn safe_label(value: &str) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= 80
        && value.chars().all(|character| !character.is_control())
}

fn safe_source_timestamp(value: &str) -> bool {
    (20..=40).contains(&value.len())
        && value.bytes().all(|byte| {
            byte.is_ascii_digit() || matches!(byte, b'-' | b':' | b'T' | b'Z' | b'+' | b'.')
        })
}

fn read_fixed(path: &str, limit: u64) -> AdminResult<String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|_| "system metadata is unavailable".to_owned())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > limit {
        return Err("system metadata path is unsafe".to_owned());
    }
    fs::read_to_string(path).map_err(|_| "system metadata could not be read".to_owned())
}

fn trusted_installed_version() -> Option<String> {
    let metadata = fs::symlink_metadata(CORE_ADMIN_VERSION).ok()?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.uid() != 0
        || metadata.permissions().mode() & 0o022 != 0
        || metadata.len() > 128
    {
        return None;
    }
    let version = fs::read_to_string(CORE_ADMIN_VERSION).ok()?;
    let version = version.trim();
    valid_component_version(version).then(|| version.to_owned())
}

fn active_executable_was_replaced() -> Option<bool> {
    let installed = fs::symlink_metadata(CORE_ADMIN_BINARY).ok()?;
    if installed.file_type().is_symlink()
        || !installed.is_file()
        || installed.uid() != 0
        || installed.permissions().mode() & 0o022 != 0
    {
        return None;
    }
    let running = fs::metadata("/proc/self/exe").ok()?;
    Some(installed.dev() != running.dev() || installed.ino() != running.ino())
}

fn valid_component_version(value: &str) -> bool {
    let mut parts = value.split('.');
    (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    }) && parts.next().is_none()
}

fn restart_required(production: bool, version_changed: bool, executable_replaced: bool) -> bool {
    production && (version_changed || executable_replaced)
}

fn local_command(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .output()
        .ok()
        .filter(|output| output.status.success() && output.stdout.len() < 4096)
        .map(|output| sanitize(String::from_utf8_lossy(&output.stdout).trim(), 256))
        .unwrap_or_else(|| "unavailable".to_owned())
}

fn json_field(value: &Option<serde_json::Value>, key: &str) -> String {
    value
        .as_ref()
        .and_then(|value| value.get(key))
        .and_then(serde_json::Value::as_str)
        .map(|value| sanitize(value, 256))
        .unwrap_or_else(|| "unavailable".to_owned())
}

fn json_nested_field(value: &Option<serde_json::Value>, parent: &str, key: &str) -> String {
    value
        .as_ref()
        .and_then(|value| value.get(parent))
        .and_then(|value| value.get(key))
        .and_then(serde_json::Value::as_str)
        .map(|value| sanitize(value, 256))
        .unwrap_or_else(|| "unavailable".to_owned())
}

/// Rows for the root-written, world-readable record of the last
/// `jarvis-housekeeping apply` run (see docs/HOUSEKEEPING.md).
fn housekeeping_values(record: Option<&str>) -> Vec<(String, String)> {
    let record = record
        .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
        .filter(|value| {
            value
                .get("format_version")
                .and_then(serde_json::Value::as_u64)
                == Some(1)
        });
    let bytes = |key: &str| {
        record
            .as_ref()
            .and_then(|value| value.get(key))
            .and_then(serde_json::Value::as_u64)
            .map_or_else(|| "unavailable".to_owned(), human_bytes)
    };
    let last_run = if record.is_some() {
        format!(
            "{} ({})",
            json_field(&record, "finished_at"),
            json_field(&record, "outcome")
        )
    } else {
        "never".to_owned()
    };
    vec![
        ("Housekeeping last run".to_owned(), last_run),
        (
            "Housekeeping reclaimed".to_owned(),
            bytes("reclaimed_bytes"),
        ),
        (
            "Disk free at last housekeeping".to_owned(),
            bytes("disk_free_bytes"),
        ),
    ]
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_process_becomes_non_dumpable() {
        mark_non_dumpable().unwrap();
        assert_eq!(unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) }, 0);
    }

    #[test]
    fn housekeeping_record_is_summarized_or_absent() {
        let rows = housekeeping_values(Some(
            r#"{"format_version":1,"finished_at":"2026-10-04T04:41:00Z","outcome":"ok","removed":2,"reclaimed_bytes":1610612736,"disk_free_bytes":536870912000,"disk_total_bytes":1000000000000}"#,
        ));
        assert_eq!(rows[0].1, "2026-10-04T04:41:00Z (ok)");
        assert_eq!(rows[1].1, "1.5 GiB");
        assert_eq!(rows[2].1, "500.0 GiB");
        for record in [None, Some("not json"), Some(r#"{"format_version":2}"#)] {
            let rows = housekeeping_values(record);
            assert_eq!(rows[0].1, "never");
            assert_eq!(rows[1].1, "unavailable");
        }
        assert_eq!(human_bytes(512), "512 B");
    }

    #[test]
    fn typed_inputs_are_strict() {
        assert!(validate_version("v1.2.3").is_ok());
        assert!(validate_version("latest;sh").is_err());
        assert!(validate_model("gpt-5.1-mini").is_ok());
        assert!(validate_model("model\n--flag").is_err());
        assert!(validate_hf_route("groq").is_ok());
        assert!(validate_hf_route("https://evil").is_err());
    }

    #[test]
    fn laya_requests_map_to_fixed_arguments() {
        let parse = |json: &str| serde_json::from_str::<LayaMutation>(json);
        assert_eq!(
            laya_arguments(&parse(r#"{"action":"install"}"#).unwrap()).0,
            ["laya", "install"]
        );
        assert_eq!(
            laya_arguments(&parse(r#"{"action":"disable"}"#).unwrap()).0,
            ["laya", "disable"]
        );
        assert_eq!(
            laya_arguments(&parse(r#"{"action":"mode","mode":"primary"}"#).unwrap()).0,
            ["laya", "mode", "primary"]
        );
        for invalid in [
            r#"{"action":"mode","mode":"on"}"#,
            r#"{"action":"mode"}"#,
            r#"{"action":"install","url":"https://example.com"}"#,
            r#"{"action":"uninstall"}"#,
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn laya_status_is_strict() {
        let valid = r#"{"installed":true,"laya_version":"0.3.20","model_revision":"55cf4c4ebb4ebe31b2550e8bdf3bd21b99753851","socket_enabled":"enabled","socket_active":"active","service_active":"active","mode":"shadow","last_probe":{"at":1,"ok":true},"download_bytes":1,"disk_bytes":2}"#;
        assert!(validate_laya(serde_json::from_str(valid).unwrap()).is_ok());
        for invalid in [
            valid.replace(r#""mode":"shadow""#, r#""mode":"<b>x</b>""#),
            valid.replace(r#""socket_active":"active""#, r#""socket_active":"Active""#),
            valid.replace("55cf4c4e", "zzzzzzzz"),
        ] {
            assert!(validate_laya(serde_json::from_str(&invalid).unwrap()).is_err());
        }
        assert!(serde_json::from_str::<LayaStatus>(
            &valid.replace(r#""disk_bytes":2"#, r#""disk_bytes":2,"token":"x""#)
        )
        .is_err());
    }

    #[test]
    fn claude_runtime_requests_map_to_fixed_arguments() {
        let install: ClaudeRuntimeMutation =
            serde_json::from_str(r#"{"action":"install","channel":"latest"}"#).unwrap();
        assert_eq!(
            claude_runtime_arguments(&install).0,
            [
                "accounts",
                "runtime",
                "install",
                "claude",
                "--channel",
                "latest"
            ]
        );
        let rollback: ClaudeRuntimeMutation =
            serde_json::from_str(r#"{"action":"rollback"}"#).unwrap();
        assert_eq!(
            claude_runtime_arguments(&rollback).0,
            ["accounts", "runtime", "rollback", "claude"]
        );
        for payload in [
            r#"{"action":"install"}"#,
            r#"{"action":"install","channel":"beta"}"#,
            r#"{"action":"install","channel":"stable","version":"2.1.300"}"#,
            r#"{"action":"install","channel":"stable --version 9.9.9"}"#,
            r#"{"action":"rollback","provider":"codex"}"#,
            r#"{"action":"remove"}"#,
        ] {
            assert!(
                serde_json::from_str::<ClaudeRuntimeMutation>(payload).is_err(),
                "{payload}"
            );
        }
    }

    #[test]
    fn codex_runtime_requests_map_to_fixed_arguments() {
        let parse = |payload: &str| serde_json::from_str::<CodexRuntimeMutation>(payload);
        let args = |payload: &str| codex_runtime_arguments(&parse(payload).unwrap());
        assert_eq!(
            args(r#"{"action":"install_latest"}"#).unwrap().0,
            [
                "accounts",
                "runtime",
                "install",
                "codex",
                "--channel",
                "latest"
            ]
        );
        assert_eq!(
            args(r#"{"action":"install_version","version":"0.160.0"}"#)
                .unwrap()
                .0,
            [
                "accounts",
                "runtime",
                "install",
                "codex",
                "--version",
                "0.160.0"
            ]
        );
        assert_eq!(
            args(r#"{"action":"rollback"}"#).unwrap().0,
            ["accounts", "runtime", "rollback", "codex"]
        );
        for version in [
            "0.160",
            "v0.160.0",
            "0.160.0-alpha.1",
            "0.160.0 --channel",
            "--channel",
        ] {
            let payload = serde_json::json!({ "action": "install_version", "version": version });
            assert!(args(&payload.to_string()).is_err(), "{version}");
        }
        for payload in [
            r#"{"action":"install"}"#,
            r#"{"action":"install_version"}"#,
            r#"{"action":"install_latest","version":"0.160.0"}"#,
            r#"{"action":"install_latest","channel":"stable"}"#,
            r#"{"action":"rollback","provider":"claude"}"#,
            r#"{"action":"remove"}"#,
        ] {
            assert!(parse(payload).is_err(), "{payload}");
        }
    }

    #[test]
    fn codex_runtime_status_keeps_only_strict_versions() {
        let status = |version: Option<&str>, latest: Option<&str>| CodexRuntimeStatus {
            provider: "codex".to_owned(),
            installed: version.is_some(),
            version: version.map(str::to_owned),
            safe_ownership: true,
            latest: latest.map(str::to_owned),
            update_available: false,
            rollback_available: false,
            cosign_available: true,
        };
        assert!(validate_codex_runtime(status(Some("0.160.0"), Some("0.161.0"))).is_ok());
        assert!(validate_codex_runtime(status(None, None)).is_ok());
        for bad in [
            "0.160",
            "codex-cli 0.160.0",
            "rust-v0.160.0",
            "<b>0.160.0</b>",
        ] {
            assert!(
                validate_codex_runtime(status(Some(bad), None)).is_err(),
                "{bad}"
            );
            assert!(
                validate_codex_runtime(status(None, Some(bad))).is_err(),
                "{bad}"
            );
        }
        let mut other = status(None, None);
        other.provider = "claude".to_owned();
        assert!(validate_codex_runtime(other).is_err());
        assert!(serde_json::from_str::<CodexRuntimeStatus>(
            r#"{"provider":"codex","installed":false,"version":null,"safe_ownership":false,"latest":null,"update_available":false,"rollback_available":false,"cosign_available":false,"url":"/x"}"#
        )
        .is_err());
    }

    #[test]
    fn claude_runtime_status_keeps_only_strict_versions() {
        let status = |version: Option<&str>, latest: Option<&str>| ClaudeRuntimeStatus {
            provider: "claude".to_owned(),
            installed: version.is_some(),
            version: version.map(str::to_owned),
            gate_ok: true,
            safe_ownership: true,
            latest_stable: latest.map(str::to_owned),
            update_available: false,
            rollback_available: false,
        };
        assert!(validate_claude_runtime(status(Some("2.1.285"), Some("2.1.289"))).is_ok());
        assert!(validate_claude_runtime(status(None, None)).is_ok());
        for bad in ["2.1", "2.1.285 (Claude Code)", "2.1.x", "<b>2.1.285</b>"] {
            assert!(
                validate_claude_runtime(status(Some(bad), None)).is_err(),
                "{bad}"
            );
            assert!(
                validate_claude_runtime(status(None, Some(bad))).is_err(),
                "{bad}"
            );
        }
        let mut other = status(None, None);
        other.provider = "codex".to_owned();
        assert!(validate_claude_runtime(other).is_err());
        assert!(serde_json::from_str::<ClaudeRuntimeStatus>(
            r#"{"provider":"claude","installed":false,"version":null,"gate_ok":false,"safe_ownership":false,"latest_stable":null,"update_available":false,"rollback_available":false,"path":"/x"}"#
        )
        .is_err());
    }

    #[test]
    fn migrate_maps_to_fixed_arguments_and_never_runs_on_the_session_grant() {
        let request: UpdateMutation =
            serde_json::from_str(r#"{"action":"migrate","version":"v1.2.3"}"#).unwrap();
        let UpdateMutation::Migrate { version } = &request else {
            panic!("expected migrate request");
        };
        assert_eq!(
            migrate_arguments(version).unwrap(),
            vec![ADMIN, "update", "--migrate", "v1.2.3", "--yes"]
        );
        for version in ["v1.2", "latest", "v1.2.3 --latest", "--help"] {
            assert!(migrate_arguments(version).is_err(), "{version}");
        }
        assert!(run_broker_request(BrokerRequest::UpdateMutation { request }).is_err());
        for payload in [
            r#"{"action":"shell","command":"id"}"#,
            r#"{"action":"migrate"}"#,
            r#"{"action":"migrate","version":"v1.2.3","password":"x"}"#,
            r#"{"action":"migrate_staged","version":"v1.2.3"}"#,
        ] {
            assert!(
                serde_json::from_str::<UpdateMutation>(payload).is_err(),
                "{payload}"
            );
        }
    }

    #[test]
    fn restart_detection_is_enabled_only_for_replaced_production_clients() {
        assert!(valid_component_version("0.1.2"));
        assert!(!valid_component_version("v0.1.2"));
        assert!(restart_required(true, true, false));
        assert!(restart_required(true, false, true));
        assert!(!restart_required(true, false, false));
        assert!(!restart_required(false, true, true));
    }

    #[test]
    fn manifest_schema_retains_only_safe_projection() {
        let manifest: SafeManifest = serde_json::from_str(r#"{"version":1,"bundle_id":"bundle-test","agents":[{"id":"research","name":"Research","group":"Development","model_policy":"research","profile_lines":142,"source_updated_at":"2026-08-29T14:32:00+02:00","instructions":"never retain"}]}"#).unwrap();
        assert_eq!(manifest.agents[0].name.as_deref(), Some("Research"));
        assert_eq!(manifest.agents[0].profile_lines, Some(142));
        assert!(safe_source_timestamp(
            manifest.agents[0].source_updated_at.as_deref().unwrap()
        ));
        assert!(!format!("{manifest:?}").contains("never retain"));
    }

    #[test]
    fn agent_records_require_the_active_bundle_and_preserve_safe_tree_metadata() {
        let bundle = AgentBundle {
            id: "bundle-test".to_owned(),
            agent_count: 1,
        };
        let manifest: SafeManifest = serde_json::from_str(r#"{"version":1,"bundle_id":"bundle-test","agents":[{"id":"research","name":"Research","group":"Development","model_policy":"research","profile_lines":142,"source_updated_at":"2026-08-29T14:32:00+02:00"}]}"#).unwrap();
        let (manifest_bundle, records) = safe_agent_records(&bundle, manifest).unwrap();
        assert_eq!(manifest_bundle, bundle.id);
        assert_eq!(records[0].group, "Development");
        assert_eq!(records[0].profile_lines, Some(142));

        let stale: SafeManifest =
            serde_json::from_str(r#"{"version":1,"bundle_id":"bundle-old","agents":[]}"#).unwrap();
        assert!(safe_agent_records(&bundle, stale).is_err());
    }

    #[test]
    fn legacy_model_json_remains_readable_with_unknown_pricing() {
        let policy: ModelPolicy = serde_json::from_str(
            r#"{"models":[{"provider":"ollama-cloud","model":"future-model","enabled":false,"source":"provider_api"}]}"#,
        )
        .unwrap();
        assert_eq!(policy.models[0].price_status, "unknown");
        assert_eq!(policy.models[0].input_per_million_usd, None);
        assert_eq!(policy.models[0].route, None);
    }

    #[test]
    fn model_route_mutation_is_a_typed_frontend_request() {
        let refresh: ModelMutation = serde_json::from_str(r#"{"action":"refresh"}"#).unwrap();
        assert!(matches!(refresh, ModelMutation::Refresh { provider: None }));
        let request: ModelMutation = serde_json::from_str(
            r#"{"action":"set_route","provider":"huggingface","model":"openai/gpt-oss-20b","route":"groq"}"#,
        )
        .unwrap();
        assert!(matches!(
            request,
            ModelMutation::SetRoute { provider: ModelProvider::Huggingface, route, .. } if route == "groq"
        ));
    }

    #[test]
    fn register_is_a_typed_subscription_only_request() {
        let register = |payload: &str| -> AdminResult<Vec<String>> {
            match serde_json::from_str(payload).map_err(|e| e.to_string())? {
                ModelMutation::Register { provider, model } => register_arguments(provider, model),
                _ => Err("not a register request".to_owned()),
            }
        };
        assert_eq!(
            register(r#"{"action":"register","provider":"codex-cli","model":"gpt-6-luna"}"#)
                .unwrap(),
            ["models", "register", "codex-cli", "gpt-6-luna"]
        );
        assert_eq!(
            register(r#"{"action":"register","provider":"claude-cli","model":"claude-opus-5"}"#)
                .unwrap(),
            ["models", "register", "claude-cli", "claude-opus-5"]
        );
        let long = "m".repeat(81);
        for (provider, model) in [
            ("openai-api", "gpt-6-luna"),
            ("ollama-local", "llama3.2"),
            ("codex-cli", "-c"),
            ("codex-cli", "org/model"),
            ("codex-cli", "a b"),
            ("codex-cli", ""),
            ("codex-cli", long.as_str()),
        ] {
            let payload =
                serde_json::json!({"action": "register", "provider": provider, "model": model});
            assert!(
                register(&payload.to_string()).is_err(),
                "{provider} {model}"
            );
        }
    }

    fn route_arguments(payload: &str) -> AdminResult<Vec<String>> {
        let request: RouteMutation = serde_json::from_str(payload).map_err(|e| e.to_string())?;
        route_mutation_arguments(request)
    }

    #[test]
    fn route_mutations_map_to_fixed_argv() {
        assert_eq!(
            route_arguments(
                r#"{"action":"set","tier":"cheap","chain":[{"provider":"zai-api","model":"glm-5.3-flash"},{"provider":"claude-cli","model":"claude-haiku-4-5"}],"metered_after_subscription":true}"#
            )
            .unwrap(),
            [
                "models", "route", "set", "cheap", "zai-api", "glm-5.3-flash", "claude-cli",
                "claude-haiku-4-5", "--metered-after-subscription",
            ]
        );
        assert_eq!(
            route_arguments(
                r#"{"action":"set","tier":"hard","chain":[{"provider":"codex-cli","model":"gpt-6-luna"}],"metered_after_subscription":false}"#
            )
            .unwrap(),
            ["models", "route", "set", "hard", "codex-cli", "gpt-6-luna"]
        );
        assert_eq!(
            route_arguments(r#"{"action":"reset","tier":"hard"}"#).unwrap(),
            ["models", "route", "reset", "hard"]
        );
        assert_eq!(
            route_arguments(r#"{"action":"paid_api","state":"off"}"#).unwrap(),
            ["models", "route", "paid-api", "off"]
        );
        assert_eq!(
            route_arguments(r#"{"action":"research_web_search","state":"on"}"#).unwrap(),
            ["models", "route", "research-web-search", "on"]
        );
        assert_eq!(
            route_arguments(r#"{"action":"research_web_search","state":"off"}"#).unwrap(),
            ["models", "route", "research-web-search", "off"]
        );
        assert_eq!(
            route_arguments(r#"{"action":"research_web_search","state":"auto"}"#).unwrap(),
            ["models", "route", "research-web-search", "auto"]
        );
    }

    #[test]
    fn route_mutations_reject_unsafe_or_unknown_input() {
        let entry = r#"{"provider":"ollama","model":"llama3.2"}"#;
        let chain = |count| {
            (0..count)
                .map(|index| format!(r#"{{"provider":"ollama","model":"m{index}"}}"#))
                .collect::<Vec<_>>()
                .join(",")
        };
        let ten = chain(10);
        for payload in [
            r#"{"action":"set","tier":"turbo","chain":[{"provider":"ollama","model":"a"}],"metered_after_subscription":false}"#.to_owned(),
            r#"{"action":"set","tier":"cheap","chain":[{"provider":"jev","model":"a"}],"metered_after_subscription":false}"#.to_owned(),
            r#"{"action":"set","tier":"cheap","chain":[{"provider":"ollama-local","model":"a"}],"metered_after_subscription":false}"#.to_owned(),
            r#"{"action":"set","tier":"cheap","chain":[],"metered_after_subscription":false}"#.to_owned(),
            format!(r#"{{"action":"set","tier":"cheap","chain":[{ten}],"metered_after_subscription":false}}"#),
            format!(r#"{{"action":"set","tier":"cheap","chain":[{entry},{entry}],"metered_after_subscription":false}}"#),
            r#"{"action":"set","tier":"cheap","chain":[{"provider":"ollama","model":"a b"}],"metered_after_subscription":false}"#.to_owned(),
            r#"{"action":"set","tier":"cheap","chain":[{"provider":"ollama","model":"a\nb"}],"metered_after_subscription":false}"#.to_owned(),
            r#"{"action":"set","tier":"cheap","chain":[{"provider":"ollama","model":"--metered-after-subscription"}],"metered_after_subscription":false}"#.to_owned(),
            format!(r#"{{"action":"set","tier":"cheap","chain":[{{"provider":"ollama","model":"{}"}}],"metered_after_subscription":false}}"#, "a".repeat(257)),
            r#"{"action":"set","tier":"cheap","chain":[{"provider":"ollama","model":"a","enabled":true}],"metered_after_subscription":false}"#.to_owned(),
            r#"{"action":"set","tier":"cheap","chain":[{"provider":"ollama","model":"a"}]}"#.to_owned(),
            r#"{"action":"paid_api","state":"maybe"}"#.to_owned(),
            r#"{"action":"research_web_search","state":"live"}"#.to_owned(),
            r#"{"action":"research_web_search","state":"AUTO"}"#.to_owned(),
            r#"{"action":"research_web_search"}"#.to_owned(),
            r#"{"action":"reset","tier":"hard","shell":"id"}"#.to_owned(),
            r#"{"action":"enable","tier":"hard"}"#.to_owned(),
        ] {
            assert!(route_arguments(&payload).is_err(), "{payload}");
        }
        let nine = chain(9);
        assert!(route_arguments(&format!(
            r#"{{"action":"set","tier":"default","chain":[{nine}],"metered_after_subscription":false}}"#
        ))
        .is_ok());
    }

    #[test]
    fn routing_report_parses_the_cli_json() {
        let report: RoutingReport = serde_json::from_str(
            r#"{"routing":{"version":1,"paid_api":"off","tiers":{"cheap":{"chain":[{"provider":"claude-cli","model":"claude-haiku-4-5"}],"metered_after_subscription":false}}},"routing_unavailable_reason":null}"#,
        )
        .unwrap();
        let routing = report.routing.unwrap();
        assert!(matches!(routing.paid_api, PaidApi::Off));
        assert_eq!(routing.research_web_search, ResearchWebSearch::Off);
        let research: RoutingReport = serde_json::from_str(
            r#"{"routing":{"version":1,"paid_api":"allowed","tiers":{},"research_web_search":"on"},"routing_unavailable_reason":null}"#,
        )
        .unwrap();
        assert_eq!(
            research.routing.unwrap().research_web_search,
            ResearchWebSearch::On
        );
        let auto: RoutingReport = serde_json::from_str(
            r#"{"routing":{"version":1,"paid_api":"allowed","tiers":{},"research_web_search":"auto"},"routing_unavailable_reason":null}"#,
        )
        .unwrap();
        assert_eq!(
            auto.routing.unwrap().research_web_search,
            ResearchWebSearch::Auto
        );
        assert_eq!(
            routing.tiers[&RouteTier::Cheap].chain[0].provider,
            RouteProvider::ClaudeCli
        );
        let unusable: RoutingReport = serde_json::from_str(
            r#"{"routing":null,"routing_unavailable_reason":"routing_invalid"}"#,
        )
        .unwrap();
        assert_eq!(
            unusable.routing_unavailable_reason.as_deref(),
            Some("routing_invalid")
        );
        assert!(serde_json::from_str::<RoutingReport>(
            r#"{"routing":null,"routing_unavailable_reason":null,"raw":"x"}"#
        )
        .is_err());
    }

    #[test]
    fn credential_entry_is_typed_and_contains_no_secret_argument() {
        let provider: CredentialProvider = serde_json::from_str(r#""huggingface""#).unwrap();
        assert!(serde_json::from_str::<CredentialProvider>(r#""arbitrary""#).is_err());
        assert!(CredentialProvider::from_os(OsStr::new("openai")).is_some());
        assert!(CredentialProvider::from_os(OsStr::new("openai;sh")).is_none());
        assert_eq!(
            credential_entry_arguments(provider, Path::new(CORE_ADMIN_BINARY)),
            vec![
                OsString::from(CORE_ADMIN_BINARY),
                OsString::from("--credential-entry"),
                OsString::from("huggingface"),
            ]
        );
        let jev: CredentialProvider = serde_json::from_str(r#""jev""#).unwrap();
        assert_eq!(jev.cli_name(), "jev");
        assert_eq!(
            credential_entry_arguments(jev, Path::new(CORE_ADMIN_BINARY)),
            vec![
                OsString::from(CORE_ADMIN_BINARY),
                OsString::from("--credential-entry"),
                OsString::from("jev"),
            ]
        );
    }

    #[test]
    fn usage_report_contains_aggregates_only() {
        let report: UsageReport = serde_json::from_str(
            r#"{"period":"current_calendar_month","generated_at_unix":1,"budget_eur":50.0,"spent_eur":1.0,"remaining_eur":49.0,"over_budget":false,"reserved_eur":0.0,"remaining_hard_eur":49.0,"above_soft_budget":false,"requests":2,"input_tokens":10,"output_tokens":5,"cache_read_tokens":3,"cache_write_tokens":0,"total_tokens":18,"by_backend":[],"by_model":[],"daily":[],"pricing":{"source":"fixture","updated_at":"2026-09-01"}}"#,
        )
        .unwrap();
        assert_eq!(report.total_tokens, 18);
        // An older Core omits the analysis fields: not measured, never zero.
        assert_eq!(report.failures, None);
        assert_eq!(report.latency_p50_ms, None);
        assert!(report.by_agent.is_none());
        let value = serde_json::to_value(&report).unwrap();
        for field in [
            "failures",
            "fallbacks",
            "latency_p95_ms",
            "by_agent",
            "failures_by_category",
        ] {
            assert_eq!(value[field], serde_json::Value::Null, "{field}");
        }
    }

    #[test]
    fn usage_report_keeps_uninstrumented_dimensions_null_and_measured_values() {
        let report: UsageReport = serde_json::from_str(
            r#"{"period":"current_calendar_month","generated_at_unix":1,"budget_eur":20.0,"spent_eur":1.0,"remaining_eur":19.0,"over_budget":false,"reserved_eur":0.0,"remaining_hard_eur":19.0,"above_soft_budget":false,"requests":3,"input_tokens":2,"output_tokens":3,"cache_read_tokens":0,"cache_write_tokens":0,"total_tokens":5,"failures":null,"fallbacks":null,"latency_p50_ms":120,"latency_p95_ms":900,"by_backend":[{"backend":"ollama-cloud","spent_eur":1.0,"requests":3,"input_tokens":2,"output_tokens":3,"cache_read_tokens":0,"cache_write_tokens":0,"total_tokens":5,"failures":null,"fallbacks":null,"latency_p50_ms":120,"latency_p95_ms":900}],"by_model":[{"backend":"ollama-cloud","model":"m","spent_eur":1.0,"requests":3,"input_tokens":2,"output_tokens":3,"cache_read_tokens":0,"cache_write_tokens":0,"total_tokens":5,"failures":0,"fallbacks":2}],"daily":[],"by_agent":[{"agent_id":"researcher","requests":3,"input_tokens":2,"output_tokens":3,"total_tokens":5,"spent_eur":1.0,"failures":null,"fallbacks":null,"latency_p50_ms":120,"latency_p95_ms":null,"last_used":"2026-10-04T10:00:00+00:00"}],"failures_by_category":[{"category":"timeout","requests":4}],"pricing":{"source":"fixture","updated_at":"2026-09-01"}}"#,
        )
        .unwrap();
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["failures"], serde_json::Value::Null);
        assert_eq!(value["latency_p50_ms"], 120);
        assert_eq!(value["by_backend"][0]["failures"], serde_json::Value::Null);
        assert_eq!(value["by_backend"][0]["latency_p95_ms"], 900);
        // A measured zero stays a zero.
        assert_eq!(value["by_model"][0]["failures"], 0);
        assert_eq!(value["by_model"][0]["fallbacks"], 2);
        assert_eq!(value["by_agent"][0]["agent_id"], "researcher");
        assert_eq!(value["by_agent"][0]["fallbacks"], serde_json::Value::Null);
        assert_eq!(value["failures_by_category"][0]["category"], "timeout");
    }

    #[test]
    fn ai_account_status_rejects_provider_credentials_in_frontend_payload() {
        let safe = r#"{"provider":"claude","worker":"jarvis-claude","state":"connected","billing":"overage_unverified","runtime":"inactive"}"#;
        let row: AiAccountRecord = serde_json::from_str(safe).unwrap();
        assert_eq!(row.billing, "overage_unverified");
        let with_token = safe.replace(
            "\"runtime\"",
            "\"access_token\":\"canary-secret\",\"runtime\"",
        );
        assert!(serde_json::from_str::<AiAccountRecord>(&with_token).is_err());
    }

    #[test]
    fn ai_worker_action_runs_a_fixed_command_and_rejects_extra_fields() {
        let request = |json: &str| serde_json::from_str::<AiWorkerRequest>(json);
        assert_eq!(
            request(r#"{"provider":"claude","action":"enable"}"#)
                .unwrap()
                .arguments(),
            [ADMIN, "accounts", "worker", "enable", "claude"]
        );
        assert_eq!(
            request(r#"{"provider":"claude","action":"disable"}"#)
                .unwrap()
                .arguments(),
            [ADMIN, "accounts", "worker", "disable", "claude"]
        );
        assert!(request(r#"{"provider":"claude","action":"enable","password":"x"}"#).is_err());
        assert!(request(r#"{"provider":"codex","action":"enable"}"#).is_err());
        assert!(request(r#"{"provider":"claude","action":"restart"}"#).is_err());
        assert!(request(r#"{"provider":"claude"}"#).is_err());
    }

    #[test]
    fn ai_accounts_need_one_row_per_login_with_its_own_worker() {
        let row = |provider: &str, worker: &str| AiAccountRecord {
            provider: provider.to_owned(),
            worker: worker.to_owned(),
            state: "logged_out".to_owned(),
            billing: "unverified".to_owned(),
            runtime: "inactive".to_owned(),
            legacy_identity: false,
        };
        let claude = row("claude", "jarvis-claude");
        let codex = row("codex", "jarvis-codex");
        assert!(validate_ai_accounts(vec![claude.clone(), codex.clone()]).is_ok());
        assert!(validate_ai_accounts(vec![claude.clone()]).is_err());
        assert!(validate_ai_accounts(vec![claude.clone(), codex.clone(), codex.clone()]).is_err());
        // The retired separate chat login is no longer a row.
        let chat = row("codex-chat", "jarvis-codex-chat");
        assert!(validate_ai_accounts(vec![claude.clone(), codex.clone(), chat]).is_err());
        // Only the Codex row may report the retired identity.
        let legacy = AiAccountRecord {
            legacy_identity: true,
            ..codex.clone()
        };
        assert!(validate_ai_accounts(vec![claude.clone(), legacy.clone()]).is_ok());
        let wrong = AiAccountRecord {
            legacy_identity: true,
            ..claude.clone()
        };
        assert!(validate_ai_accounts(vec![wrong, codex.clone()]).is_err());
        // A Claude CLI outside the reviewed contract is a state, not an error.
        let incompatible = AiAccountRecord {
            state: "incompatible_runtime".to_owned(),
            ..claude.clone()
        };
        assert!(validate_ai_accounts(vec![incompatible, codex.clone()]).is_ok());
        // So is a host tool that the account helper refuses to run.
        let host = AiAccountRecord {
            state: "host_unsupported".to_owned(),
            ..claude.clone()
        };
        assert!(validate_ai_accounts(vec![host, codex.clone()]).is_ok());
        let unknown = AiAccountRecord {
            state: "surprise".to_owned(),
            ..claude.clone()
        };
        assert!(validate_ai_accounts(vec![unknown, codex.clone()]).is_err());
        assert!(validate_ai_accounts(vec![claude, row("codex", "jarvis-codex-chat")]).is_err());
        assert!(serde_json::from_str::<AiAccountProvider>("\"codex-chat\"").is_err());
    }

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn persona_hashes_are_strict() {
        assert!(valid_sha256(HASH_A) && valid_sha256(HASH_B));
        for hash in [
            "",
            &HASH_B[..63],
            &format!("{HASH_B}0"),
            &HASH_B.to_uppercase(),
            &format!("{}g", &HASH_B[..63]),
            &format!("{} ", &HASH_B[..63]),
            &format!("-{}", &HASH_B[..63]),
            "../../../../etc/jarvis/Jarvis.md",
        ] {
            assert!(!valid_sha256(hash), "{hash}");
        }
    }

    #[test]
    fn persona_requests_map_to_fixed_arguments() {
        let parse = |json: &str| serde_json::from_str::<PersonaMutation>(json);
        let install = parse(&format!(
            r#"{{"action":"install","expect_sha256":"{HASH_A}"}}"#
        ))
        .unwrap();
        assert_eq!(
            persona_request(&install).unwrap(),
            (
                ["persona", "install", "--expect-sha256", HASH_A, "--yes"]
                    .map(str::to_owned)
                    .to_vec(),
                MIGRATE_WAIT
            )
        );
        let rollback = parse(&format!(
            r#"{{"action":"rollback","to_sha256":"{HASH_B}"}}"#
        ))
        .unwrap();
        assert_eq!(
            persona_request(&rollback).unwrap(),
            (
                ["persona", "rollback", "--to", HASH_B, "--yes"]
                    .map(str::to_owned)
                    .to_vec(),
                MIGRATE_WAIT
            )
        );
    }

    #[test]
    fn persona_requests_reject_paths_free_arguments_and_bad_hashes() {
        for payload in [
            r#"{"action":"install"}"#,
            r#"{"action":"rollback"}"#,
            r#"{"action":"edit","path":"/etc/jarvis/Jarvis.md"}"#,
            r#"{"action":"validate"}"#,
            &format!(r#"{{"action":"install","expect_sha256":"{HASH_A}","source":"/tmp/x"}}"#),
            &format!(r#"{{"action":"install","expect_sha256":"{HASH_A}","yes":false}}"#),
            &format!(r#"{{"action":"rollback","to_sha256":"{HASH_A}","args":["--help"]}}"#),
            &format!(r#"{{"action":"rollback","expect_sha256":"{HASH_A}"}}"#),
        ] {
            assert!(
                serde_json::from_str::<PersonaMutation>(payload).is_err(),
                "{payload}"
            );
        }
        for hash in ["--help", "HEAD", &HASH_A.to_uppercase(), &HASH_A[..12]] {
            for request in [
                PersonaMutation::Install {
                    expect_sha256: hash.to_owned(),
                },
                PersonaMutation::Rollback {
                    to_sha256: hash.to_owned(),
                },
            ] {
                assert!(persona_request(&request).is_err(), "{hash}");
                // The privileged side refuses it before running anything.
                assert_eq!(
                    run_broker_request(BrokerRequest::PersonaMutation { request }).err(),
                    Some("persona hash must be a full lowercase SHA-256".to_owned())
                );
            }
        }
        // The broker protocol only carries the typed request.
        assert!(serde_json::from_str::<BrokerRequest>(&format!(
            r#"{{"operation":"persona_mutation","request":{{"action":"install","expect_sha256":"{HASH_A}","path":"/tmp/x"}}}}"#
        ))
        .is_err());
        assert!(serde_json::from_str::<BrokerRequest>(
            r#"{"operation":"persona_mutation","request":{"action":"install","expect_sha256":"--yes"}}"#
        )
        .is_ok_and(|request| run_broker_request(request).is_err()));
    }

    #[test]
    fn persona_status_parses_the_cli_json_into_safe_metadata() {
        let json = format!(
            r##"{{"max_bytes":32768,
                "installed":{{"sha256":"{HASH_A}","bytes":120,"modified":1760000000,"problem":null}},
                "candidate":{{"commit":"0123456789ab","signature":"verified","sha256":"{HASH_B}","bytes":130,"problem":"persona must start with a \"# \" heading"}},
                "candidate_error":null,
                "history":[
                  {{"sha256":"{HASH_A}","bytes":120,"modified":1760000000,"problem":null,"installed":true}},
                  {{"sha256":"{HASH_B}","bytes":99,"modified":1750000000,"problem":"content does not match its hash","installed":false}}
                ]}}"##
        );
        let status = validate_persona_status(parse_json(&json).unwrap()).unwrap();
        assert_eq!(status.installed.as_ref().unwrap().sha256, HASH_A);
        assert!(!status.installed.as_ref().unwrap().installed);
        let candidate = status.candidate.as_ref().unwrap();
        assert!(matches!(candidate.signature, PersonaSignature::Verified));
        assert_eq!(candidate.problem.as_deref(), Some("missing_heading"));
        assert!(status.history[0].installed);
        assert_eq!(status.history[1].problem.as_deref(), Some("hash_mismatch"));
        assert_eq!(
            persona_problem_code("persona is writable by group or others"),
            "unsafe_mode"
        );

        for (error, code) in [
            (
                "private agent configuration is unavailable: No such file or directory (os error 2)",
                "configuration_unavailable",
            ),
            ("private agent configuration is unsafe", "configuration_invalid"),
            ("private agent checkout path is invalid", "configuration_invalid"),
            (
                "private agent checkout is unavailable: No such file or directory (os error 2)",
                "checkout_unavailable",
            ),
            (
                "private agent checkout path is not root-controlled: /home/owner/agents",
                "checkout_not_root_controlled",
            ),
            (
                "private agent checkout is not root-controlled: /srv/agents/.git/config is not root-controlled",
                "checkout_not_root_controlled",
            ),
            ("private agent checkout is not a Git checkout", "checkout_not_git"),
            ("private agent checkout has no valid commit", "no_commit"),
            ("commit 0123456789ab has no persona", "no_persona"),
            ("/usr/bin/git is not a root-owned executable", "unavailable"),
        ] {
            let json = format!(
                r#"{{"max_bytes":32768,"installed":null,"candidate":null,"candidate_error":{},"history":[]}}"#,
                serde_json::to_string(error).unwrap()
            );
            let status = validate_persona_status(parse_json(&json).unwrap()).unwrap();
            assert_eq!(status.candidate_error.as_deref(), Some(code), "{error}");
        }
        // A too-large candidate has no hash.
        let large = r#"{"max_bytes":32768,"installed":null,"candidate":{"commit":"abc","signature":"untrusted","sha256":null,"bytes":null,"problem":"persona exceeds 32768 bytes"},"candidate_error":null,"history":[]}"#;
        let status = validate_persona_status(parse_json(large).unwrap()).unwrap();
        assert_eq!(
            status.candidate.unwrap().problem.as_deref(),
            Some("too_large")
        );
    }

    #[test]
    fn persona_status_rejects_content_and_unexpected_metadata() {
        let with = |installed: &str, candidate: &str| {
            format!(
                r#"{{"max_bytes":32768,"installed":{installed},"candidate":{candidate},"candidate_error":null,"history":[]}}"#
            )
        };
        let version = |hash: &str, extra: &str| {
            format!(r#"{{"sha256":"{hash}","bytes":1,"modified":1,"problem":null{extra}}}"#)
        };
        for json in [
            with(&version(HASH_A, r##","text":"# Jarvis""##), "null"),
            with(
                "null",
                r#"{"commit":"abc","signature":"verified","sha256":null,"bytes":null,"problem":null,"content":"x"}"#,
            ),
            with(
                "null",
                r#"{"commit":"abc","signature":"maybe","sha256":null,"bytes":null,"problem":null}"#,
            ),
        ] {
            assert!(parse_json::<PersonaStatus>(&json).is_err(), "{json}");
        }
        for json in [
            with(&version("not-a-hash", ""), "null"),
            with(&version(&HASH_A.to_uppercase(), ""), "null"),
            with(
                "null",
                r#"{"commit":"main;id","signature":"verified","sha256":null,"bytes":null,"problem":null}"#,
            ),
            with(
                "null",
                r#"{"commit":"abc","signature":"verified","sha256":"ABC","bytes":null,"problem":null}"#,
            ),
        ] {
            assert!(
                validate_persona_status(parse_json(&json).unwrap()).is_err(),
                "{json}"
            );
        }
        // Unknown problem text is never passed on.
        let json = with(
            &version(HASH_A, "").replace("null", r##""# Jarvis persona text""##),
            "null",
        );
        let status = validate_persona_status(parse_json(&json).unwrap()).unwrap();
        assert_eq!(
            status.installed.unwrap().problem.as_deref(),
            Some("unrecognized")
        );
        // The history is bounded.
        let entry = version(HASH_A, "");
        let json = format!(
            r#"{{"max_bytes":1,"installed":null,"candidate":null,"candidate_error":null,"history":[{}]}}"#,
            vec![entry; 40].join(",")
        );
        let status = validate_persona_status(parse_json(&json).unwrap()).unwrap();
        assert_eq!(status.history.len(), PERSONA_HISTORY_LIMIT);
    }

    #[test]
    fn persona_outcomes_include_restored_and_unchanged_results() {
        let output = |stdout: &str| {
            Ok(ProgramOutput {
                success: true,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            })
        };
        let installed = persona_outcome(
            false,
            output("jarvis persona: persona aaaaaaaaaaaa is active and Core is ready\n"),
        )
        .unwrap();
        assert!(installed.success);
        assert_eq!(installed.summary, "Persona installed and Core is ready");
        assert!(installed.detail.contains("is active and Core is ready"));

        let rolled_back = persona_outcome(
            true,
            output("jarvis persona: persona aaaaaaaaaaaa is active and Core is ready\n"),
        )
        .unwrap();
        assert_eq!(rolled_back.summary, "Persona rolled back and Core is ready");

        let unchanged = persona_outcome(
            false,
            output("jarvis persona: persona aaaaaaaaaaaa is already installed\n"),
        )
        .unwrap();
        assert!(unchanged.success);
        assert!(unchanged.summary.contains("nothing changed"));

        let restored = persona_outcome(
            false,
            Err("jarvis: Core did not become ready with aaaaaaaaaaaa: not ready; restored the previous persona bbbbbbbbbbbb and Core is ready".to_owned()),
        )
        .unwrap();
        assert!(!restored.success);
        assert!(restored.summary.contains("previous persona was restored"));
        assert!(restored.detail.contains("bbbbbbbbbbbb"));

        let restore_failed = "jarvis: Core did not become ready; restoring the previous persona bbbbbbbbbbbb also failed: x";
        assert_eq!(
            persona_outcome(false, Err(restore_failed.to_owned())).err(),
            Some(restore_failed.to_owned())
        );
        let audit_failed = "jarvis: persona audit event failed (logger failed) after: Core did not become ready; restored the previous persona bbbbbbbbbbbb and Core is ready";
        assert_eq!(
            persona_outcome(false, Err(audit_failed.to_owned())).err(),
            Some(audit_failed.to_owned())
        );
        let refused = "jarvis: candidate persona aaaaaaaaaaaa does not match --expect-sha256";
        assert_eq!(
            persona_outcome(false, Err(refused.to_owned())).err(),
            Some(refused.to_owned())
        );
    }
}
