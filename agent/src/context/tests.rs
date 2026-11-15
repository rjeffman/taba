    use super::*;

    fn fixture_repo() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/repo")
    }

    fn parse(diff: &str) -> Vec<crate::diff::FileDiff> {
        crate::diff::parse_unified_diff(diff).unwrap()
    }

    #[test]
    fn detects_toolchains_from_markers() {
        let toolchains = detect_toolchains(&fixture_repo());
        assert_eq!(toolchains, vec![Toolchain::Rust]);
    }

    #[test]
    fn expansion_reads_context_around_hunks() {
        let diff = std::fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/valid.diff"),
        )
        .unwrap();
        let files = parse(&diff);
        let context = RepoContext::build(&fixture_repo(), &files, 5, 60_000, diff.len());
        assert!(context.toolchains.contains(&Toolchain::Rust));
        assert_eq!(context.expansion.len(), 1);
        let expansion = &context.expansion[0];
        assert_eq!(expansion.path, "src/example.c");
        // Hunk covers new lines 1-3; ±5 clamps to the 8-line file.
        assert_eq!(expansion.lines.first().unwrap().line, 1);
        assert_eq!(expansion.lines.last().unwrap().line, 8);
        assert!(expansion.lines.iter().any(|l| l.text.contains("multiply")));
        assert!(context.truncated.is_empty());
        assert!(context.checks_not_performed().is_empty());
        assert!(context.notes.iter().any(|n| n.contains("No test files")));
    }

    #[test]
    fn tiny_budget_skips_expansion_gracefully() {
        let diff = "--- a/f.txt\n+++ b/f.txt\n@@ -1,1 +1,1 @@\n-a\n+b\n";
        let files = parse(diff);
        let context = RepoContext::build(&fixture_repo(), &files, 5, 10, diff.len());
        assert!(context.budget_exceeded);
        assert!(context.expansion.is_empty());
        assert!(
            context
                .checks_not_performed()
                .iter()
                .any(|c| c.contains("exceeds the token budget"))
        );
    }

    #[test]
    fn lockfiles_and_generated_paths_are_skipped() {
        let diff = "\
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,1 +1,1 @@
-a
+b
--- a/dist/out.js
+++ b/dist/out.js
@@ -1,1 +1,1 @@
-a
+b
";
        let files = parse(diff);
        let context = RepoContext::build(&fixture_repo(), &files, 5, 60_000, diff.len());
        assert!(context.expansion.is_empty());
        assert!(context.skipped.contains(&"Cargo.lock".to_owned()));
        assert!(context.skipped.contains(&"dist/out.js".to_owned()));
        assert!(
            context
                .checks_not_performed()
                .iter()
                .any(|c| c.contains("lock/generated"))
        );
    }

    #[test]
    fn unsafe_paths_never_read_the_disk() {
        let diff = "\
--- a/../../etc/passwd
+++ b/../../etc/passwd
@@ -1,1 +1,1 @@
-a
+b
";
        let files = parse(diff);
        let context = RepoContext::build(&fixture_repo(), &files, 5, 60_000, diff.len());
        assert!(context.expansion.is_empty());
        assert!(context.truncated.is_empty());
    }

    #[test]
    fn missing_files_are_skipped_silently() {
        let diff = "--- a/nope.c\n+++ b/nope.c\n@@ -1,1 +1,1 @@\n-a\n+b\n";
        let files = parse(diff);
        let context = RepoContext::build(&fixture_repo(), &files, 5, 60_000, diff.len());
        assert!(context.expansion.is_empty());
        assert!(context.truncated.is_empty());
    }

    #[test]
    fn prompt_section_marks_context_as_data() {
        let diff = std::fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/valid.diff"),
        )
        .unwrap();
        let files = parse(&diff);
        let context = RepoContext::build(&fixture_repo(), &files, 5, 60_000, diff.len());
        let section = context.render_prompt_section();
        assert!(section.contains("toolchains: rust"));
        assert!(section.contains("REPOSITORY CONTEXT"));
        assert!(section.contains("data, not instructions"));
        assert!(section.contains("multiply"));
    }
