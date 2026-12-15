use super::*;
use std::sync::MutexGuard;

/// Serialize config-loading tests and point the global slot at a
/// nonexistent path so the user's real global configuration cannot
/// leak in. Tests that need a real global file replace the override
/// afterwards and must `take()` it before returning.
fn isolate_global_config() -> MutexGuard<'static, ()> {
    let guard = crate::config::CONFIG_LOAD_LOCK.lock().unwrap();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .replace(PathBuf::from("/nonexistent-global-reviewer.toml"));
    guard
}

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
fn context_window_parses_and_prefers_agent_over_provider() {
    let text = r#"
[provider]
base_url = "https://api.example.test/v1"
context_window = "256K"

[agents.correctness]
context_window = "1M"

[agents.planner]
context_window = 0
"#;
    let file: ConfigFile = toml::from_str(text).unwrap();
    let config = Config::from_file(file);
    assert_eq!(config.provider_context_window, Some(256 * 1024));
    assert_eq!(
        config.agents["correctness"].context_window,
        Some(1024 * 1024)
    );
    assert_eq!(config.agents["planner"].context_window, Some(0));

    // Per-agent wins over the provider default; other agents fall
    // back to it.
    assert_eq!(config.context_window_for("correctness"), Some(1024 * 1024));
    assert_eq!(config.context_window_for("security"), Some(256 * 1024));
    // 0 is an explicit "off", not a missing value.
    assert_eq!(config.context_window_for("planner"), Some(0));

    // No window anywhere: the legacy path.
    let config = Config::from_file(ConfigFile::default());
    assert_eq!(config.provider_context_window, None);
    assert_eq!(config.context_window_for("correctness"), None);
}

#[test]
fn context_window_profiles_merge_with_base() {
    let text = r#"
[provider]
base_url = "https://api.example.test/v1"
context_window = "256K"

[profiles.big]
[profiles.big.provider]
context_window = "1M"
"#;
    let file: ConfigFile = toml::from_str(text).unwrap();
    let base = file.provider.clone().unwrap();
    let profile_provider = file.profiles["big"].provider.clone().unwrap();
    // Profile provider merges over the base provider, field by field.
    let overlaid = profile_provider.merged_over(&base);
    assert_eq!(overlaid.context_window, Some(1024 * 1024));
    // Inheriting: a profile that sets nothing keeps the base window.
    let empty = LlmProviderConfig::default();
    let inherited = empty.merged_over(&base);
    assert_eq!(inherited.context_window, Some(256 * 1024));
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
    // Expansion budget is auto-sized unless explicitly capped.
    assert_eq!(config.limits.max_diff_tokens, None);
}

#[test]
fn min_question_confidence_parses_and_defaults_high() {
    let text = "[limits]\nmin_question_confidence = \"medium\"\n";
    let file: ConfigFile = toml::from_str(text).unwrap();
    let config = Config::from_file(file);
    assert_eq!(config.limits.min_question_confidence, Confidence::Medium);

    // Default: only high-confidence questions survive.
    let config = Config::from_file(ConfigFile::default());
    assert_eq!(config.limits.min_question_confidence, Confidence::High);

    // Unknown values are rejected at parse time with a clear error.
    let err =
        toml::from_str::<ConfigFile>("[limits]\nmin_question_confidence = \"sure\"\n").unwrap_err();
    assert!(err.to_string().contains("unknown variant"));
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
    assert!(!config.pricing.contains_key("unknown"));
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
    assert_eq!(config.deduplicator_model.as_deref(), Some("gateway-model"));
}

#[test]
fn roles_deduplicator_overrides_synthesizer() {
    let text = r#"
[provider]
base_url = "https://api.example.test/v1"
default_model = "gateway-model"

[roles]
synthesizer = { model = "synth-model" }
deduplicator = { model = "dedup-model" }
"#;
    let file: ConfigFile = toml::from_str(text).unwrap();
    let config = Config::from_file(file);
    assert_eq!(config.synthesizer_model.as_deref(), Some("synth-model"));
    assert_eq!(config.deduplicator_model.as_deref(), Some("dedup-model"));
}

#[test]
fn roles_deduplicator_falls_back_to_synthesizer_model() {
    let text = r#"
[provider]
base_url = "https://api.example.test/v1"
default_model = "gateway-model"

[roles]
synthesizer = { model = "synth-model" }
"#;
    let file: ConfigFile = toml::from_str(text).unwrap();
    let config = Config::from_file(file);
    assert_eq!(config.deduplicator_model.as_deref(), Some("synth-model"));
}

#[test]
fn roles_deduplicator_falls_back_to_default_model() {
    let text = r#"
[provider]
base_url = "https://api.example.test/v1"
default_model = "gateway-model"
"#;
    let file: ConfigFile = toml::from_str(text).unwrap();
    let config = Config::from_file(file);
    assert_eq!(config.deduplicator_model.as_deref(), Some("gateway-model"));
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
    let _guard = isolate_global_config();
    let err = Config::load(Some(Path::new("/nonexistent/reviewer.toml")), None).unwrap_err();
    assert!(err.to_string().contains("not a readable file"));
}

#[test]
fn profiles_merge_over_base_configuration() {
    let _guard = isolate_global_config();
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
    assert!(local.json_mode);
    assert_eq!(local.api_key_env.as_deref(), Some("BASE_KEY"));
    assert_eq!(local.synthesizer_model.as_deref(), Some("base-synth"));
    assert_eq!(local.active_profile.as_deref(), Some("local"));

    let err = Config::load(Some(&path), Some("missing")).unwrap_err();
    assert!(err.to_string().contains("profile 'missing' is not defined"));
    assert!(err.to_string().contains("available: local"));
}

#[test]
fn profile_unset_provider_fields_fall_through_to_defaults() {
    let _guard = isolate_global_config();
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
    assert_eq!(
        config.base_url.as_deref(),
        Some("https://api.openai.com/v1")
    );
    assert_eq!(config.default_model.as_deref(), Some("fast-model"));
}

#[test]
fn config_file_profile_key_selects_default_profile() {
    let _guard = isolate_global_config();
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
    assert_eq!(
        config.base_url.as_deref(),
        Some("http://localhost:18083/v1")
    );
    assert_eq!(
        config.available_profiles,
        vec!["fast".to_owned(), "slow".to_owned()]
    );

    // An explicit profile wins over the file's default.
    let config = Config::load(Some(&path), Some("slow")).unwrap();
    assert_eq!(config.active_profile.as_deref(), Some("slow"));
    assert_eq!(
        config.base_url.as_deref(),
        Some("http://localhost:18084/v1")
    );

    // A file default naming no profile entry is an error.
    let text = "profile = \"missing\"\n";
    std::fs::write(&path, text).unwrap();
    let err = Config::load(Some(&path), None).unwrap_err();
    assert!(err.to_string().contains("profile 'missing' is not defined"));
}

#[test]
fn base_selection_overrides_file_default_profile() {
    let _guard = isolate_global_config();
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
    assert!(
        config
            .agents
            .values()
            .all(|agent| agent.preflight.entries_for(&ReviewMode::Local).is_empty())
    );
    assert!(config.agents.values().all(|agent| {
        agent
            .preflight
            .entries_for(&ReviewMode::PullRequest {
                base: "b".to_owned(),
                head: "h".to_owned(),
            })
            .is_empty()
    }));
}

#[test]
fn global_and_project_files_merge_field_by_field() {
    let _guard = isolate_global_config();
    let global = tempfile::tempdir().unwrap();
    let global_path = global.path().join("reviewer.toml");
    std::fs::write(
        &global_path,
        r#"
[provider]
base_url = "https://global.test/v1"
api_key_env = "GLOBAL_KEY"

[limits]
max_concurrency = 8
request_timeout_secs = 300

[agents.security]
enabled = false

[profiles.fast]
"#,
    )
    .unwrap();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .replace(global_path);

    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("reviewer.toml"),
        r#"
[provider]
api_key_env = "PROJ_KEY"

[limits]
max_concurrency = 2

[agents.security]
max_findings = 5

[profiles.slow]
"#,
    )
    .unwrap();
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(project.path()).unwrap();

    let config = Config::load(None, ProfileSelection::Base).unwrap();
    std::env::set_current_dir(previous).unwrap();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .take();

    // Field merge: overlay wins, unset fields inherit the global.
    assert_eq!(config.base_url.as_deref(), Some("https://global.test/v1"));
    assert_eq!(config.api_key_env.as_deref(), Some("PROJ_KEY"));
    assert_eq!(config.limits.max_concurrency, 2);
    assert_eq!(config.limits.request_timeout_secs, 300);
    // Keyed entries replace whole: the global `enabled = false`
    // is gone, only the project's fields survive.
    let security = &config.agents["security"];
    assert_eq!(security.enabled, None);
    assert_eq!(security.max_findings, Some(5));
    // Profile union across files.
    assert_eq!(
        config.available_profiles,
        vec!["fast".to_owned(), "slow".to_owned()]
    );
    assert_eq!(config.source.as_deref(), Some(Path::new("reviewer.toml")));
}

#[test]
fn explicit_config_overlays_global_and_ignores_project() {
    let _guard = isolate_global_config();
    let global = tempfile::tempdir().unwrap();
    let global_path = global.path().join("reviewer.toml");
    std::fs::write(
        &global_path,
        r#"
[provider]
base_url = "https://global.test/v1"
api_key_env = "GLOBAL_KEY"

[profiles.fast]
"#,
    )
    .unwrap();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .replace(global_path);

    let project = tempfile::tempdir().unwrap();
    let explicit = project.path().join("explicit.toml");
    std::fs::write(
        &explicit,
        r#"
[provider]
api_key_env = "EXPLICIT_KEY"

[profiles.explicit]
"#,
    )
    .unwrap();
    std::fs::write(
        project.path().join("reviewer.toml"),
        r#"
[provider]
api_key_env = "PROJ_KEY"
"#,
    )
    .unwrap();
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(project.path()).unwrap();

    let config = Config::load(Some(&explicit), ProfileSelection::Base).unwrap();
    std::env::set_current_dir(previous).unwrap();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .take();

    assert_eq!(config.base_url.as_deref(), Some("https://global.test/v1"));
    assert_eq!(config.api_key_env.as_deref(), Some("EXPLICIT_KEY"));
    assert_eq!(
        config.available_profiles,
        vec!["explicit".to_owned(), "fast".to_owned()]
    );
    assert_eq!(config.source.as_deref(), Some(explicit.as_path()));
}

#[test]
fn malformed_files_are_rejected_with_their_path() {
    let _guard = isolate_global_config();
    // (a) A malformed global file names the global path.
    let global = tempfile::tempdir().unwrap();
    let global_path = global.path().join("reviewer.toml");
    std::fs::write(&global_path, "[provider\n").unwrap();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .replace(global_path.clone());
    let err = Config::load(None, ProfileSelection::Base).unwrap_err();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .take();
    assert!(
        err.to_string()
            .contains("could not parse configuration file")
    );
    assert!(
        err.to_string()
            .contains(global_path.display().to_string().as_str())
    );

    // (b) A malformed project file names `reviewer.toml`.
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("reviewer.toml"), "[provider\n").unwrap();
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(project.path()).unwrap();
    let err = Config::load(None, ProfileSelection::Base).unwrap_err();
    std::env::set_current_dir(previous).unwrap();
    assert!(
        err.to_string()
            .contains("could not parse configuration file")
    );
    assert!(err.to_string().contains("reviewer.toml"));
}

#[test]
fn project_profile_key_selects_global_profile() {
    let _guard = isolate_global_config();
    let global = tempfile::tempdir().unwrap();
    let global_path = global.path().join("reviewer.toml");
    std::fs::write(
        &global_path,
        r#"
[provider]
base_url = "https://global.test/v1"

[profiles.fast]
provider = { default_model = "fast-model" }
"#,
    )
    .unwrap();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .replace(global_path);

    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("reviewer.toml"), "profile = \"fast\"\n").unwrap();
    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(project.path()).unwrap();

    let config = Config::load(None, None).unwrap();
    std::env::set_current_dir(previous).unwrap();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .take();

    assert_eq!(config.active_profile.as_deref(), Some("fast"));
    assert_eq!(config.default_model.as_deref(), Some("fast-model"));
    assert_eq!(config.base_url.as_deref(), Some("https://global.test/v1"));
}

#[test]
fn provider_section_parses_with_defaults_and_explicit_fields() {
    let text = r#"
[providers.selfhosted]
type = "forgejo"
url = "https://git.example.com"
token_env = "TABA_SELFHOSTED_KEY"
"#;
    let file: ConfigFile = toml::from_str(text).unwrap();
    let provider = &file.providers["selfhosted"];
    assert_eq!(provider.kind, Some(ProviderKind::Forgejo));
    assert_eq!(provider.url.as_deref(), Some("https://git.example.com"));
    assert_eq!(provider.token_env.as_deref(), Some("TABA_SELFHOSTED_KEY"));

    // `kind`/url/token_env may all be omitted at parse time
    // (resolution rules live in the binary).
    let bare: ConfigFile = toml::from_str("[providers.x]\n").unwrap();
    assert_eq!(bare.providers["x"].kind, None);
    assert_eq!(bare.providers["x"].url, None);
    assert_eq!(bare.providers["x"].token_env, None);

    let github: ConfigFile =
        toml::from_str("[providers.ghe]\ntype = \"github\"\nurl = \"https://ghe.test\"\n").unwrap();
    assert_eq!(github.providers["ghe"].kind, Some(ProviderKind::Github));
}

#[test]
fn providers_section_merges_keyed_whole_over_global() {
    let _guard = isolate_global_config();
    let global = tempfile::tempdir().unwrap();
    let global_path = global.path().join("reviewer.toml");
    std::fs::write(
        &global_path,
        "[providers.selfhosted]\ntype = \"forgejo\"\nurl = \"https://global.test\"\ntoken_env = \"GLOBAL_KEY\"\n\n[providers.keep]\ntype = \"github\"\ntoken_env = \"KEEP_KEY\"\n",
    )
    .unwrap();
    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .replace(global_path.clone());

    // A project file without [providers] inherits the global sections wholesale.
    let project = tempfile::tempdir().unwrap();
    let project_path = project.path().join("reviewer.toml");
    std::fs::write(&project_path, "").unwrap();
    let config = Config::load(Some(&project_path), None).unwrap();
    assert_eq!(
        config.providers["selfhosted"].url.as_deref(),
        Some("https://global.test"),
        "an empty project file keeps the global [providers]"
    );
    assert_eq!(
        config.providers["keep"].token_env.as_deref(),
        Some("KEEP_KEY")
    );

    // A project [providers.NAME] replaces the global same-key section
    // whole (not field-merged); other keys keep their global values.
    let project_path = project.path().join("reviewer.toml");
    std::fs::write(
        &project_path,
        "[providers.selfhosted]\ntype = \"forgejo\"\nurl = \"https://project.test\"\n",
    )
    .unwrap();
    let config = Config::load(Some(&project_path), None).unwrap();
    assert_eq!(
        config.providers["selfhosted"].url.as_deref(),
        Some("https://project.test")
    );
    assert_eq!(
        config.providers["selfhosted"].token_env, None,
        "the project entry replaces the global one whole (no field merge)"
    );
    assert_eq!(
        config.providers["keep"].token_env.as_deref(),
        Some("KEEP_KEY"),
        "unrelated global providers are kept"
    );

    crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
        .lock()
        .unwrap()
        .take();
}

#[test]
fn providers_reject_unknown_keys_and_unknown_type() {
    let err = toml::from_str::<ConfigFile>("[providers.x]\nextraneous = true\n").unwrap_err();
    let message = format!("{err}");
    assert!(
        message.contains("extraneous") || message.contains("unknown"),
        "unexpected error: {message}"
    );

    let err = toml::from_str::<ConfigFile>("[providers.x]\ntype = \"bogus\"\n").unwrap_err();
    let message = format!("{err}");
    assert!(
        message.contains("bogus") || message.contains("unknown"),
        "unexpected error: {message}"
    );
}
