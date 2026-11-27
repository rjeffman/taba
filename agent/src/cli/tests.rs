    use super::*;

    fn diff_text() -> String {
        let src = format!("{}/tests/fixtures/valid.diff", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(&src).expect("fixture diff")
    }

    fn run_with(review: &ReviewRun) -> i32 {
        run(review)
    }

    fn base_run() -> ReviewRun {
        ReviewRun {
            diff_text: diff_text(),
            repository: std::env::current_dir().unwrap(),
            ..ReviewRun::default()
        }
    }

    #[test]
    fn missing_output_directory_is_invalid_input() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut run = base_run();
        run.output = Some(dir.path().join("does-not-exist").join("review.md"));
        assert_eq!(run_with(&run), EXIT_INVALID_INPUT);
    }

    #[test]
    fn run_without_provider_is_config_error() {
        let _guard = crate::config::CONFIG_LOAD_LOCK.lock().unwrap();
        crate::config::GLOBAL_CONFIG_FILE_OVERRIDE
            .lock()
            .unwrap()
            .replace(std::path::PathBuf::from("/nonexistent-global-reviewer.toml"));
        let dir = tempfile::tempdir().expect("tempdir");
        let empty_config = dir.path().join("empty.toml");
        std::fs::write(&empty_config, "").unwrap();
        let out = dir.path().join("review.md");
        let mut run = base_run();
        run.config = Some(empty_config);
        run.output = Some(out.clone());
        assert_eq!(run_with(&run), EXIT_INVALID_INPUT);
        assert!(!out.exists());
    }

    #[test]
    fn unsupported_format_is_invalid_input() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty_config = dir.path().join("empty.toml");
        std::fs::write(&empty_config, "").unwrap();
        let mut run = base_run();
        run.config = Some(empty_config);
        run.format = "yaml".to_owned();
        assert_eq!(run_with(&run), EXIT_INVALID_INPUT);
    }
