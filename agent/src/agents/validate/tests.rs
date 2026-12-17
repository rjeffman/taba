use super::*;
use crate::diff::parse_unified_diff;

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).expect("fixture readable")
}

#[test]
fn extracts_fenced_and_bare_json() {
    assert_eq!(
        extract_json_object(r#"```json {"a":1} ```"#),
        Some(r#"{"a":1}"#)
    );
    assert_eq!(
        extract_json_object("Here you go:\n{\"a\": 1}\nDone."),
        Some("{\"a\": 1}")
    );
    assert_eq!(extract_json_object("no json here"), None);
    assert_eq!(
        extract_json_object("```json\n{\"a\":1}\n```\ntrailing"),
        Some("{\"a\":1}")
    );
}

#[test]
fn parse_reply_rejects_prose_only() {
    let err = parse_reply("I cannot do that.").unwrap_err();
    assert!(err.contains("no JSON object"));
}

#[test]
fn valid_finding_passes_schema() {
    let raw = RawFinding {
        title: "t".into(),
        severity: "high".into(),
        confidence: "medium".into(),
        file: "src/example.c".into(),
        line: serde_json::json!(2),
        category: "caused-by-patch".into(),
        rationale: "r".into(),
        reproducer: None,
        problem: "p".into(),
        impact: "i".into(),
        evidence: "return left - right;".into(),
        recommendation: "r".into(),
        verdict: None,
        comment_id: None,
    };
    match validate_finding(&raw) {
        Validated::Confirmed { severity, .. } => assert_eq!(severity, Severity::High),
        other => panic!("expected confirmed, got {other:?}"),
    }
}

#[test]
fn bad_enums_and_fields_are_invalid() {
    let mut raw = RawFinding {
        title: "t".into(),
        severity: "huge".into(),
        confidence: "medium".into(),
        file: "f".into(),
        line: serde_json::json!(0),
        category: "caused-by-patch".into(),
        rationale: "r".into(),
        reproducer: None,
        problem: "p".into(),
        impact: "i".into(),
        evidence: " ".into(),
        recommendation: "r".into(),
        verdict: None,
        comment_id: None,
    };
    let err = match validate_finding(&raw) {
        Validated::Invalid(err) => err,
        other => panic!("expected invalid, got {other:?}"),
    };
    assert!(err.contains("invalid severity"));
    assert!(err.contains("line"));
    assert!(err.contains("evidence is empty"));

    raw.severity = "high".into();
    raw.line = serde_json::json!(3);
    raw.evidence = "e".into();
    raw.category = "bogus".into();
    assert!(matches!(validate_finding(&raw), Validated::Invalid(_))); // category is now the only error
    raw.category = "question".into();
    assert!(matches!(validate_finding(&raw), Validated::Question { .. }));
}

#[test]
fn evidence_matches_diff_lines() {
    let files = parse_unified_diff(&fixture("valid.diff")).unwrap();
    let context = crate::context::RepoContext::default();
    assert!(evidence_found(
        "return left - right;",
        &files,
        &context,
        "src/example.c"
    ));
    assert!(evidence_found(
        "int add(int left, int right) {",
        &files,
        &context,
        "src/example.c"
    ));
    // Whitespace-insensitive.
    assert!(evidence_found(
        "return   left -   right;",
        &files,
        &context,
        "src/example.c"
    ));
    // Fabricated evidence fails.
    assert!(!evidence_found(
        "totally made up code",
        &files,
        &context,
        "src/example.c"
    ));
    // Evidence quoting the removed side still validates (it is in the diff).
    assert!(evidence_found(
        "return left + right;",
        &files,
        &context,
        "src/example.c"
    ));
}

#[test]
fn evidence_matches_expanded_context_lines() {
    use crate::context::{ContextLine, FileContext};
    let files = parse_unified_diff(&fixture("valid.diff")).unwrap();
    let mut context = crate::context::RepoContext::default();
    context.expansion.push(FileContext {
        path: "src/example.c".to_owned(),
        lines: vec![ContextLine {
            line: 5,
            text: "int multiply(int left, int right) {".to_owned(),
        }],
    });
    // In the expanded context but not in the diff.
    assert!(evidence_found(
        "int multiply(int left, int right) {",
        &files,
        &context,
        "src/example.c"
    ));
    // A cited file that only exists in the context.
    assert!(evidence_found(
        "multiply",
        &files,
        &context,
        "src/example.c"
    ));
    assert!(!evidence_found(
        "totally made up",
        &files,
        &context,
        "src/example.c"
    ));
}

#[test]
fn line_check_respects_hunk_ranges() {
    let files = parse_unified_diff(&fixture("valid.diff")).unwrap();
    assert_eq!(line_in_diff(2, &files, "src/example.c"), Some(true));
    assert_eq!(line_in_diff(99, &files, "src/example.c"), Some(false));
    assert_eq!(line_in_diff(2, &files, "not/a/file.c"), None);
}

#[test]
fn missing_text_fields_parse_and_fail_validation_not_deserialization() {
    // Regression: `problem`/`impact` used to be required wire fields, so
    // a terse comment verdict failed to deserialize and killed the agent
    // outright (no repair round could fix it).
    let reply = r#"{"agent":"comment-evaluation","findings":[{"title":"t","severity":"high","confidence":"high","file":"f","line":1,"category":"caused-by-patch","verdict":"accept","comment_id":101,"rationale":"r","evidence":"e"}]}"#;
    let parsed = parse_reply(reply).expect("missing problem/impact must still parse");
    let err = match validate_finding(&parsed.findings[0]) {
        Validated::Invalid(err) => err,
        other => panic!("expected invalid, got {other:?}"),
    };
    assert!(err.contains("problem is empty"), "{err}");
}

#[test]
fn explicit_null_fields_are_defaults_not_deserialization_failures() {
    // Regression: `#[serde(default)]` covers an absent key, not an
    // explicit `null`. A model that emits `"rationale": null` for an
    // accept verdict used to kill the agent with
    // "invalid type: null, expected a string".
    let reply = r#"{"agent":"comment-evaluation","findings":[{"title":"t","severity":"high","confidence":"high","file":"f","line":1,"category":"caused-by-patch","verdict":"accept","comment_id":101,"rationale":null,"problem":null,"impact":null,"evidence":null,"recommendation":null,"reproducer":null,"reproducer_extra":null}]}"#;
    let parsed = parse_reply(reply).expect("null string fields must parse as empty");
    let raw = &parsed.findings[0];
    assert_eq!(raw.rationale, "");
    assert_eq!(raw.problem, "");
    assert_eq!(raw.impact, "");
    assert_eq!(raw.evidence, "");
    assert_eq!(raw.recommendation, "");
    assert_eq!(raw.reproducer, None);
    assert_eq!(raw.comment_id, Some(101));
    assert_eq!(raw.verdict.as_deref(), Some("accept"));
}

#[test]
fn null_collections_and_scalars_parse_as_empty() {
    let parsed = parse_reply(r#"{"agent":null,"findings":null}"#)
        .expect("null collection fields must parse as empty");
    assert!(parsed.findings.is_empty());
    assert_eq!(parsed.agent, None);

    let parsed = parse_reply(
        r#"{"agent":null,"findings":[{"title":null,"severity":null,"confidence":null,"file":null,"category":null,"rationale":null,"problem":null,"impact":null,"evidence":null,"recommendation":null}]}"#,
    )
    .expect("every null required field must parse");
    assert_eq!(parsed.findings.len(), 1);
    assert!(matches!(
        validate_finding(&parsed.findings[0]),
        Validated::Invalid(_)
    ));
}

#[test]
fn commented_id_accepts_a_numeric_string() {
    let parsed = parse_reply(
        r#"{"agent":"comment-evaluation","findings":[{"title":"t","severity":"high","confidence":"high","file":"f","line":1,"category":"question","verdict":"reject","comment_id":"101","rationale":"r","problem":"p","impact":"i","evidence":"e"}]}"#,
    )
    .expect("quoted comment id must parse");
    assert_eq!(parsed.findings[0].comment_id, Some(101));
}
