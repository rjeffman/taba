//! Sub-agent output validation: JSON extraction, schema checks, and
//! evidence matching. Nothing an LLM returns is trusted until it passes
//! here.

use serde::{Deserialize, Deserializer};

use crate::diff::FileDiff;
use crate::report::{Confidence, FindingCategory, Severity};

/// Treat an explicit `null` as the type's default. Models emit
/// `"field": null` to mean "nothing to say", which `#[serde(default)]`
/// does not cover — it only handles an *absent* key — so a plain
/// `String` or `Vec` field would fail to deserialize and kill the agent
/// before the repair round could help.
pub fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Raw sub-agent reply after JSON extraction.
#[derive(Debug, Clone, Deserialize)]
pub struct RawSubAgentResult {
    #[serde(default, deserialize_with = "null_as_default")]
    pub agent: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub findings: Vec<RawFinding>,
}

/// One raw finding. Every field defaults when absent so a missing key
/// is a *validation* error the repair round can fix, not a deserialize
/// failure that kills the agent outright.
#[derive(Debug, Clone, Deserialize)]
pub struct RawFinding {
    #[serde(default, deserialize_with = "null_as_default")]
    pub title: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub severity: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub confidence: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub file: String,
    #[serde(default)]
    pub line: serde_json::Value,
    #[serde(default, deserialize_with = "null_as_default")]
    pub category: String,
    /// Why flagged: reasoning from evidence to conclusion. Optional on
    /// the wire — the prompt requests it, but a provider that cannot
    /// emit it (e.g. guided decoding with a fixed schema) must not
    /// fail the review.
    #[serde(default, deserialize_with = "null_as_default")]
    pub rationale: String,
    /// How to reproduce/demonstrate the issue. Optional.
    #[serde(default)]
    pub reproducer: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub problem: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub impact: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub evidence: String,
    /// How to fix the issue. Optional on the wire — the prompt
    /// requests it, but a provider that cannot emit it (e.g. guided
    /// decoding with a fixed schema) must not fail the review.
    #[serde(default, deserialize_with = "null_as_default")]
    pub recommendation: String,
    /// comment-evaluation only: the verdict on the cited comment.
    /// Ignored by every other agent.
    #[serde(default)]
    pub verdict: Option<String>,
    /// comment-evaluation only: the id of the reviewed comment. Accepts
    /// a quoted id (`"101"`) because models echo the bracketed
    /// `[comment id=101]` form; anything unparseable is `None`, which
    /// validation reports repairably.
    #[serde(default, deserialize_with = "lenient_comment_id")]
    pub comment_id: Option<u64>,
}

/// Parse a comment id from a number or a numeric string; anything else
/// is `None` (validation then reports the missing id, repairably).
fn lenient_comment_id<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::Number(number)) => number.as_u64(),
        Some(serde_json::Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    })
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
mod tests;
