//! Configuration: `reviewer.toml` discovery, env overrides, defaults.
//!
//! Precedence: CLI flags > env (`REVIEWER_*`) > merged configuration
//! (global file overlaid by the project/`-c` file) > defaults.
//! A missing file is not an error; a malformed one is.
use crate::report::Confidence;

use serde::{Deserialize, Deserializer};

/// Parse a token count that may carry a binary unit suffix: `10K` =
/// 10 * 1024, `2M` = 2 * 1024 * 1024. Plain integers (and underscores)
/// pass through unchanged. Case-insensitive; `B` is not a suffix.
pub(crate) fn parse_token_count(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    let (digits, multiplier) = match trimmed.chars().last() {
        Some('k' | 'K') => (&trimmed[..trimmed.len() - 1], 1024u64),
        Some('m' | 'M') => (&trimmed[..trimmed.len() - 1], 1024 * 1024),
        _ => (trimmed, 1),
    };
    let base: u64 = digits
        .replace('_', "")
        .parse()
        .map_err(|_| format!("invalid token count: {text:?}"))?;
    base.checked_mul(multiplier)
        .ok_or_else(|| format!("token count overflow: {text:?}"))
}

/// Deserialize a token count from a TOML integer or a string with an
/// optional `K`/`M` binary unit suffix (`"10K"`, `"2M"`). Returns
/// `None` when the key is absent.
pub(crate) fn de_token_count<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IntOrString {
        Int(u64),
        Str(String),
    }
    match Option::<IntOrString>::deserialize(deserializer)? {
        None => Ok(None),
        Some(IntOrString::Int(v)) => u32::try_from(v)
            .map(Some)
            .map_err(|_| serde::de::Error::custom(format!("token count out of range: {v}"))),
        Some(IntOrString::Str(s)) => {
            let parsed = parse_token_count(&s).and_then(|v| {
                u32::try_from(v).map_err(|_| format!("token count out of range: {s:?}"))
            });
            parsed.map(Some).map_err(serde::de::Error::custom)
        }
    }
}

use std::path::{Path, PathBuf};

pub const CONFIG_FILE_NAME: &str = "reviewer.toml";

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct LlmProviderConfig {
    pub base_url: Option<String>,
    /// Default model for every role (specialist, synthesizer, planner)
    /// that does not name its own model. Multi-model gateways such as
    /// EnMaaS require a model on every request, so this is the one knob
    /// that configures them without per-role entries.
    pub default_model: Option<String>,
    /// Default thinking depth for every role
    /// ("minimal"|"low"|"medium"|"high"|"xhigh"), forwarded as
    /// `reasoning_effort`; per-agent `[agents.<id>] reasoning_effort`
    /// overrides it for that angle.
    pub reasoning_effort: Option<String>,
    /// Send `response_format: {"type": "json_object"}` (default true).
    /// Grammar-constrained ("guided") decoding on some gateways —
    /// notably vLLM-backed ones such as EnMaaS — is several times
    /// slower than free-form generation, and the pipeline already
    /// tolerates non-JSON replies, so set this to false there.
    pub json_mode: Option<bool>,
    /// Context window of `default_model` in tokens, K and M suffixes
    /// accepted (e.g. `context_window = "256K"`). Drives the expansion
    /// budget: window - output cap - 10% reserve, minus the diff's
    /// approx-token cost. `0` disables model-aware budgeting.
    #[serde(default, deserialize_with = "de_token_count")]
    pub context_window: Option<u32>,
    /// Name of the env var holding the API key. The key itself is never
    /// stored in config.
    pub api_key_env: Option<String>,
    /// System keyring service name to read the API key from when the
    /// environment variable is not set. macOS Keychain and the Linux
    /// Secret Service are supported.
    pub api_key_keyring: Option<String>,
    /// Keyring account (user) name for `api_key_keyring`; defaults to
    /// `"api_key"`.
    pub api_key_keyring_account: Option<String>,
}

impl LlmProviderConfig {
    /// Overlay `self` on top of `base`: every field of `self` that is
    /// set replaces the base value; unset fields inherit from `base`.
    fn merged_over(self, base: &Self) -> Self {
        Self {
            base_url: self.base_url.or_else(|| base.base_url.clone()),
            default_model: self.default_model.or_else(|| base.default_model.clone()),
            reasoning_effort: self
                .reasoning_effort
                .or_else(|| base.reasoning_effort.clone()),
            json_mode: self.json_mode.or(base.json_mode),
            context_window: self.context_window.or(base.context_window),
            api_key_env: self.api_key_env.or_else(|| base.api_key_env.clone()),
            api_key_keyring: self
                .api_key_keyring
                .or_else(|| base.api_key_keyring.clone()),
            api_key_keyring_account: self
                .api_key_keyring_account
                .or_else(|| base.api_key_keyring_account.clone()),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RoleConfig {
    pub model: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RolesConfig {
    pub specialist: Option<RoleConfig>,
    pub synthesizer: Option<RoleConfig>,
    pub planner: Option<RoleConfig>,
    pub deduplicator: Option<RoleConfig>,
}

impl RoleConfig {
    fn merged_over(self, base: &Self) -> Self {
        Self {
            model: self.model.or_else(|| base.model.clone()),
        }
    }
}

impl RolesConfig {
    /// Overlay `self` on top of `base` role by role: a role present in
    /// only one side passes through unchanged; a role present in both
    /// merges field by field.
    fn merged_over(self, base: &Self) -> Self {
        Self {
            specialist: self
                .specialist
                .map(|r| match &base.specialist {
                    Some(base) => r.merged_over(base),
                    None => r,
                })
                .or_else(|| base.specialist.clone()),
            synthesizer: self
                .synthesizer
                .map(|r| match &base.synthesizer {
                    Some(base) => r.merged_over(base),
                    None => r,
                })
                .or_else(|| base.synthesizer.clone()),
            planner: self
                .planner
                .map(|r| match &base.planner {
                    Some(base) => r.merged_over(base),
                    None => r,
                })
                .or_else(|| base.planner.clone()),
            deduplicator: self
                .deduplicator
                .map(|r| match &base.deduplicator {
                    Some(base) => r.merged_over(base),
                    None => r,
                })
                .or_else(|| base.deduplicator.clone()),
        }
    }
}

/// Parse-layer `[limits]`: every field optional so a project file can
/// override single fields without resetting the others. Resolved into
/// [`LimitsConfig`] after merging.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawLimitsConfig {
    pub max_concurrency: Option<usize>,
    pub request_timeout_secs: Option<u64>,
    pub max_retries: Option<u32>,
    pub retry_base_delay_ms: Option<u64>,
    /// Expansion budget cap in tokens; plain integer or `K`/`M` string
    /// ("60K"). When unset, the builder auto-sizes: model-aware sizing
    /// from each participating agent's `context_window` when set, else
    /// the legacy 60K fallback. When set, it hard-caps the budget on
    /// both paths.
    #[serde(default, deserialize_with = "de_token_count")]
    pub max_diff_tokens: Option<u32>,
    /// Output token cap per LLM round; plain integer or `K`/`M` string;
    /// `Some(0)` disables the cap.
    #[serde(default, deserialize_with = "de_token_count")]
    pub max_output_tokens: Option<u32>,
    pub context_expansion_lines: Option<usize>,
    /// Time budget per `[agents.<id>] preflight` entry. Gates that build
    /// and test real packages need hours, not the 30 s tool-call limit.
    pub preflight_timeout_secs: Option<u64>,
    /// Minimum confidence a question needs to reach the report:
    /// `high`, `medium`, or `low`. Questions the reviewing agent is
    /// less confident about are dropped — friction control for human
    /// reviewers, since low-confidence questions are the ones most
    /// often rejected. Default: `high`.
    pub min_question_confidence: Option<Confidence>,
}

impl RawLimitsConfig {
    /// Overlay `self` on `base`: set fields win, unset inherit.
    fn merged_over(self, base: &Self) -> Self {
        Self {
            max_concurrency: self.max_concurrency.or(base.max_concurrency),
            request_timeout_secs: self.request_timeout_secs.or(base.request_timeout_secs),
            max_retries: self.max_retries.or(base.max_retries),
            retry_base_delay_ms: self.retry_base_delay_ms.or(base.retry_base_delay_ms),
            max_diff_tokens: self.max_diff_tokens.or(base.max_diff_tokens),
            max_output_tokens: self.max_output_tokens.or(base.max_output_tokens),
            context_expansion_lines: self
                .context_expansion_lines
                .or(base.context_expansion_lines),
            preflight_timeout_secs: self.preflight_timeout_secs.or(base.preflight_timeout_secs),
            min_question_confidence: self
                .min_question_confidence
                .or(base.min_question_confidence),
        }
    }

    /// Fill unset fields from [`LimitsConfig::default`].
    fn resolved(self) -> LimitsConfig {
        let d = LimitsConfig::default();
        LimitsConfig {
            max_concurrency: self.max_concurrency.unwrap_or(d.max_concurrency),
            request_timeout_secs: self.request_timeout_secs.unwrap_or(d.request_timeout_secs),
            max_retries: self.max_retries.unwrap_or(d.max_retries),
            retry_base_delay_ms: self.retry_base_delay_ms.unwrap_or(d.retry_base_delay_ms),
            max_diff_tokens: self.max_diff_tokens,
            max_output_tokens: self.max_output_tokens.or(d.max_output_tokens),
            context_expansion_lines: self
                .context_expansion_lines
                .unwrap_or(d.context_expansion_lines),
            preflight_timeout_secs: self
                .preflight_timeout_secs
                .unwrap_or(d.preflight_timeout_secs),
            min_question_confidence: self
                .min_question_confidence
                .unwrap_or(d.min_question_confidence),
        }
    }
}

/// Resolved `[limits]`; built from [`RawLimitsConfig`] after file
/// merging, never deserialized directly.
#[derive(Debug, Clone)]
pub struct LimitsConfig {
    pub max_concurrency: usize,
    pub request_timeout_secs: u64,
    pub max_retries: u32,
    pub retry_base_delay_ms: u64,
    /// Expansion budget cap in tokens. `None` = auto-size (model-aware
    /// from each participating agent's `context_window` when set,
    /// otherwise the legacy 60K fallback); `Some(n)` hard-caps the
    /// budget on both paths.
    pub max_diff_tokens: Option<u32>,
    /// Output token cap per LLM round; plain integer or `K`/`M` string;
    /// `Some(0)` disables the cap.
    pub max_output_tokens: Option<u32>,
    pub context_expansion_lines: usize,
    /// Time budget per `[agents.<id>] preflight` entry. Gates that build
    /// and test real packages need hours, not the 30 s tool-call limit.
    pub preflight_timeout_secs: u64,
    /// Minimum confidence a question needs to reach the report:
    /// `high`, `medium`, or `low`. Questions the reviewing agent is
    /// less confident about are dropped — friction control for human
    /// reviewers, since low-confidence questions are the ones most
    /// often rejected. Default: `high`.
    pub min_question_confidence: Confidence,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 4,
            request_timeout_secs: 120,
            max_retries: 3,
            retry_base_delay_ms: 500,
            max_diff_tokens: None,
            // ~4x the largest legitimate specialist answer (bounded
            // JSON: max_findings findings + one repair round); only
            // runaway generation ever hits it.
            max_output_tokens: Some(16_384),
            context_expansion_lines: 5,
            preflight_timeout_secs: 3600,
            min_question_confidence: Confidence::High,
        }
    }
}

/// Deterministic prelude per review mode: `shared` entries run in every
/// review, `local` only for working-tree (or `--patch`) reviews, and
/// `pr` only for pull-request reviews. The effective list for a run is
/// `shared` plus the mode's own list; with no configuration nothing
/// runs in either mode.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreflightConfig {
    #[serde(default)]
    pub shared: Vec<String>,
    #[serde(default)]
    pub local: Vec<String>,
    #[serde(default)]
    pub pr: Vec<String>,
}

impl PreflightConfig {
    /// Entries effective for a review mode: `shared` plus the
    /// mode's own list.
    pub fn entries_for(&self, mode: &crate::ReviewMode) -> Vec<String> {
        let mut entries = self.shared.clone();
        entries.extend(match mode {
            crate::ReviewMode::Local => self.local.clone(),
            crate::ReviewMode::PullRequest { .. } => self.pr.clone(),
        });
        entries
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub enabled: Option<bool>,
    pub model: Option<String>,
    pub max_findings: Option<usize>,
    /// Per-agent output token cap overriding `limits.max_output_tokens`
    /// for this angle; `Some(0)` disables the cap.
    #[serde(default, deserialize_with = "de_token_count")]
    pub max_output_tokens: Option<u32>,
    /// Context window of this agent's model in tokens (K/M suffixes
    /// accepted). Overrides `provider.context_window` for this agent.
    /// `0` disables model-aware budgeting for this agent.
    #[serde(default, deserialize_with = "de_token_count")]
    pub context_window: Option<u32>,
    /// Thinking depth for this angle's model
    /// ("minimal"|"low"|"medium"|"high"|"xhigh"); forwarded as the
    /// `reasoning_effort` request field.
    pub reasoning_effort: Option<String>,
    /// Name of a loaded skill whose instructions replace this agent's
    /// built-in system prompt (and whose scripts become tools).
    pub skill: Option<String>,
    /// Deterministic prelude: skill scripts (`name [args]`, e.g.
    /// `"ipa-gate all"`) run to completion before this agent's first
    /// LLM round; their output is injected into its context as ground
    /// truth. Requires a bound skill; resolved names fail loudly.
    #[serde(default)]
    pub preflight: PreflightConfig,
}

/// Skill discovery settings: directories scanned for skill folders
/// (each containing a `SKILL.md`).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SkillsConfig {
    pub directories: Vec<PathBuf>,
}

/// Configuration of a named git provider (used with `taba --provider NAME`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Provider kind: `"github"` or `"forgejo"`. `None` (the key is
    /// omitted) means "not configured"; resolution defaults to
    /// `forgejo` for custom providers and to the built-in's kind when
    /// overriding a built-in entry. `github` is only useful for
    /// GitHub Enterprise with a custom URL.
    #[serde(rename = "type")]
    pub kind: Option<ProviderKind>,
    /// Instance base URL, e.g. `https://codeberg.org`. Required for
    /// `type = "forgejo"` (custom instances). For `github`, omit to
    /// use github.com; only needed for GitHub Enterprise.
    pub url: Option<String>,
    /// Name of the environment variable holding the API/git token.
    /// Empty or unset env var ⇒ anonymous access.
    pub token_env: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Forgejo,
    Github,
}

/// A named provider/roles profile selected with `--profile NAME`.
/// Profile fields merge over their base counterparts (set fields win,
/// unset fields inherit).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    pub provider: Option<LlmProviderConfig>,
    pub roles: Option<RolesConfig>,
}

/// Profile selection for [`Config::load`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSelection<'a> {
    /// No explicit selection: the `REVIEWER_PROFILE` environment
    /// variable and the file's `profile` key decide.
    Default,
    /// The base configuration: ignore `REVIEWER_PROFILE` and the
    /// file's `profile` key.
    Base,
    /// The named `[profiles.<name>]` entry.
    Named(&'a str),
}

impl<'a> From<Option<&'a str>> for ProfileSelection<'a> {
    fn from(profile: Option<&'a str>) -> Self {
        match profile {
            Some(name) => Self::Named(name),
            None => Self::Default,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    /// Profile applied by default for every run; `--profile NAME` and
    /// the `REVIEWER_PROFILE` environment variable override it. Must
    /// name a `[profiles.<name>]` entry.
    pub profile: Option<String>,
    pub provider: Option<LlmProviderConfig>,
    pub roles: Option<RolesConfig>,
    pub limits: Option<RawLimitsConfig>,
    #[serde(default)]
    pub agents: std::collections::BTreeMap<String, AgentConfig>,
    #[serde(default)]
    pub profiles: std::collections::BTreeMap<String, ProfileConfig>,
    /// Per-model token prices (USD per million tokens), keyed by model.
    #[serde(default)]
    pub pricing: Pricing,
    /// Skill discovery: directories scanned for skill folders.
    #[serde(default)]
    pub skills: Option<SkillsConfig>,
    /// Named git providers for pull-request review
    /// (`taba --provider NAME`); keyed entries replace same-key global
    /// counterparts whole, same merge rule as `agents`/`profiles`.
    #[serde(default)]
    pub providers: std::collections::BTreeMap<String, ProviderConfig>,
}

impl ConfigFile {
    /// Overlay `self` on top of `base`: `profile`, `provider`, `roles`,
    /// and `limits` merge field by field (set fields win); keyed entries
    /// (`agents`, `profiles`, `pricing`, `providers`) replace same-key
    /// entries in `base` whole; `[skills]` replaces the global section whole.
    fn merged_over(self, base: &Self) -> Self {
        fn overlay<T: Clone>(
            over: Option<T>,
            base: &Option<T>,
            merge: impl FnOnce(T, T) -> T,
        ) -> Option<T> {
            match (over, base) {
                (Some(o), Some(b)) => Some(merge(o, b.clone())),
                (Some(o), None) => Some(o),
                (None, b) => b.clone(),
            }
        }
        Self {
            profile: self.profile.or_else(|| base.profile.clone()),
            provider: overlay(self.provider, &base.provider, |o, b| o.merged_over(&b)),
            roles: overlay(self.roles, &base.roles, |o, b| o.merged_over(&b)),
            limits: overlay(self.limits, &base.limits, |o, b| o.merged_over(&b)),
            agents: {
                let mut agents = base.agents.clone();
                agents.extend(self.agents);
                agents
            },
            profiles: {
                let mut profiles = base.profiles.clone();
                profiles.extend(self.profiles);
                profiles
            },
            pricing: {
                let mut pricing = base.pricing.clone();
                pricing.extend(self.pricing);
                pricing
            },
            providers: {
                let mut p = base.providers.clone();
                p.extend(self.providers);
                p
            },
            skills: self.skills.or_else(|| base.skills.clone()),
        }
    }
}

/// Per-model token prices in USD per million tokens; used to estimate
/// review cost. `input` matches prompt tokens, `output` matches
/// completion tokens.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PricingConfig {
    pub input: Option<f64>,
    pub output: Option<f64>,
}

/// Model pricing keyed by model name, e.g. `[pricing."rits/zai-org/glm-5-3"]`.
pub type Pricing = std::collections::BTreeMap<String, PricingConfig>;

/// Fully resolved, read-only configuration for a review run.
#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub json_mode: bool,
    pub api_key_env: Option<String>,
    pub api_key_keyring: Option<String>,
    pub api_key_keyring_account: Option<String>,
    pub specialist_model: Option<String>,
    pub synthesizer_model: Option<String>,
    pub planner_model: Option<String>,
    pub deduplicator_model: Option<String>,
    /// Profile in use for this run: the name selected via `--profile`,
    /// `REVIEWER_PROFILE`, or the config file's `profile` key; `None`
    /// when the base configuration is used.
    pub active_profile: Option<String>,
    /// Profile names available in the merged configuration, in sorted
    /// order. Empty when no configuration file exists.
    pub available_profiles: Vec<String>,
    /// Default thinking depth for every role; per-agent
    /// `[agents.<id>] reasoning_effort` overrides it for that angle.
    pub reasoning_effort: Option<String>,
    pub limits: LimitsConfig,
    pub agents: std::collections::BTreeMap<String, AgentConfig>,
    /// Per-model token prices (USD per million tokens), keyed by model.
    pub pricing: Pricing,
    /// Skill discovery: directories scanned for skill folders.
    pub skills: SkillsConfig,
    /// Named git providers for pull-request review, keyed by name
    /// (`[providers.NAME]`). Empty when no file defines any.
    pub providers: std::collections::BTreeMap<String, ProviderConfig>,
    /// Context window of `[provider] default_model` in tokens
    /// (`[provider] context_window`). `None` when unset.
    pub provider_context_window: Option<u32>,
    /// Path of the overlay file (`-c` or project), else the global
    /// file; for metadata.
    pub source: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: None,
            default_model: None,
            json_mode: true,
            api_key_env: None,
            api_key_keyring: None,
            api_key_keyring_account: None,
            specialist_model: None,
            synthesizer_model: None,
            planner_model: None,
            deduplicator_model: None,
            reasoning_effort: None,
            limits: LimitsConfig::default(),
            agents: std::collections::BTreeMap::new(),
            pricing: Pricing::new(),
            skills: SkillsConfig::default(),
            providers: std::collections::BTreeMap::new(),
            provider_context_window: None,
            active_profile: None,
            available_profiles: Vec::new(),
            source: None,
        }
    }
}

impl Config {
    /// The context window for `agent_id`'s model in tokens: the
    /// per-agent `[agents.<id>] context_window` when set, else the
    /// provider default. `Some(0)` means model-aware budgeting is
    /// explicitly disabled for that agent.
    pub fn context_window_for(&self, agent_id: &str) -> Option<u32> {
        self.agents
            .get(agent_id)
            .and_then(|agent| agent.context_window)
            .or(self.provider_context_window)
    }
    /// Load the merged configuration: the global file
    /// `~/.config/reviewer/reviewer.toml` always loads when present,
    /// then exactly one overlay is applied on top of it — the project
    /// `./reviewer.toml` from the current directory, or `explicit`
    /// (`-c/--config`), which replaces the project slot and does not
    /// stack on it. In the overlay, `profile`, `provider`, `roles`,
    /// and `limits` merge field by field (set fields win); keyed
    /// entries (`agents`, `profiles`, `pricing`, `providers`) and
    /// `[skills]` replace same-key global counterparts whole. When
    /// `profile` is
    /// given (or the merged file's `profile` key, or the
    /// `REVIEWER_PROFILE` environment variable, in that precedence),
    /// the named profile's provider/roles merge field-by-field over
    /// the base ones (profile values win; unset fields inherit).
    pub fn load<'a>(
        explicit: Option<&Path>,
        profile: impl Into<ProfileSelection<'a>>,
    ) -> anyhow::Result<Self> {
        let profile = profile.into();
        if let Some(path) = explicit
            && !path.is_file()
        {
            anyhow::bail!("config file is not a readable file: {}", path.display());
        }
        let global_path = global_config_file();
        let overlay_path = explicit.map(Path::to_owned).or_else(project_config_file);
        let mut file = ConfigFile::default();
        for path in global_path.iter().chain(overlay_path.iter()) {
            let overlay = parse_config_file(path)?;
            file = overlay.merged_over(&file);
        }

        let available: Vec<String> = file.profiles.keys().cloned().collect();
        // Precedence: --profile flag > REVIEWER_PROFILE > the file's
        // own `profile` key. Unknown names fail loudly with the list
        // of defined profiles.
        let requested = match profile {
            ProfileSelection::Named(name) => Some(name.to_owned()),
            ProfileSelection::Base => None,
            ProfileSelection::Default => std::env::var("REVIEWER_PROFILE")
                .ok()
                .filter(|v| !v.is_empty())
                .or_else(|| file.profile.clone()),
        };
        let mut active_profile = None;
        if let Some(name) = requested {
            let selected = file.profiles.remove(&name).ok_or_else(|| {
                anyhow::anyhow!(
                    "profile '{name}' is not defined in the configuration{}",
                    if available.is_empty() {
                        String::new()
                    } else {
                        format!(" (available: {})", available.join(", "))
                    }
                )
            })?;
            if let Some(provider) = selected.provider {
                let base = file.provider.clone().unwrap_or_default();
                file.provider = Some(provider.merged_over(&base));
            }
            if let Some(roles) = selected.roles {
                let base = file.roles.clone().unwrap_or_default();
                file.roles = Some(roles.merged_over(&base));
            }
            active_profile = Some(name);
        }

        let mut config = Self::from_file(file);
        config.active_profile = active_profile;
        config.available_profiles = available;
        config.source = overlay_path.or(global_path);
        config.apply_env();
        Ok(config)
    }

    fn from_file(file: ConfigFile) -> Self {
        let provider = file.provider.unwrap_or_default();
        let roles = file.roles.unwrap_or_default();
        let default_model = provider.default_model.clone();
        let synthesizer_model = roles
            .synthesizer
            .and_then(|r| r.model)
            .or(default_model.clone());
        let deduplicator_model = roles
            .deduplicator
            .and_then(|r| r.model)
            .or(synthesizer_model.clone());
        Self {
            base_url: provider.base_url,
            default_model: provider.default_model,
            json_mode: provider.json_mode.unwrap_or(true),
            api_key_env: provider.api_key_env,
            api_key_keyring: provider.api_key_keyring,
            api_key_keyring_account: provider.api_key_keyring_account,
            specialist_model: roles
                .specialist
                .and_then(|r| r.model)
                .or(default_model.clone()),
            synthesizer_model,
            planner_model: roles.planner.and_then(|r| r.model).or(default_model),
            deduplicator_model,
            reasoning_effort: provider.reasoning_effort,
            provider_context_window: provider.context_window,
            active_profile: None,
            available_profiles: Vec::new(),
            limits: file.limits.map(|l| l.resolved()).unwrap_or_default(),
            agents: file.agents,
            pricing: file.pricing,
            skills: file.skills.unwrap_or_default(),
            providers: file.providers,
            source: None,
        }
    }

    fn apply_env(&mut self) {
        for (var, target) in [
            ("REVIEWER_BASE_URL", &mut self.base_url),
            ("REVIEWER_API_KEY_ENV", &mut self.api_key_env),
            ("REVIEWER_API_KEY_KEYRING", &mut self.api_key_keyring),
            (
                "REVIEWER_API_KEY_ACCOUNT",
                &mut self.api_key_keyring_account,
            ),
        ] {
            if let Ok(v) = std::env::var(var)
                && !v.is_empty()
            {
                *target = Some(v);
            }
        }
        if let Ok(v) = std::env::var("REVIEWER_MODEL")
            && !v.is_empty()
        {
            self.specialist_model = Some(v.clone());
            self.synthesizer_model = Some(v.clone());
            self.deduplicator_model = Some(v);
        }
    }
}

/// The user-global configuration file, when present.
fn global_config_file() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-util"))]
    if let Some(path) = GLOBAL_CONFIG_FILE_OVERRIDE.lock().unwrap().clone() {
        return path.is_file().then_some(path);
    }
    let dir = std::env::var("HOME").ok()?;
    let path = PathBuf::from(dir)
        .join(".config/reviewer")
        .join(CONFIG_FILE_NAME);
    path.is_file().then_some(path)
}

/// `./reviewer.toml` in the current directory, when present.
fn project_config_file() -> Option<PathBuf> {
    Path::new(CONFIG_FILE_NAME)
        .is_file()
        .then(|| PathBuf::from(CONFIG_FILE_NAME))
}

fn parse_config_file(path: &Path) -> anyhow::Result<ConfigFile> {
    let text = anyhow::Context::with_context(std::fs::read_to_string(path), || {
        format!("could not read configuration file {}", path.display())
    })?;
    anyhow::Context::with_context(toml::from_str(&text), || {
        format!("could not parse configuration file {}", path.display())
    })
}

/// Test-only global-config slot override: when set (under `cfg(test)`
/// or the `test-util` feature), [`Config::load`] reads this path
/// instead of `~/.config/reviewer/reviewer.toml`, so test suites can
/// isolate themselves from the user's real global configuration.
#[cfg(any(test, feature = "test-util"))]
pub static GLOBAL_CONFIG_FILE_OVERRIDE: std::sync::Mutex<Option<PathBuf>> =
    std::sync::Mutex::new(None);

/// Test-only serialization for config loading: hold this lock while
/// the global-config override (or the process working directory) is
/// mutated, so concurrent tests cannot observe each other's isolation.
#[cfg(any(test, feature = "test-util"))]
pub static CONFIG_LOAD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests;
