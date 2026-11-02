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
        }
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
}

/// A named provider/roles profile selected with `--profile NAME`.
/// Profile fields replace their base counterparts.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    pub provider: Option<ProviderConfig>,
    pub roles: Option<RolesConfig>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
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
    /// Default thinking depth for every role; per-agent
    /// `[agents.<id>] reasoning_effort` overrides it for that angle.
    pub reasoning_effort: Option<String>,
    pub limits: LimitsConfig,
    pub agents: std::collections::BTreeMap<String, AgentConfig>,
    /// Per-model token prices (USD per million tokens), keyed by model.
    pub pricing: Pricing,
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
            source: None,
        }
    }
}

impl Config {
    /// Load configuration from an explicit path, or discover it:
    /// `./reviewer.toml`, then `~/.config/reviewer/reviewer.toml`.
    /// A missing file yields defaults; a malformed file is an error.
    /// When `profile` is given, its provider/roles replace the base ones.
    pub fn load(explicit: Option<&Path>, profile: Option<&str>) -> anyhow::Result<Self> {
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
        if let Some(name) = profile {
            let selected = file.profiles.remove(name).ok_or_else(|| {
                anyhow::anyhow!("profile '{name}' is not defined in the configuration")
            })?;
            if let Some(provider) = selected.provider {
                file.provider = Some(provider);
            }
            if let Some(roles) = selected.roles {
                file.roles = Some(roles);
            }
        }

        let mut config = Self::from_file(file);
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
            limits: file.limits.unwrap_or_default(),
            agents: file.agents,
            pricing: file.pricing,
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
    fn profiles_replace_provider_and_roles() {
        let text = r#"
[provider]
base_url = "https://api.openai.com/v1"

[roles]
specialist = { model = "base-model" }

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
        assert_eq!(local.base_url.as_deref(), Some("http://localhost:18082/v1"));
        assert_eq!(local.specialist_model.as_deref(), Some("local-model"));

        let err = Config::load(Some(&path), Some("missing")).unwrap_err();
        assert!(err.to_string().contains("profile 'missing' is not defined"));
    }
}
