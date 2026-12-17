use super::*;

#[test]
fn empty_report_matches_contract_structure() {
    let report = Report::empty_with_scope(1, 1, 2, Path::new("/repo"));
    let md = report.render_markdown();
    for section in [
        "# Code Review",
        "## Summary",
        "## Findings",
        "No findings.",
        "## Questions Requiring Human Confirmation",
        "## Checks Not Performed",
        "## Review Metadata",
        "- Agent: `reviewer`",
        "- Model: `none`",
    ] {
        assert!(md.contains(section), "missing section: {section}");
    }
    assert!(md.contains("Inference was not performed"));
    assert!(!report.has_confirmed_findings());
}

#[test]
fn findings_render_with_contract_fields() {
    let report = Report {
        verdict: ReviewVerdict::from_report(1, 0),
        summary: "s".into(),
        findings: vec![Finding {
            title: "Off-by-one".into(),
            severity: Severity::High,
            confidence: Confidence::High,
            file: "src/auth.c".into(),
            line: 12,
            category: FindingCategory::CausedByPatch,
            rationale: "why".into(),
            reproducer: Some("repro".into()),
            problem: "p".into(),
            impact: "i".into(),
            evidence: "return 1;".into(),
            recommendation: Some("r".to_owned()),
            sources: vec!["correctness".into(), "security".into()],
            patch: Some("@@ -10,3 +10,3 @@\n context\n-return 1;\n+return 0;\n".into()),
            comment_verdict: None,
            comment_url: None,
        }],
        questions: vec![Question {
            title: "Is the flag documented?".into(),
            file: Some("README.md".into()),
            line: Some(3),
            confidence: Confidence::High,
            rationale: Some("why".into()),
            problem: "q".into(),
            comment_verdict: None,
            comment_url: None,
        }],
        checks_not_performed: vec![],
        metadata: ReviewMetadata {
            agent: "reviewer".into(),
            model: "none".into(),
            config_source: None,
        },
        usage: Vec::new(),
    };
    let md = report.render_markdown();
    assert!(md.contains("### [high] Off-by-one"));
    assert!(md.contains("- File: `src/auth.c`"));
    assert!(md.contains("- Line: 12"));
    assert!(md.contains("- Category: Caused by the patch"));
    assert!(md.contains("- Sources: correctness, security"));
    assert!(md.contains("- Patch:"));
    assert!(md.contains("```diff"));
    assert!(md.contains("@@ -10,3 +10,3 @@"));
    assert!(md.contains("-return 1;"));
    assert!(md.contains("- Is the flag documented?"));
    assert!(!md.contains("No findings."));
    assert!(report.has_confirmed_findings());
}

#[test]
fn severity_parses_case_insensitively() {
    assert_eq!(Severity::parse("HIGH"), Some(Severity::High));
    assert_eq!(Severity::parse("bogus"), None);
    assert_eq!(Confidence::parse("Low"), Some(Confidence::Low));
}

#[test]
fn json_output_matches_schema_shape() {
    let report = Report {
        verdict: ReviewVerdict::from_report(1, 0),
        summary: "s".into(),
        findings: vec![Finding {
            title: "T".into(),
            severity: Severity::High,
            confidence: Confidence::Medium,
            file: "f.c".into(),
            line: 3,
            category: FindingCategory::CausedByPatch,
            rationale: "why".into(),
            reproducer: Some("repro".into()),
            problem: "p".into(),
            impact: "i".into(),
            evidence: "e".into(),
            recommendation: Some("r".to_owned()),
            sources: vec!["correctness".into()],
            patch: None,
            comment_verdict: None,
            comment_url: None,
        }],
        questions: vec![],
        checks_not_performed: vec!["c".into()],
        metadata: ReviewMetadata {
            agent: "reviewer".into(),
            model: "m".into(),
            config_source: None,
        },
        usage: Vec::new(),
    };
    let json: serde_json::Value = serde_json::from_str(&report.render_json()).unwrap();
    for key in [
        "summary",
        "findings",
        "questions",
        "checks_not_performed",
        "metadata",
    ] {
        assert!(json.get(key).is_some(), "missing {key}");
    }
    let finding = &json["findings"][0];
    for key in [
        "title",
        "severity",
        "confidence",
        "file",
        "line",
        "category",
        "problem",
        "impact",
        "evidence",
        "recommendation",
        "sources",
    ] {
        assert!(finding.get(key).is_some(), "missing finding.{key}");
    }
    assert_eq!(finding["severity"], "high");
    assert_eq!(finding["confidence"], "medium");
    assert_eq!(finding["category"], "caused-by-patch");
    assert_eq!(json["metadata"]["agent"], "reviewer");
}

fn sample_report_with_fence_in_patch() -> Report {
    Report {
        verdict: ReviewVerdict::from_report(1, 1),
        summary: "s".into(),
        findings: vec![Finding {
            title: "Fenced patch".into(),
            severity: Severity::Medium,
            confidence: Confidence::High,
            file: "src/lib.rs".into(),
            line: 7,
            category: FindingCategory::CausedByPatch,
            rationale: "why".into(),
            reproducer: None,
            problem: "p".into(),
            impact: "i".into(),
            evidence: "e".into(),
            recommendation: None,
            sources: vec![],
            patch: Some("before\n```\npatch with a fence\n```\nafter\n".into()),
            comment_verdict: None,
            comment_url: None,
        }],
        questions: vec![Question {
            title: "Is the flag documented?".into(),
            file: Some("README.md".into()),
            line: Some(3),
            confidence: Confidence::High,
            rationale: Some("why".into()),
            problem: "q".into(),
            comment_verdict: None,
            comment_url: None,
        }],
        checks_not_performed: vec![],
        metadata: ReviewMetadata {
            agent: "reviewer".into(),
            model: "none".into(),
            config_source: None,
        },
        usage: Vec::new(),
    }
}

#[test]
fn shareable_markdown_round_trips_through_extract() {
    let report = sample_report_with_fence_in_patch();
    let shareable = report.render_shareable_markdown();
    assert!(shareable.contains(MACHINE_REPORT_MARKER));
    assert!(shareable.contains("```json"));
    let extracted = extract_report(&shareable).expect("report extracts");
    assert_eq!(extracted.findings, report.findings);
    assert_eq!(extracted.questions, report.questions);
    assert_eq!(extracted.verdict, report.verdict);
}

#[test]
fn extract_report_accepts_raw_json() {
    let report = sample_report_with_fence_in_patch();
    let extracted = extract_report(&report.render_json()).expect("raw json extracts");
    assert_eq!(extracted.findings, report.findings);
    assert_eq!(extracted.questions, report.questions);
}

#[test]
fn extract_report_rejects_plain_markdown() {
    assert!(extract_report("just markdown").is_none());
}

#[test]
fn report_renders_verdict_and_link() {
    let mut report = sample_report_with_fence_in_patch();
    report.questions = vec![Question {
        title: "Is the flag documented?".into(),
        file: Some("README.md".into()),
        line: Some(3),
        confidence: Confidence::High,
        rationale: Some("why".into()),
        problem: "q".into(),
        comment_verdict: None,
        comment_url: None,
    }];
    report.findings[0].comment_verdict = Some(CommentVerdict::Accept);
    report.findings[0].comment_url = Some("https://github.com/o/r/pull/1#discussion_r7".to_owned());
    report.questions[0].comment_verdict = Some(CommentVerdict::Reject);
    report.questions[0].comment_url =
        Some("https://github.com/o/r/pull/1#discussion_r8".to_owned());
    report.questions[0].rationale = Some("The comment is already fixed.".to_owned());

    let markdown = report.render_markdown();
    assert!(markdown.contains("- Verdict: accept\n"), "{markdown}");
    assert!(
        markdown.contains("- Link: https://github.com/o/r/pull/1#discussion_r7\n"),
        "{markdown}"
    );
    assert!(markdown.contains("  - Verdict: reject\n"), "{markdown}");
    assert!(
        markdown.contains("  - Link: https://github.com/o/r/pull/1#discussion_r8\n"),
        "{markdown}"
    );

    // extract_report round-trips the embedded JSON with the fields intact.
    let extracted = extract_report(&report.render_shareable_markdown()).expect("report extracted");
    assert_eq!(
        extracted.findings[0].comment_verdict,
        Some(CommentVerdict::Accept)
    );
    assert_eq!(
        extracted.questions[0].comment_verdict,
        Some(CommentVerdict::Reject)
    );
    assert_eq!(
        extracted.questions[0].comment_url,
        report.questions[0].comment_url
    );
}

#[test]
fn comment_verdict_parses_every_variant() {
    // `addressed` is a distinct verdict from `reject`: a comment the
    // patch already fixed was correct, so it is never a rejection.
    for (text, verdict) in [
        ("accept", CommentVerdict::Accept),
        ("reject", CommentVerdict::Reject),
        ("addressed", CommentVerdict::Addressed),
        ("undecided", CommentVerdict::Undecided),
        ("  ADDRESSED ", CommentVerdict::Addressed),
    ] {
        assert_eq!(CommentVerdict::parse(text), Some(verdict), "{text}");
        assert_eq!(verdict.to_string(), verdict.as_str());
    }
    assert_eq!(CommentVerdict::parse("fixed"), None);
    assert_eq!(
        serde_json::to_string(&CommentVerdict::Addressed).unwrap(),
        "\"addressed\""
    );
}
