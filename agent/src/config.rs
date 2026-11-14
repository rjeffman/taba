//! Configuration: `reviewer.toml` discovery, env overrides, defaults.
//!
//! Precedence: CLI flags > env (`REVIEWER_*`) > config file > defaults.
//! A missing config file is not an error; a malformed one is.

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
pub struct ProviderConfig {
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

impl ProviderConfig {
    /// Overlay `self` on top of `base`: every field of `self` that is
    /// set replaces the base value; unset fields inherit from `base`.
    fn merged_over(self, base: &Self) -> Self {
        Self {
            base_url: self.base_url.or_else(|| base.base_url.clone()),
            default_model: self.default_model.or_else(|| base.default_model.clone()),
            reasoning_effort: self.reasoning_effort.or_else(|| base.reasoning_effort.clone()),
            json_mode: self.json_mode.or(base.json_mode),
            api_key_env: self.api_key_env.or_else(|| base.api_key_env.clone()),
            api_key_keyring: self.api_key_keyring.or_else(|| base.api_key_keyring.clone()),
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
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitsConfig {
    pub max_concurrency: usize,
    pub request_timeout_secs: u64,
    pub max_retries: u32,
    pub retry_base_delay_ms: u64,
    /// Maximum tokens of diff context; plain integer or `K`/`M` string
    /// ("60K").
    #[serde(deserialize_with = "de_token_count")]
    pub max_diff_tokens: Option<u32>,
    /// Output token cap per LLM round; plain integer or `K`/`M` string;
    /// `Some(0)` disables the cap.
    #[serde(deserialize_with = "de_token_count")]
    pub max_output_tokens: Option<u32>,
    pub context_expansion_lines: usize,
    /// Time budget per `[agents.<id>] preflight` entry. Gates that build
    /// and test real packages need hours, not the 30 s tool-call limit.
    pub preflight_timeout_secs: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 4,
            request_timeout_secs: 120,
            max_retries: 3,
            retry_base_delay_ms: 500,
            max_diff_tokens: Some(60_000),
            // ~4x the largest legitimate specialist answer (bounded
            // JSON: max_findings findings + one repair round); only
            // runaway generation ever hits it.
            max_output_tokens: Some(16_384),
            context_expansion_lines: 5,
            preflight_timeout_secs: 3600,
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


/// A named provider/roles profile selected with `--profile NAME`.
/// Profile fields merge over their base counterparts (set fields win,
/// unset fields inherit).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    pub provider: Option<ProviderConfig>,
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
    pub provider: Option<ProviderConfig>,
    pub roles: Option<RolesConfig>,
    pub limits: Option<LimitsConfig>,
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
    /// Profile in use for this run: the name selected via `--profile`,
    /// `REVIEWER_PROFILE`, or the config file's `profile` key; `None`
    /// when the base configuration is used.
    pub active_profile: Option<String>,
    /// Profile names available in the loaded configuration file, in
    /// sorted order. Empty when no configuration file exists.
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
    /// Path the configuration was loaded from, for metadata.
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
            reasoning_effort: None,
            limits: LimitsConfig::default(),
            agents: std::collections::BTreeMap::new(),
            pricing: Pricing::new(),
            skills: SkillsConfig::default(),
            active_profile: None,
            available_profiles: Vec::new(),
            source: None,
        }
    }
}

impl Config {
    /// Load configuration from an explicit path, or discover it:
    /// `./reviewer.toml`, then `~/.config/reviewer/reviewer.toml`.
    /// When `profile` is given (or the file's `profile` key, or the
    /// `REVIEWER_PROFILE` environment variable, in that precedence),
    /// the named profile's provider/roles merge field-by-field over
    /// the base ones (profile values win; unset fields inherit).
    pub fn load<'a>(
        explicit: Option<&Path>,
        profile: impl Into<ProfileSelection<'a>>,
    ) -> anyhow::Result<Self> {
        let profile = profile.into();
        let (path, file): (Option<PathBuf>, Option<ConfigFile>) = match explicit {
            Some(path) => {
                if !path.is_file() {
                    anyhow::bail!("config file is not a readable file: {}", path.display());
                }
                let text = std::fs::read_to_string(path)?;
                (Some(path.to_owned()), Some(toml::from_str(&text)?))
            }
            None => match discover_config_file() {
                Some(path) => {
                    let text = std::fs::read_to_string(&path)?;
                    (Some(path), Some(toml::from_str(&text)?))
                }
                None => (None, None),
            },
        };

        let mut file = file.unwrap_or_default();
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
        config.source = path;
        config.apply_env();
        Ok(config)
    }

    fn from_file(file: ConfigFile) -> Self {
        let provider = file.provider.unwrap_or_default();
        let roles = file.roles.unwrap_or_default();
        let default_model = provider.default_model.clone();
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
            synthesizer_model: roles
                .synthesizer
                .and_then(|r| r.model)
                .or(default_model.clone()),
            planner_model: roles.planner.and_then(|r| r.model).or(default_model),
            reasoning_effort: provider.reasoning_effort,
            active_profile: None,
            available_profiles: Vec::new(),
            limits: file.limits.unwrap_or_default(),
            agents: file.agents,
            pricing: file.pricing,
            skills: file.skills.unwrap_or_default(),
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
            if let Ok(v) = std::env::var(var) {
                if !v.is_empty() {
                    *target = Some(v);
                }
            }
        }
        if let Ok(v) = std::env::var("REVIEWER_MODEL") {
            if !v.is_empty() {
                self.specialist_model = Some(v.clone());
                self.synthesizer_model = Some(v);
            }
        }
    }
}

fn discover_config_file() -> Option<PathBuf> {
    if Path::new(CONFIG_FILE_NAME).is_file() {
        return Some(PathBuf::from(CONFIG_FILE_NAME));
    }
    if let Ok(dir) = std::env::var("HOME") {
        let path = PathBuf::from(dir)
            .join(".config/reviewer")
            .join(CONFIG_FILE_NAME);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReviewMode;

    #[test]
    fn defaults_apply_without_file() {
        let config = Config::from_file(ConfigFile::default());
        assert_eq!(config.limits.max_concurrency, 4);
        assert_eq!(config.limits.max_retries, 3);
        assert!(config.base_url.is_none());
    }

    #[test]
    fn token_counts_accept_k_and_m_suffixes() {
        assert_eq!(parse_token_count("10240"), Ok(10240));
        assert_eq!(parse_token_count("10K"), Ok(10 * 1024));
        assert_eq!(parse_token_count("10k"), Ok(10 * 1024));
        assert_eq!(parse_token_count("2M"), Ok(2 * 1024 * 1024));
        assert_eq!(parse_token_count(" 1_000 "), Ok(1000));
        assert!(parse_token_count("10X").is_err());
        assert!(parse_token_count("").is_err());
        assert!(parse_token_count("K").is_err());
    }

    #[test]
    fn provider_reasoning_effort_is_parsed() {
        let text = r#"
[provider]
base_url = "https://api.example.test/v1"
reasoning_effort = "high"
"#;
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        assert_eq!(config.reasoning_effort.as_deref(), Some("high"));

        // Absent key: no effort requested.
        let config = Config::from_file(ConfigFile::default());
        assert_eq!(config.reasoning_effort, None);
    }

    #[test]
    fn token_limits_parse_from_integers_and_suffixed_strings() {
        let text = r#"
[limits]
max_output_tokens = "10K"
max_diff_tokens = "2M"

[agents.correctness]
max_output_tokens = "1K"
"#;
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        assert_eq!(config.limits.max_output_tokens, Some(10_240));
        assert_eq!(config.limits.max_diff_tokens, Some(2 * 1024 * 1024));
        assert_eq!(config.agents["correctness"].max_output_tokens, Some(1024));

        // Plain integers still work.
        let text = "[limits]\nmax_output_tokens = 1234\n";
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        assert_eq!(config.limits.max_output_tokens, Some(1234));
    }

    #[test]
    fn partial_limits_section_keeps_defaults_for_unset_fields() {
        let text = "[limits]\nmax_concurrency = 2\n";
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        assert_eq!(config.limits.max_concurrency, 2);
        assert_eq!(config.limits.max_output_tokens, Some(16_384));
        assert_eq!(config.limits.max_diff_tokens, Some(60_000));
    }

    #[test]
    fn invalid_token_suffix_is_rejected() {
        let text = "[limits]\nmax_output_tokens = \"10X\"\n";
        let err = toml::from_str::<ConfigFile>(text).unwrap_err();
        assert!(err.to_string().contains("invalid token count"));
    }

    #[test]
    fn json_mode_defaults_true_and_can_be_disabled() {
        let text = r#"
[provider]
base_url = "https://api.enmaas.devshift.net/v1"
json_mode = false
"#;
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        assert!(!config.json_mode);

        let config = Config::from_file(ConfigFile::default());
        assert!(config.json_mode);
    }

    #[test]
    fn pricing_is_parsed_per_model() {
        let text = r#"
[provider]
base_url = "https://api.example.test/v1"

[pricing."rits/zai-org/glm-5-3"]
input = 0.5
output = 1.25

[pricing.cheap-model]
input = 0.1
"#;
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        let glm = config.pricing.get("rits/zai-org/glm-5-3").unwrap();
        assert_eq!(glm.input, Some(0.5));
        assert_eq!(glm.output, Some(1.25));
        let cheap = config.pricing.get("cheap-model").unwrap();
        assert_eq!(cheap.input, Some(0.1));
        assert_eq!(cheap.output, None);
        assert!(config.pricing.get("unknown").is_none());
    }

    #[test]
    fn default_model_applies_to_all_roles() {
        let text = r#"
[provider]
base_url = "https://api.enmaas.devshift.net/v1"
default_model = "gateway-model"

[roles]
specialist = { model = "specialist-model" }
"#;
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        // Per-role model wins over the default.
        assert_eq!(config.specialist_model.as_deref(), Some("specialist-model"));
        // Roles without their own model inherit the default.
        assert_eq!(config.synthesizer_model.as_deref(), Some("gateway-model"));
        assert_eq!(config.planner_model.as_deref(), Some("gateway-model"));
    }

    #[test]
    fn toml_overrides_defaults() {
        let text = r#"
[provider]
base_url = "http://localhost:18082/v1"
api_key_env = "LOCAL_KEY"
api_key_keyring = "reviewer"
api_key_keyring_account = "openai"

[limits]
max_concurrency = 2

[agents.security]
enabled = false
max_findings = 5
"#;
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        assert_eq!(
            config.base_url.as_deref(),
            Some("http://localhost:18082/v1")
        );
        assert_eq!(config.limits.max_concurrency, 2);
        assert_eq!(config.limits.request_timeout_secs, 120);
        let security = config.agents.get("security").unwrap();
        assert_eq!(security.enabled, Some(false));
        assert_eq!(security.max_findings, Some(5));
        assert_eq!(config.api_key_keyring.as_deref(), Some("reviewer"));
        assert_eq!(config.api_key_keyring_account.as_deref(), Some("openai"));
    }

    #[test]
    fn malformed_toml_is_rejected() {
        assert!(toml::from_str::<ConfigFile>("[provider\nbase_url").is_err());
    }

    #[test]
    fn explicit_missing_file_is_an_error() {
        let err = Config::load(Some(Path::new("/nonexistent/reviewer.toml")), None).unwrap_err();
        assert!(err.to_string().contains("not a readable file"));
    }

    #[test]
    fn profiles_merge_over_base_configuration() {
        let text = r#"
[provider]
base_url = "https://api.openai.com/v1"
default_model = "base-model"
json_mode = true
api_key_env = "BASE_KEY"

[roles]
specialist = { model = "base-model" }
synthesizer = { model = "base-synth" }

[profiles.local]
provider = { base_url = "http://localhost:18082/v1" }
roles = { specialist = { model = "local-model" } }
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewer.toml");
        std::fs::write(&path, text).unwrap();

        let base = Config::load(Some(&path), None).unwrap();
        assert_eq!(base.base_url.as_deref(), Some("https://api.openai.com/v1"));
        assert_eq!(base.specialist_model.as_deref(), Some("base-model"));

        let local = Config::load(Some(&path), Some("local")).unwrap();
        // Set profile fields win.
        assert_eq!(local.base_url.as_deref(), Some("http://localhost:18082/v1"));
        assert_eq!(local.specialist_model.as_deref(), Some("local-model"));
        // Unset profile fields inherit the base values instead of
        // falling back to library defaults.
        assert_eq!(local.default_model.as_deref(), Some("base-model"));
        assert_eq!(local.json_mode, true);
        assert_eq!(local.api_key_env.as_deref(), Some("BASE_KEY"));
        assert_eq!(local.synthesizer_model.as_deref(), Some("base-synth"));
        assert_eq!(local.active_profile.as_deref(), Some("local"));

        let err = Config::load(Some(&path), Some("missing")).unwrap_err();
        assert!(err.to_string().contains("profile 'missing' is not defined"));
        assert!(err.to_string().contains("available: local"));
    }

    #[test]
    fn profile_unset_provider_fields_fall_through_to_defaults() {
        // A profile that only overrides the model keeps the base
        // endpoint; with no base endpoint either, the library default
        // (`json_mode = true`, no base URL) applies.
        let text = r#"
[provider]
base_url = "https://api.openai.com/v1"

[profiles.model-only]
provider = { default_model = "fast-model" }
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewer.toml");
        std::fs::write(&path, text).unwrap();

        let config = Config::load(Some(&path), Some("model-only")).unwrap();
        assert_eq!(config.base_url.as_deref(), Some("https://api.openai.com/v1"));
        assert_eq!(config.default_model.as_deref(), Some("fast-model"));
    }

    #[test]
    fn config_file_profile_key_selects_default_profile() {
        let text = r#"
profile = "fast"

[provider]
base_url = "https://api.openai.com/v1"

[profiles.fast]
provider = { base_url = "http://localhost:18083/v1" }

[profiles.slow]
provider = { base_url = "http://localhost:18084/v1" }
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewer.toml");
        std::fs::write(&path, text).unwrap();

        // The file's own `profile` key selects the default.
        let config = Config::load(Some(&path), None).unwrap();
        assert_eq!(config.active_profile.as_deref(), Some("fast"));
        assert_eq!(config.base_url.as_deref(), Some("http://localhost:18083/v1"));
        assert_eq!(
            config.available_profiles,
            vec!["fast".to_owned(), "slow".to_owned()]
        );

        // An explicit profile wins over the file's default.
        let config = Config::load(Some(&path), Some("slow")).unwrap();
        assert_eq!(config.active_profile.as_deref(), Some("slow"));
        assert_eq!(config.base_url.as_deref(), Some("http://localhost:18084/v1"));

        // A file default naming no profile entry is an error.
        let text = "profile = \"missing\"\n";
        std::fs::write(&path, text).unwrap();
        let err = Config::load(Some(&path), None).unwrap_err();
        assert!(err.to_string().contains("profile 'missing' is not defined"));
    }


    #[test]
    fn base_selection_overrides_file_default_profile() {
        let text = r#"
profile = "fast"

[provider]
base_url = "https://api.openai.com/v1"

[profiles.fast]
provider = { base_url = "http://localhost:18083/v1" }
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewer.toml");
        std::fs::write(&path, text).unwrap();

        // Explicit base selection ignores the file's `profile` key.
        let config = Config::load(Some(&path), ProfileSelection::Base).unwrap();
        assert_eq!(config.active_profile, None);
        assert_eq!(
            config.base_url.as_deref(),
            Some("https://api.openai.com/v1")
        );

        // Default selection honors it.
        let config = Config::load(Some(&path), ProfileSelection::Default).unwrap();
        assert_eq!(config.active_profile.as_deref(), Some("fast"));
    }

    #[test]
    fn skills_directories_and_agent_skill_are_parsed() {
        let text = r#"
[skills]
directories = ["./skills", "/opt/reviewer-skills"]

[agents.correctness]
skill = "rust-correctness"
"#;
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        assert_eq!(
            config.skills.directories,
            vec![
                std::path::PathBuf::from("./skills"),
                std::path::PathBuf::from("/opt/reviewer-skills")
            ]
        );
        assert_eq!(
            config.agents["correctness"].skill.as_deref(),
            Some("rust-correctness")
        );

        // Absent sections default to empty.
        let config = Config::from_file(ConfigFile::default());
        assert!(config.skills.directories.is_empty());
        assert!(!config.agents.contains_key("correctness"));
    }

    #[test]
    fn agent_preflight_and_timeout_are_parsed() {
        let text = r#"
[limits]
preflight_timeout_secs = 7200

[agents.correctness]
skill = "ci-freeipa-review"
[agents.correctness.preflight]
shared = ["ipa-gate all"]
local = ["ipa-gate build"]
pr = ["ipa-gate smoke"]
"#;
        let file: ConfigFile = toml::from_str(text).unwrap();
        let config = Config::from_file(file);
        assert_eq!(config.limits.preflight_timeout_secs, 7200);
        let preflight = &config.agents["correctness"].preflight;
        assert_eq!(
            preflight.entries_for(&ReviewMode::Local),
            vec!["ipa-gate all".to_owned(), "ipa-gate build".to_owned()]
        );
        assert_eq!(
            preflight.entries_for(&ReviewMode::PullRequest {
                base: "b".to_owned(),
                head: "h".to_owned()
            }),
            vec!["ipa-gate all".to_owned(), "ipa-gate smoke".to_owned()]
        );

        // Defaults: one hour per entry, no preflight entries.
        let config = Config::from_file(ConfigFile::default());
        assert_eq!(config.limits.preflight_timeout_secs, 3600);
        assert!(config
            .agents
            .values()
            .all(|agent| agent.preflight.entries_for(&ReviewMode::Local).is_empty()));
        assert!(config.agents.values().all(|agent| agent
            .preflight
            .entries_for(&ReviewMode::PullRequest {
                base: "b".to_owned(),
                head: "h".to_owned()
            })
            .is_empty()));
    }
}
