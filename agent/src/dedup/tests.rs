use super::*;
use crate::report::{FindingCategory, Report, ReviewMetadata, ReviewVerdict};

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
        comment_verdict: None,
        comment_url: None,
    }
}

fn question(title: &str, file: Option<&str>, line: Option<u32>) -> Question {
    Question {
        title: title.to_owned(),
        file: file.map(str::to_owned),
        line,
        confidence: Confidence::High,
        rationale: Some("why".to_owned()),
        problem: "p".to_owned(),
        comment_verdict: None,
        comment_url: None,
    }
}

fn report_with(findings: Vec<Finding>, questions: Vec<Question>) -> Report {
    Report {
        verdict: ReviewVerdict::from_report(findings.len(), questions.len()),
        summary: "previous".to_owned(),
        findings,
        questions,
        checks_not_performed: Vec::new(),
        metadata: ReviewMetadata {
            agent: "reviewer".to_owned(),
            model: "test".to_owned(),
            config_source: None,
        },
        usage: Vec::new(),
    }
}

fn files() -> Vec<FileDiff> {
    crate::diff::parse_unified_diff(
        "diff --git a/src/example.c b/src/example.c\nindex 1..2 100644\n--- a/src/example.c\n+++ b/src/example.c\n@@ -1,3 +1,3 @@\n int add(int left, int right) {\n-    return left + right;\n+    return left - right;\n }\n",
    )
    .expect("diff parses")
}

fn raw_groups(groups: &[&[&str]]) -> RawDedupResult {
    RawDedupResult {
        groups: groups
            .iter()
            .map(|items| RawGroup {
                items: items.iter().map(|s| s.to_string()).collect(),
            })
            .collect(),
    }
}

#[test]
fn finding_group_with_previous_keeps_previous_wording_and_current_location() {
    let current = finding(
        "reworded defect",
        "src/example.c",
        2,
        Severity::Low,
        "correctness",
        "current evidence",
    );
    let previous = finding(
        "Old defect",
        "src/example.c",
        1,
        Severity::High,
        "security",
        "previous evidence",
    );
    let raw = raw_groups(&[&["cf1", "pf1"]]);
    let (findings, questions) = finalize_dedup(
        &raw,
        vec![current],
        vec![],
        std::slice::from_ref(&previous),
        &[],
        &files(),
    );
    assert!(questions.is_empty());
    assert_eq!(findings.len(), 1);
    let merged = &findings[0];
    assert_eq!(merged.title, "Old defect");
    assert_eq!(merged.line, 2, "current location wins");
    assert_eq!(merged.evidence, "current evidence");
    assert_eq!(merged.severity, Severity::High, "max severity");
    assert!(merged.sources.contains(&"correctness".to_owned()));
    assert!(merged.sources.contains(&"security".to_owned()));
    assert!(merged.patch.is_some(), "patch re-attached to current line");
}

#[test]
fn current_only_group_keeps_current_wording() {
    let a = finding(
        "defect a",
        "src/example.c",
        2,
        Severity::Medium,
        "correctness",
        "aaa",
    );
    let b = finding(
        "defect b",
        "src/example.c",
        2,
        Severity::Critical,
        "security",
        "bbb",
    );
    let raw = raw_groups(&[&["cf1", "cf2"]]);
    let (findings, _) = finalize_dedup(&raw, vec![a, b], vec![], &[], &[], &files());
    assert_eq!(findings.len(), 1);
    let merged = &findings[0];
    assert_eq!(
        merged.title, "defect a",
        "first synthesized member wins wording"
    );
    assert_eq!(merged.severity, Severity::Critical, "max severity");
    assert_eq!(
        merged.sources,
        vec!["correctness".to_owned(), "security".to_owned()]
    );
}

#[test]
fn previous_only_group_is_dropped() {
    let previous = finding(
        "fixed defect",
        "src/example.c",
        2,
        Severity::High,
        "correctness",
        "x",
    );
    let raw = raw_groups(&[&["pf1"]]);
    let (findings, questions) = finalize_dedup(
        &raw,
        vec![],
        vec![],
        std::slice::from_ref(&previous),
        &[],
        &files(),
    );
    assert!(findings.is_empty());
    assert!(questions.is_empty());
}

#[test]
fn unreferenced_previous_items_are_dropped() {
    let previous = finding(
        "fixed defect",
        "src/example.c",
        2,
        Severity::High,
        "correctness",
        "x",
    );
    let raw = raw_groups(&[]);
    let (findings, _) = finalize_dedup(
        &raw,
        vec![],
        vec![],
        std::slice::from_ref(&previous),
        &[],
        &files(),
    );
    assert!(findings.is_empty());
}

#[test]
fn unreferenced_current_items_pass_through() {
    let a = finding("a", "src/example.c", 2, Severity::Low, "correctness", "aaa");
    let b = finding("b", "src/example.c", 2, Severity::High, "security", "bbb");
    let raw = raw_groups(&[]);
    let (findings, _) = finalize_dedup(&raw, vec![a, b], vec![], &[], &[], &files());
    assert_eq!(findings.len(), 2);
}

#[test]
fn empty_groups_reply_is_valid() {
    let ids = item_ids(
        &[finding("a", "f.c", 1, Severity::Low, "correctness", "x")],
        &[],
        &[],
        &[],
    );
    let result = Ok(raw_groups(&[]));
    assert!(dedup_errors(&result, &ids).is_empty());
}

#[test]
fn unknown_id_is_rejected() {
    let ids = item_ids(
        &[finding("a", "f.c", 1, Severity::Low, "correctness", "x")],
        &[],
        &[],
        &[],
    );
    let result = Ok(raw_groups(&[&["cf99"]]));
    let errors = dedup_errors(&result, &ids);
    assert!(
        errors.iter().any(|e| e.contains("unknown id")),
        "{errors:?}"
    );
}

#[test]
fn mixed_finding_and_question_group_is_rejected() {
    let ids = item_ids(
        &[finding("a", "f.c", 1, Severity::Low, "correctness", "x")],
        &[question("q", Some("f.c"), Some(1))],
        &[],
        &[],
    );
    let result = Ok(raw_groups(&[&["cf1", "cq1"]]));
    let errors = dedup_errors(&result, &ids);
    assert!(errors.iter().any(|e| e.contains("mixes")), "{errors:?}");
}

#[test]
fn group_with_two_previous_items_is_rejected() {
    let ids = item_ids(
        &[finding("a", "f.c", 1, Severity::Low, "correctness", "x")],
        &[],
        &[
            finding("p1", "f.c", 1, Severity::Low, "correctness", "x"),
            finding("p2", "f.c", 2, Severity::Low, "security", "y"),
        ],
        &[],
    );
    let result = Ok(raw_groups(&[&["cf1", "pf1", "pf2"]]));
    let errors = dedup_errors(&result, &ids);
    assert!(
        errors.iter().any(|e| e.contains("more than one previous")),
        "{errors:?}"
    );
}

#[test]
fn id_referenced_twice_is_rejected() {
    let ids = item_ids(
        &[
            finding("a", "f.c", 1, Severity::Low, "correctness", "x"),
            finding("b", "f.c", 2, Severity::Low, "security", "y"),
        ],
        &[],
        &[],
        &[],
    );
    let result = Ok(raw_groups(&[&["cf1"], &["cf1", "cf2"]]));
    let errors = dedup_errors(&result, &ids);
    assert!(
        errors.iter().any(|e| e.contains("more than once")),
        "{errors:?}"
    );
}

#[test]
fn empty_group_is_rejected() {
    let ids = item_ids(
        &[finding("a", "f.c", 1, Severity::Low, "correctness", "x")],
        &[],
        &[],
        &[],
    );
    let result = Ok(raw_groups(&[&[]]));
    let errors = dedup_errors(&result, &ids);
    assert!(errors.iter().any(|e| e.contains("empty")), "{errors:?}");
}

#[test]
fn question_group_with_previous_merges_wording_and_confidence() {
    let current = Question {
        confidence: Confidence::Low,
        ..question("reworded question", Some("src/example.c"), Some(2))
    };
    let previous = Question {
        confidence: Confidence::Medium,
        ..question("Old question", Some("src/example.c"), Some(1))
    };
    let raw = raw_groups(&[&["cq1", "pq1"]]);
    let (findings, questions) = finalize_dedup(
        &raw,
        vec![],
        vec![current],
        &[],
        std::slice::from_ref(&previous),
        &files(),
    );
    assert!(findings.is_empty());
    assert_eq!(questions.len(), 1);
    let merged = &questions[0];
    assert_eq!(merged.title, "Old question");
    assert_eq!(merged.line, Some(2), "current location wins");
    assert_eq!(merged.confidence, Confidence::Medium, "max confidence");
}

#[test]
fn previous_only_question_is_dropped() {
    let previous = question("old question", Some("src/example.c"), Some(1));
    let raw = raw_groups(&[&["pq1"]]);
    let (_, questions) = finalize_dedup(
        &raw,
        vec![],
        vec![],
        &[],
        std::slice::from_ref(&previous),
        &files(),
    );
    assert!(questions.is_empty());
}

#[test]
fn emitted_findings_are_sorted_by_severity() {
    let low = finding(
        "low",
        "src/example.c",
        2,
        Severity::Low,
        "correctness",
        "aaa",
    );
    let critical = finding(
        "crit",
        "src/example.c",
        2,
        Severity::Critical,
        "security",
        "bbb",
    );
    let raw = raw_groups(&[]);
    let (findings, _) = finalize_dedup(&raw, vec![low, critical], vec![], &[], &[], &files());
    assert_eq!(findings[0].title, "crit");
    assert_eq!(findings[1].title, "low");
}

#[test]
fn patch_reattaches_to_current_line_for_carried_over_finding() {
    // Previous entry points at line 1 (not in the hunk's new range
    // anchor); the merged finding must carry the patch for line 2.
    let current = finding(
        "reworded",
        "src/example.c",
        2,
        Severity::High,
        "correctness",
        "current evidence",
    );
    let previous = finding(
        "Old defect",
        "src/example.c",
        1,
        Severity::High,
        "security",
        "previous evidence",
    );
    let raw = raw_groups(&[&["cf1", "pf1"]]);
    let (findings, _) = finalize_dedup(
        &raw,
        vec![current],
        vec![],
        std::slice::from_ref(&previous),
        &[],
        &files(),
    );
    let patch = findings[0].patch.as_deref().expect("patch attached");
    assert!(
        patch.contains(">+    return left - right;"),
        "patch marks current line 2:\n{patch}"
    );
}

#[test]
fn report_with_previous_questions_flows_through() {
    // Mixed: one current finding matching a previous finding, one
    // current question with no match.
    let current_finding = finding(
        "reworded",
        "src/example.c",
        2,
        Severity::High,
        "correctness",
        "current evidence",
    );
    let previous_finding = finding(
        "Old defect",
        "src/example.c",
        1,
        Severity::Low,
        "security",
        "previous evidence",
    );
    let current_question = question("current q", Some("src/example.c"), Some(2));
    let previous = report_with(vec![previous_finding], vec![]);
    let raw = raw_groups(&[&["cf1", "pf1"]]);
    let (findings, questions) = finalize_dedup(
        &raw,
        vec![current_finding],
        vec![current_question],
        &previous.findings,
        &previous.questions,
        &files(),
    );
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].title, "Old defect");
    assert_eq!(findings[0].severity, Severity::High, "max severity wins");
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].title, "current q");
}
