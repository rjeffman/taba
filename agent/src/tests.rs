    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/{}", env!("CARGO_MANIFEST_DIR"), name);
        std::fs::read_to_string(path).expect("fixture readable")
    }

    fn request() -> ReviewRequest {
        ReviewRequest {
            diff_text: fixture("valid.diff"),
            repository: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            config: Config::default(),
            agents: None,
            mode: ReviewMode::Local,
            extra_prompt: String::new(),
        }
    }

    #[test]
    fn run_review_rejects_malformed_diff() {
        let mut request = request();
        request.diff_text = fixture("malformed.diff");
        assert!(run_review(&request, None).is_err());
    }

    #[test]
    fn provider_resolution_requires_base_url_and_model() {
        let err = resolve_provider(&Config::default()).unwrap_err();
        assert!(err.to_string().contains("base URL"));

        let mut config = Config::default();
        config.base_url = Some("http://localhost:1/v1".into());
        // No model configured: the provider's default model is used.
        let (llm, key) = resolve_provider(&config).unwrap();
        assert_eq!(llm.model, None);
        assert!(key.is_none());
        assert_eq!(llm.retry_base_delay, Duration::from_millis(500));

        config.specialist_model = Some("m".into());
        let (llm, _) = resolve_provider(&config).unwrap();
        assert_eq!(llm.model.as_deref(), Some("m"));
    }

    #[test]
    fn provider_resolution_applies_output_cap_with_zero_unlimited() {
        let mut config = Config {
            base_url: Some("http://localhost:1/v1".into()),
            ..Config::default()
        };
        // Default: 16,384 from LimitsConfig::default.
        let (llm, _) = resolve_provider(&config).unwrap();
        assert_eq!(llm.max_output_tokens, Some(16_384));

        // Explicit override passes through.
        config.limits.max_output_tokens = Some(1234);
        let (llm, _) = resolve_provider(&config).unwrap();
        assert_eq!(llm.max_output_tokens, Some(1234));

        // 0 disables the cap.
        config.limits.max_output_tokens = Some(0);
        let (llm, _) = resolve_provider(&config).unwrap();
        assert_eq!(llm.max_output_tokens, None);
    }

    #[test]
    fn specialist_config_applies_per_agent_overrides() {
        let mut config = Config {
            base_url: Some("http://localhost:1/v1".into()),
            ..Config::default()
        };
        config.reasoning_effort = Some("medium".into()); // global default
        config.limits.max_output_tokens = Some(1234);
        config.agents.insert(
            "correctness".to_owned(),
            config::AgentConfig {
                model: Some("agent-model".into()),
                max_output_tokens: Some(999),
                reasoning_effort: Some("high".into()),
                ..Default::default()
            },
        );
        config.agents.insert(
            "performance".to_owned(),
            config::AgentConfig {
                max_output_tokens: Some(0), // disables the cap
                ..Default::default()
            },
        );

        let (base, _) = resolve_provider(&config).unwrap();
        let correctness = specialist_config(&config, &base, "correctness");
        assert_eq!(correctness.model.as_deref(), Some("agent-model"));
        assert_eq!(correctness.max_output_tokens, Some(999));
        assert_eq!(correctness.reasoning_effort.as_deref(), Some("high"));

        let performance = specialist_config(&config, &base, "performance");
        assert_eq!(performance.max_output_tokens, None);
        // No per-agent effort: the global default applies.
        assert_eq!(performance.reasoning_effort.as_deref(), Some("medium"));

        let security = specialist_config(&config, &base, "security");
        assert_eq!(security.max_output_tokens, Some(1234));
        assert_eq!(security.reasoning_effort.as_deref(), Some("medium"));
    }

    #[test]
    fn provider_resolution_enforces_api_key_env() {
        let mut config = Config::default();
        config.base_url = Some("http://localhost:1/v1".into());
        config.specialist_model = Some("m".into());
        config.api_key_env = Some("REVIEWER_TEST_MISSING_KEY_VAR".into());
        let err = resolve_provider(&config).unwrap_err();
        assert!(err.to_string().contains("REVIEWER_TEST_MISSING_KEY_VAR"));
    }

    #[test]
    fn provider_resolution_reports_keyring_failures() {
        let mut config = Config::default();
        config.base_url = Some("http://localhost:1/v1".into());
        config.specialist_model = Some("m".into());
        config.api_key_keyring = Some("reviewer-test-missing-service".into());
        let err = resolve_provider(&config).unwrap_err();
        assert!(err.to_string().contains("keyring"));

        // An empty service name cannot be opened at all.
        config.api_key_keyring = Some(String::new());
        let err = resolve_provider(&config).unwrap_err();
        assert!(err.to_string().contains("keyring"));
    }

    #[test]
    fn provider_resolution_prefers_env_over_keyring() {
        let mut config = Config::default();
        config.base_url = Some("http://localhost:1/v1".into());
        config.specialist_model = Some("m".into());
        config.api_key_env = Some("PATH".into()); // always set and non-empty
        config.api_key_keyring = Some("reviewer-test-missing-service".into());
        let (_, key) = resolve_provider(&config).unwrap();
        assert!(key.is_some());
    }

    #[test]
    fn registry_has_six_angles() {
        let ids: Vec<&str> = registry().iter().map(|d| d.id).collect();
        assert_eq!(
            ids,
            vec![
                "correctness",
                "security",
                "tests",
                "api-compat",
                "performance",
                "maintainability"
            ]
        );
    }

    #[test]
    fn missing_synthesizer_client_is_rejected() {
        let transport = crate::tests_support::scripted_transport(vec![]);
        let mut clients = BTreeMap::new();
        clients.insert(
            "correctness".to_owned(),
            LlmClient::with_transport(LlmConfig::new("http://x", "m"), Box::new(transport)),
        );
        let err = run_review_with_clients(&request(), clients, None).unwrap_err();
        assert!(err.to_string().contains("no synthesizer client"));
    }
