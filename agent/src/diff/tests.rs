    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/{}", env!("CARGO_MANIFEST_DIR"), name);
        std::fs::read_to_string(path).expect("fixture readable")
    }

    #[test]
    fn parses_valid_fixture() {
        let files = parse_unified_diff(&fixture("valid.diff")).unwrap();
        assert_eq!(files.len(), 1);
        let f = &files[0];
        assert_eq!(f.path, "src/example.c");
        assert_eq!(f.old_path.as_deref(), Some("src/example.c"));
        assert!(!f.is_new && !f.is_deleted && !f.is_binary);
        assert_eq!(f.hunks.len(), 1);
        let h = &f.hunks[0];
        assert_eq!(
            (h.old_start, h.old_count, h.new_start, h.new_count),
            (1, 3, 1, 3)
        );
        assert_eq!(h.changed_new_lines(), vec![2]);
        assert_eq!(f.changed_line_count(), 2);
        let added = h
            .lines
            .iter()
            .find(|l| l.kind == DiffLineKind::Added)
            .unwrap();
        assert_eq!(added.new_number, Some(2));
        assert_eq!(added.text, "    return left - right;");
    }

    #[test]
    fn parses_regression_fixture() {
        let files = parse_unified_diff(&fixture("regression.diff")).unwrap();
        assert_eq!(files.len(), 1);
        let h = &files[0].hunks[0];
        assert_eq!((h.old_start, h.new_start), (10, 10));
        assert_eq!(h.changed_new_lines(), vec![13]);
    }

    #[test]
    fn rejects_empty_fixture() {
        let err = parse_unified_diff(&fixture("empty.diff")).unwrap_err();
        assert!(err.message.contains("no file headers"));
    }

    #[test]
    fn rejects_malformed_fixture() {
        assert!(parse_unified_diff(&fixture("malformed.diff")).is_err());
    }

    #[test]
    fn structure_check_matches_fixture_validity() {
        assert!(has_diff_structure(&fixture("valid.diff")));
        assert!(has_diff_structure(&fixture("regression.diff")));
        assert!(!has_diff_structure(&fixture("empty.diff")));
        assert!(!has_diff_structure(&fixture("malformed.diff")));
    }

    #[test]
    fn parses_new_and_deleted_files() {
        let diff = "\
diff --git a/added.txt b/added.txt
new file mode 100644
--- /dev/null
+++ b/added.txt
@@ -0,0 +1,2 @@
+one
+two
diff --git a/gone.txt b/gone.txt
--- a/gone.txt
+++ /dev/null
@@ -1,1 +0,0 @@
-goodbye
";
        let files = parse_unified_diff(diff).unwrap();
        assert_eq!(files.len(), 2);
        assert!(files[0].is_new);
        assert_eq!(files[0].hunks[0].changed_new_lines(), vec![1, 2]);
        assert!(files[1].is_deleted);
        assert_eq!(files[1].hunks[0].lines[0].old_number, Some(1));
    }

    #[test]
    fn rejects_truncated_hunk() {
        let diff = "\
--- a/f.txt
+++ b/f.txt
@@ -1,3 +1,3 @@
 context
-only
";
        let err = parse_unified_diff(diff).unwrap_err();
        assert!(
            err.message.contains("truncated hunk"),
            "got: {}",
            err.message
        );
    }

    #[test]
    fn no_newline_marker_is_ignored() {
        let diff = "\
--- a/f.txt
+++ b/f.txt
@@ -1,1 +1,1 @@
-old
\\ No newline at end of file
+new
";
        let files = parse_unified_diff(diff).unwrap();
        assert_eq!(files[0].hunks[0].lines.len(), 2);
    }
