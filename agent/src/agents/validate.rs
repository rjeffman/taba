//! Sub-agent output validation: JSON extraction, schema checks, and
//! evidence matching. Nothing an LLM returns is trusted until it passes
//! here.

use serde::Deserialize;

use crate::diff::FileDiff;
use crate::report::{Confidence, FindingCategory, Severity};

/// Raw sub-agent reply after JSON extraction.
#[derive(Debug, Clone, Deserialize)]
pub struct RawSubAgentResult {
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub findings: Vec<RawFinding>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawFinding {
    pub title: String,
    pub severity: String,
    pub confidence: String,
    pub file: String,
    pub line: serde_json::Value,
    pub category: String,
    /// Why flagged: reasoning from evidence to conclusion. Optional on
    /// the wire — the prompt requests it, but a provider that cannot
    /// emit it (e.g. guided decoding with a fixed schema) must not
    /// fail the review.
    #[serde(default)]
    pub rationale: String,
    /// How to reproduce/demonstrate the issue. Optional.
    #[serde(default)]
    pub reproducer: Option<String>,
    pub problem: String,
    pub impact: String,
    pub evidence: String,
    /// How to fix the issue. Optional on the wire — the prompt
    /// requests it, but a provider that cannot emit it (e.g. guided
    /// decoding with a fixed schema) must not fail the review.
    #[serde(default)]
    pub recommendation: String,
}

/// Extract the JSON object from a model reply: strips Markdown code
/// fences and any prose before/after the object.
pub fn extract_json_object(text: &str) -> Option<&str> {
    let mut body = text.trim();
    if let Some(rest) = body.strip_prefix("```") {
        // Drop the fence language line (```json) and the closing fence.
        body = rest.split_once('\n').map(|(_, r)| r).unwrap_or(rest);
        if let Some(pos) = body.rfind("```") {
            body = &body[..pos];
        }
        body = body.trim();
    }
    let start = body.find('{')?;
    let end = body.rfind('}')?;
    (end > start).then(|| &body[start..=end])
}

/// Field-level validation result for one raw finding.
#[derive(Debug, Clone, PartialEq)]
pub enum Validated {
    Confirmed {
        severity: Severity,
        confidence: Confidence,
        category: FindingCategory,
    },
    Question {
        severity: Severity,
        confidence: Confidence,
    },
    Invalid(String),
}

/// Validate one raw finding against the schema. Returns the parsed
/// enums or a human-readable error used in the repair prompt.
pub fn validate_finding(raw: &RawFinding) -> Validated {
    let mut errors: Vec<String> = Vec::new();
    let severity = Severity::parse(&raw.severity);
    let confidence = Confidence::parse(&raw.confidence);
    if severity.is_none() {
        errors.push(format!("invalid severity: {:?}", raw.severity));
    }
    if confidence.is_none() {
        errors.push(format!("invalid confidence: {:?}", raw.confidence));
    }
    if raw.title.trim().is_empty() {
        errors.push("title is empty".to_owned());
    }
    if raw.file.trim().is_empty() {
        errors.push("file is empty".to_owned());
    }
    let line = raw
        .line
        .as_u64()
        .filter(|l| *l > 0 && *l <= u32::MAX as u64);
    if line.is_none() {
        errors.push(format!("line is not a positive integer: {:?}", raw.line));
    }
    if raw.evidence.trim().is_empty() {
        errors.push("evidence is empty".to_owned());
    }
    if raw.problem.trim().is_empty() {
        errors.push("problem is empty".to_owned());
    }
    if !errors.is_empty() {
        return Validated::Invalid(errors.join("; "));
    }
    let (severity, confidence) = (severity.unwrap(), confidence.unwrap());
    match raw.category.trim().to_ascii_lowercase().as_str() {
        "caused-by-patch" => Validated::Confirmed {
            severity,
            confidence,
            category: FindingCategory::CausedByPatch,
        },
        "exposed-by-patch" => Validated::Confirmed {
            severity,
            confidence,
            category: FindingCategory::ExposedByPatch,
        },
        "question" => Validated::Question {
            severity,
            confidence,
        },
        other => Validated::Invalid(format!("invalid category: {other:?}")),
    }
}

/// Validate that the reply parses as a sub-agent result at all.
pub fn parse_reply(text: &str) -> Result<RawSubAgentResult, String> {
    let json = extract_json_object(text).ok_or_else(|| {
        "reply contains no JSON object (return only the JSON object, no prose)".to_owned()
    })?;
    serde_json::from_str::<RawSubAgentResult>(json)
        .map_err(|e| format!("reply is not valid JSON for the schema: {e}"))
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Evidence check: the (whitespace-normalized) evidence must appear in
/// the diff's hunk lines — changed or context — for the cited file (or
/// anywhere in the diff), or in the expanded repository context.
pub fn evidence_found(
    evidence: &str,
    files: &[FileDiff],
    context: &crate::context::RepoContext,
    cited_file: &str,
) -> bool {
    let needle = normalize(evidence);
    if needle.is_empty() {
        return false;
    }
    let matches_file = |path: &str| path == cited_file || path.ends_with(&format!("/{cited_file}"));
    let in_file = |file: &FileDiff| {
        file.hunks
            .iter()
            .flat_map(|h| &h.lines)
            .any(|l| normalize(&l.text).contains(&needle))
    };
    let in_context = |line: &crate::context::ContextLine| normalize(&line.text).contains(&needle);
    // Prefer the cited file; fall back to any file so a slightly wrong
    // path still validates against the code it quotes.
    files.iter().filter(|f| matches_file(&f.path)).any(in_file)
        || files.iter().any(in_file)
        || context.lines_for(cited_file).any(in_context)
        || context
            .expansion
            .iter()
            .any(|f| f.lines.iter().any(in_context))
}

/// Line check: the cited new-file line must fall inside a hunk of the
/// cited file. `None` when the file itself is not in the diff.
pub fn line_in_diff(line: u32, files: &[FileDiff], cited_file: &str) -> Option<bool> {
    let matches_file = |path: &str| path == cited_file || path.ends_with(&format!("/{cited_file}"));
    let file = files.iter().find(|f| matches_file(&f.path))?;
    Some(
        file.hunks
            .iter()
            .any(|h| line >= h.new_start && line < h.new_start + h.new_count.max(1)),
    )
}

#[cfg(test)]
mod tests {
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
}
