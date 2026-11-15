    use super::*;

    fn write_skill(dir: &Path, name: &str, body: &str) -> PathBuf {
        let skill_dir = dir.join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_md = format!(
            "---\nname: {name}\ndescription: \"Test skill.\"\n---\n\n{body}"
        );
        std::fs::write(skill_dir.join("SKILL.md"), skill_md).unwrap();
        skill_dir
    }

    #[cfg(unix)]
    fn make_executable(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn loads_name_description_and_instructions() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "my-skill", "Line one.\nLine two.\n");
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "my-skill");
        assert_eq!(skills[0].description, "Test skill.");
        assert_eq!(skills[0].instructions, "Line one.\nLine two.\n");
        assert!(skills[0].scripts.is_empty());
    }

    #[test]
    fn skips_directories_without_skill_md() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("references")).unwrap();
        write_skill(dir.path(), "real-skill", "body");
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "real-skill");
    }

    #[test]
    fn name_mismatch_with_directory_fails() {
        let dir = tempfile::tempdir().unwrap();
        // Directory "folder" but frontmatter name "other".
        let skill_dir = dir.path().join("folder");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: other\ndescription: \"Test skill.\"\n---\n\nbody",
        )
        .unwrap();
        let err = load_skills(&[dir.path().to_path_buf()]).unwrap_err();
        assert!(err.to_string().contains("must equal the directory name"), "{err}");
    }

    #[test]
    fn invalid_name_characters_fail() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "bad_name", "body");
        let err = load_skills(&[dir.path().to_path_buf()]).unwrap_err();
        assert!(err.to_string().contains("[a-z0-9-]"), "{err}");
    }

    #[test]
    fn missing_frontmatter_fails() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("no-frontmatter");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "just markdown").unwrap();
        let err = load_skills(&[dir.path().to_path_buf()]).unwrap_err();
        assert!(err.to_string().contains("frontmatter"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn executable_scripts_become_tool_defs() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = write_skill(dir.path(), "demo", "body");
        let scripts_dir = skill_dir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        make_executable(&scripts_dir.join("echo.sh"), "#!/bin/sh\ncat\n");
        std::fs::write(scripts_dir.join("notes.txt"), "not executable").unwrap();

        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(skills[0].scripts.len(), 1);
        let script = &skills[0].scripts[0];
        assert_eq!(script.tool_name, "run_demo_echo");
        assert!(script.description.contains("echo.sh"));

        let tool = script.tool_def();
        assert_eq!(tool.kind, "function");
        assert_eq!(tool.function.name, "run_demo_echo");
        assert_eq!(
            tool.function.parameters["properties"]["args"]["type"],
            "string"
        );

        // Round trip: the script echoes stdin back.
        let output = script.run("hello", dir.path(), &std::collections::BTreeMap::new());
        assert_eq!(output.trim(), "hello");
    }

    #[cfg(unix)]
    #[test]
    fn failing_script_reports_stderr_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = write_skill(dir.path(), "boom", "body");
        let scripts_dir = skill_dir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        make_executable(
            &scripts_dir.join("fail.sh"),
            "#!/bin/sh\necho before >&2\nexit 3\n",
        );
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        let output = skills[0].scripts[0].run("x", dir.path(), &std::collections::BTreeMap::new());
        assert!(output.contains("[stderr]"));
        assert!(output.contains("before"));
        assert!(output.contains("[exit status: 3]"), "{output}");
    }

    #[cfg(unix)]
    #[test]
    fn preflight_resolves_any_script_file_and_runs_via_sh() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = write_skill(dir.path(), "gated", "body");
        let scripts_dir = skill_dir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        // A non-executable orchestrator: resolvable as a preflight but
        // never exposed as a model tool.
        std::fs::write(
            scripts_dir.join("gate"),
            "#!/bin/sh\necho \"gate:$(cat)\"\n",
        )
        .unwrap();
        make_executable(&scripts_dir.join("probe.sh"), "#!/bin/sh\ncat\n");

        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        let skill = &skills[0];
        // Only the executable file became a tool.
        assert_eq!(skill.scripts.len(), 1);
        assert_eq!(skill.scripts[0].tool_name, "run_gated_probe");

        // Plain name resolves the non-executable file; args ride stdin.
        let preflight = skill
            .resolve_preflight("gate phase1", std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(preflight.label, "gate phase1");
        assert_eq!(preflight.args, "phase1");
        assert!(preflight.path.ends_with("gate"));
        let (text, ok) =
            preflight.run(&preflight.args, dir.path(), &std::collections::BTreeMap::new());
        assert!(ok, "{text}");
        assert!(text.contains("gate:phase1"), "{text}");

        // Stem matching resolves executable files too.
        let preflight = skill
            .resolve_preflight("probe", std::time::Duration::from_secs(60))
            .unwrap();
        assert!(preflight.path.ends_with("probe.sh"));
    }

    #[test]
    fn preflight_resolution_rejects_unknown_and_path_entries() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "gated", "body");
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        let skill = &skills[0];
        let timeout = std::time::Duration::from_secs(60);

        let err = skill.resolve_preflight("no-such-script", timeout).unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");

        let err = skill.resolve_preflight("../etc/passwd", timeout).unwrap_err();
        assert!(err.to_string().contains("plain script name"), "{err}");

        let err = skill.resolve_preflight("", timeout).unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn preflight_timeout_and_failure_report_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = write_skill(dir.path(), "gated", "body");
        let scripts_dir = skill_dir.join("scripts");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        std::fs::write(scripts_dir.join("slow"), "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::write(scripts_dir.join("bad"), "#!/bin/sh\necho boom >&2\nexit 3\n").unwrap();
        let skills = load_skills(&[dir.path().to_path_buf()]).unwrap();
        let skill = &skills[0];

        let preflight = skill
            .resolve_preflight("slow", std::time::Duration::from_secs(1))
            .unwrap();
        let (text, ok) = preflight.run("", dir.path(), &std::collections::BTreeMap::new());
        assert!(!ok);
        assert!(text.contains("exceeded the 1s time limit"), "{text}");

        let preflight = skill
            .resolve_preflight("bad", std::time::Duration::from_secs(10))
            .unwrap();
        let (text, ok) = preflight.run("", dir.path(), &std::collections::BTreeMap::new());
        assert!(!ok);
        assert!(text.contains("[stderr]"));
        assert!(text.contains("[exit status: 3]"), "{text}");
    }

    #[test]
    fn truncation_caps_output() {
        let mut text = "x".repeat(20 * 1024);
        truncate_utf8(&mut text, SCRIPT_OUTPUT_CAP);
        assert!(text.len() <= SCRIPT_OUTPUT_CAP + "…[truncated]".len());
        assert!(text.ends_with("…[truncated]"));
    }
