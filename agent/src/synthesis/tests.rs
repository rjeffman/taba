    use super::*;

    fn finding(
        title: &str,
        file: &str,
        line: u32,
        severity: Severity,
        source: &str,
        evidence: &str,
    ) -> Finding {
        Finding {
            title: title.to_owned(),
            severity,
            confidence: Confidence::High,
            file: file.to_owned(),
            line,
            category: FindingCategory::CausedByPatch,
            rationale: "why".to_owned(),
            reproducer: None,
            problem: "p".to_owned(),
            impact: "i".to_owned(),
            evidence: evidence.to_owned(),
            recommendation: Some("r".to_owned()),
            sources: vec![source.to_owned()],
            patch: None,
        }
    }

    #[test]
    fn pre_merge_unions_sources_and_keeps_max_severity() {
        let findings = vec![
            finding(
                "Subtraction bug",
                "src/a.c",
                2,
                Severity::Medium,
                "correctness",
                "return left - right;",
            ),
            finding(
                "Wrong operator in add",
                "src/a.c",
                3,
                Severity::High,
                "security",
                "return left - right;",
            ),
            finding("Unrelated", "src/b.c", 9, Severity::Low, "tests", "other"),
        ];
        let merged = pre_merge(findings);
        assert_eq!(merged.len(), 2);
        let first = merged.iter().find(|f| f.file == "src/a.c").unwrap();
        assert_eq!(first.severity, Severity::High);
        assert!(first.sources.contains(&"correctness".to_owned()));
        assert!(first.sources.contains(&"security".to_owned()));
    }

    #[test]
    fn title_similarity_merges_reworded_duplicates() {
        let findings = vec![
            finding(
                "Off by one error in loop",
                "f.c",
                5,
                Severity::Low,
                "correctness",
                "i < n",
            ),
            finding(
                "Loop off by one",
                "f.c",
                6,
                Severity::Low,
                "maintainability",
                "different evidence",
            ),
        ];
        assert_eq!(pre_merge(findings).len(), 1);
    }

    #[test]
    fn distant_lines_do_not_merge() {
        let findings = vec![
            finding("A", "f.c", 1, Severity::Low, "correctness", "x"),
            finding("B", "f.c", 100, Severity::Low, "security", "x"),
        ];
        assert_eq!(pre_merge(findings).len(), 2);
    }

    #[test]
    fn synthesis_rejects_question_category() {
        let raw = RawSynthesisFinding {
            title: "t".into(),
            severity: "high".into(),
            confidence: "high".into(),
            file: "f.c".into(),
            line: serde_json::json!(1),
            category: "question".into(),
            rationale: "why".into(),
            reproducer: None,
            problem: "p".into(),
            impact: "i".into(),
            evidence: "e".into(),
            recommendation: "r".into(),
        };
        assert!(
            validate_synthesis_finding(&raw)
                .unwrap_err()
                .contains("questions must not appear")
        );
    }
