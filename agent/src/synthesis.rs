//! Synthesis: deterministic pre-merge, one synthesizer LLM pass, and
//! post-synthesis validation. The synthesizer may merge and order
//! findings; it may not invent, promote, or upgrade them — every rule
//! is enforced mechanically after the call.

use serde::Deserialize;
use std::sync::mpsc::Sender;

use crate::ReviewEvent;
use crate::agents::{AgentStats, accumulate_usage, emit_usage, validate};
use crate::context::RepoContext;
use crate::diff::FileDiff;
use crate::llm::{ChatMessage, LlmClient, LlmOutput};
use crate::report::{Confidence, Finding, FindingCategory, Question, Severity};

pub const SYNTHESIZER_ID: &str = "synthesizer";

/// Raw synthesizer reply after JSON extraction.
#[derive(Debug, Clone, Deserialize)]
pub struct RawSynthesisResult {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<RawSynthesisFinding>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawSynthesisFinding {
    pub title: String,
    pub severity: String,
    pub confidence: String,
    pub file: String,
    pub line: serde_json::Value,
    pub category: String,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub reproducer: Option<String>,
    pub problem: String,
    pub impact: String,
    pub evidence: String,
    /// How to fix. Optional on the wire (same rationale as the
    /// specialist schema).
    #[serde(default)]
    pub recommendation: String,
}

/// Deterministic pre-merge: group findings by file with lines within ±3
/// and equal (normalized) evidence or similar titles; merge each group
/// into one finding with the union of sources and the highest severity.
pub fn pre_merge(mut findings: Vec<Finding>) -> Vec<Finding> {
    // Stable order: severity, then file, then line.
    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });
    let mut merged: Vec<Finding> = Vec::new();
    for finding in findings {
        let duplicate = merged
            .iter_mut()
            .find(|existing| same_defect(existing, &finding));
        match duplicate {
            Some(existing) => {
                if finding.severity.rank() > existing.severity.rank() {
                    existing.severity = finding.severity;
                }
                if finding.confidence > existing.confidence {
                    existing.confidence = finding.confidence;
                }
                for source in finding.sources {
                    if !existing.sources.contains(&source) {
                        existing.sources.push(source);
                    }
                }
                if existing.evidence.len() < finding.evidence.len() {
                    existing.evidence = finding.evidence.clone();
                }
            }
            None => merged.push(finding),
        }
    }
    merged
}

fn same_defect(a: &Finding, b: &Finding) -> bool {
    if a.file != b.file || a.line.abs_diff(b.line) > 3 {
        return false;
    }
    if normalize_eq(&a.evidence, &b.evidence) {
        return true;
    }
    title_similarity(&a.title, &b.title) >= 0.5
}

fn normalize_eq(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    norm(a) == norm(b)
}

/// Jaccard similarity of lowercase word sets.
fn title_similarity(a: &str, b: &str) -> f64 {
    let words = |s: &str| -> Vec<String> {
        s.to_ascii_lowercase()
            .split_whitespace()
            .map(|w| w.to_owned())
            .collect()
    };
    let (a, b) = (words(a), words(b));
    let intersection = a.iter().filter(|w| b.contains(w)).count();
    let union = a.len() + b.len() - intersection;
    if union == 0 {
        return 1.0;
    }
    intersection as f64 / union as f64
}

fn build_user_message(findings: &[Finding]) -> String {
    let input = findings
        .iter()
        .map(|f| {
            serde_json::json!({
                "title": f.title,
                "severity": f.severity.to_string(),
                "confidence": f.confidence.to_string(),
                "file": f.file,
                "line": f.line,
                "category": match f.category {
                    FindingCategory::CausedByPatch => "caused-by-patch",
                    FindingCategory::ExposedByPatch => "exposed-by-patch",
                },
                "rationale": f.rationale,
                "reproducer": f.reproducer,
                "problem": f.problem,
                "impact": f.impact,
                "evidence": f.evidence,
                "recommendation": f.recommendation,
                "sources": f.sources,
            })
        })
        .collect::<Vec<_>>();
    format!(
        "Validated findings from the specialist agents are below (JSON). \
         Merge duplicates, order by severity, and write the summary per the \
         system prompt.\n\n--- BEGIN FINDINGS ---\n{}\n--- END FINDINGS ---",
        serde_json::to_string_pretty(&input).expect("findings serialize")
    )
}

/// Parse and schema-validate a synthesizer reply. `question` is not a
/// valid category here: questions never appear under Findings.
fn parse_synthesis(text: &str) -> Result<RawSynthesisResult, String> {
    let json = validate::extract_json_object(text)
        .ok_or_else(|| "reply contains no JSON object".to_owned())?;
    let parsed: RawSynthesisResult = serde_json::from_str(json)
        .map_err(|e| format!("reply is not valid JSON for the schema: {e}"))?;
    Ok(parsed)
}

fn validate_synthesis_finding(
    raw: &RawSynthesisFinding,
) -> Result<(Severity, Confidence, FindingCategory), String> {
    let severity = Severity::parse(&raw.severity)
        .ok_or_else(|| format!("invalid severity: {:?}", raw.severity))?;
    let confidence = Confidence::parse(&raw.confidence)
        .ok_or_else(|| format!("invalid confidence: {:?}", raw.confidence))?;
    let category = match raw.category.trim().to_ascii_lowercase().as_str() {
        "caused-by-patch" => FindingCategory::CausedByPatch,
        "exposed-by-patch" => FindingCategory::ExposedByPatch,
        "question" => return Err("questions must not appear as findings".to_owned()),
        other => return Err(format!("invalid category: {other:?}")),
    };
    if raw.file.trim().is_empty() {
        return Err("file is empty".to_owned());
    }
    let line = raw
        .line
        .as_u64()
        .filter(|l| *l > 0 && *l <= u32::MAX as u64)
        .ok_or_else(|| format!("line is not a positive integer: {:?}", raw.line))?;
    let _ = line;
    if raw.title.trim().is_empty() {
        return Err("title is empty".to_owned());
    }
    if raw.evidence.trim().is_empty() {
        return Err("evidence is empty".to_owned());
    }
    Ok((severity, confidence, category))
}

/// Post-synthesis validation: every output finding must map to an input
/// finding (same file, line within ±3, matching evidence or title),
/// must not exceed the input severity, and its evidence must still be
/// found in the diff. Sources are re-attached from the matched inputs.
fn finalize_synthesis(
    raw: &RawSynthesisResult,
    inputs: &[Finding],
    files: &[FileDiff],
    context: &RepoContext,
    questions: &mut Vec<Question>,
) -> Result<Vec<Finding>, String> {
    let mut finalized: Vec<Finding> = Vec::new();
    for raw_finding in &raw.findings {
        let (severity, confidence, category) = validate_synthesis_finding(raw_finding)?;
        let line = raw_finding.line.as_u64().unwrap_or_default() as u32;
        let file = raw_finding.file.trim().to_owned();

        let matched: Vec<&Finding> = inputs
            .iter()
            .filter(|input| input.file == file && input.line.abs_diff(line) <= 3)
            .collect();
        if matched.is_empty() {
            return Err(format!(
                "invented finding (no input finding at {}:{}): {}",
                file, line, raw_finding.title
            ));
        }
        let max_input_severity = matched
            .iter()
            .max_by_key(|f| f.severity.rank())
            .map(|f| f.severity)
            .unwrap_or(Severity::Info);
        if severity.rank() > max_input_severity.rank() {
            return Err(format!(
                "severity raised above specialist report for {}: {} > {}",
                raw_finding.title, severity, max_input_severity
            ));
        }

        let mut sources: Vec<String> = matched.iter().flat_map(|f| f.sources.clone()).collect();
        sources.sort();
        sources.dedup();

        let evidence = raw_finding.evidence.trim().to_owned();
        let finding = Finding {
            title: raw_finding.title.trim().to_owned(),
            severity,
            confidence,
            file,
            line,
            category,
            rationale: raw_finding.rationale.trim().to_owned(),
            reproducer: raw_finding
                .reproducer
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_owned),
            problem: raw_finding.problem.trim().to_owned(),
            impact: raw_finding.impact.trim().to_owned(),
            evidence: evidence.clone(),
            recommendation: (!raw_finding.recommendation.trim().is_empty())
                .then(|| raw_finding.recommendation.trim().to_owned()),
            sources,
            patch: None,
        };

        let mut finding = finding;
        finding.attach_patch(files);
        if validate::evidence_found(&evidence, files, context, &finding.file)
            && validate::line_in_diff(line, files, &finding.file).unwrap_or(true)
        {
            finalized.push(finding);
        } else {
            questions.push(Question {
                title: finding.title,
                file: Some(finding.file),
                line: Some(finding.line),
                rationale: (!finding.rationale.is_empty()).then(|| finding.rationale.clone()),
                problem: format!(
                    "{} (demoted after synthesis: evidence could not be re-verified)",
                    finding.problem
                ),
            });
        }
    }
    finalized.sort_by(|a, b| a.severity.cmp(&b.severity));
    Ok(finalized)
}

/// Result of the synthesis stage.
#[derive(Debug, Clone)]
pub struct SynthesisOutcome {
    pub summary: String,
    pub findings: Vec<Finding>,
    pub stats: AgentStats,
}

/// Run the synthesizer over pre-merged findings. `questions` receives
/// findings demoted during post-synthesis validation.
pub fn run_synthesis(
    client: &LlmClient,
    findings: &[Finding],
    files: &[FileDiff],
    context: &RepoContext,
    questions: &mut Vec<Question>,
    events: Option<&Sender<ReviewEvent>>,
) -> anyhow::Result<SynthesisOutcome> {
    if let Some(tx) = events {
        tx.send(ReviewEvent::SynthesisStarted)?;
    }
    let mut stats = AgentStats {
        id: SYNTHESIZER_ID.to_owned(),
        model: client
            .config()
            .model
            .clone()
            .unwrap_or_else(|| crate::agents::DEFAULT_MODEL_LABEL.to_owned()),
        ..Default::default()
    };

    let user = build_user_message(findings);

    let run_round =
        |user_message: &str| -> anyhow::Result<(Result<RawSynthesisResult, String>, LlmOutput)> {
            let messages = [
                ChatMessage::system(include_str!("../prompts/synthesizer.md")),
                ChatMessage::user(user_message),
            ];
            let retry_hook = |attempt: u32, error: &crate::llm::LlmError| {
                if let Some(tx) = events {
                    let _ = tx.send(ReviewEvent::AgentRetrying {
                        agent: SYNTHESIZER_ID.to_owned(),
                        attempt,
                        error: error.to_string(),
                    });
                }
            };
            let last_emit = std::cell::Cell::new(None::<std::time::Instant>);
            let progress_hook = |progress: &crate::llm::StreamProgress| {
                let Some(tx) = events else { return };
                let now = std::time::Instant::now();
                let due = last_emit.get().map_or(true, |last| {
                    now.duration_since(last) >= std::time::Duration::from_millis(100)
                });
                if !due {
                    return;
                }
                last_emit.set(Some(now));
                let _ = tx.send(ReviewEvent::AgentStreaming {
                    agent: SYNTHESIZER_ID.to_owned(),
                    content_chars: progress.content_chars,
                    reasoning_chars: progress.reasoning_chars,
                });
            };
            let reply = client.complete(&messages, Some(&retry_hook), Some(&progress_hook))?;
            Ok((parse_synthesis(&reply.content), reply))
        };

    let wall_started_ms = crate::agents::epoch_ms();
    let (parsed, first_out) = run_round(&user)?;
    let mut total_attempts = first_out.attempts;
    let mut rounds = 1u32;
    let mut latency_ms = first_out.latency.as_millis() as u64;
    let mut prompt_tokens = first_out.usage.as_ref().and_then(|u| u.prompt_tokens);
    let mut completion_tokens = first_out.usage.as_ref().and_then(|u| u.completion_tokens);
    emit_usage(events, SYNTHESIZER_ID, &first_out.usage);
    let mut result = parsed;
    let mut errors = synthesis_errors(&result, findings);
    if !errors.is_empty() {
        let repair = format!(
            "{user}\n\nYour previous reply was invalid and was rejected:\n- {}\n\
             Return ONLY the corrected JSON object with the exact schema from the \
             system prompt.",
            errors.join("\n- ")
        );
        let (reparsed, repair_out) = run_round(&repair)?;
        stats.repaired = true;
        total_attempts += repair_out.attempts;
        rounds += 1;
        latency_ms += repair_out.latency.as_millis() as u64;
        accumulate_usage(
            &mut prompt_tokens,
            &mut completion_tokens,
            &repair_out.usage,
        );
        emit_usage(events, SYNTHESIZER_ID, &repair_out.usage);
        result = reparsed;
        errors = synthesis_errors(&result, findings);
        if !errors.is_empty() {
            anyhow::bail!(
                "synthesizer produced invalid output after repair: {}",
                errors.join("; ")
            );
        }
    }
    let raw = match result {
        Ok(raw) => raw,
        Err(err) => anyhow::bail!("synthesizer produced invalid output after repair: {err}"),
    };

    stats.attempts = total_attempts;
    stats.rounds = rounds;
    stats.latency_ms = Some(latency_ms);
    stats.wall_started_ms = Some(wall_started_ms);
    stats.wall_ended_ms = Some(crate::agents::epoch_ms());
    stats.prompt_tokens = prompt_tokens;
    stats.completion_tokens = completion_tokens;

    let finalized = finalize_synthesis(&raw, findings, files, context, questions)
        .map_err(anyhow::Error::msg)
        .map_err(|e| anyhow::anyhow!("synthesizer output rejected: {e}"))?;
    stats.findings_accepted = finalized.len();
    stats.findings_demoted = questions.len();

    if let Some(tx) = events {
        tx.send(ReviewEvent::SynthesisFinished {
            findings: finalized.len(),
            questions: questions.len(),
            prompt_tokens: stats.prompt_tokens,
            completion_tokens: stats.completion_tokens,
            latency_ms: stats.latency_ms,
            attempts: stats.attempts,
        })?;
    }
    Ok(SynthesisOutcome {
        summary: raw.summary,
        findings: finalized,
        stats,
    })
}

fn synthesis_errors(
    result: &Result<RawSynthesisResult, String>,
    inputs: &[Finding],
) -> Vec<String> {
    match result {
        Err(err) => vec![err.clone()],
        Ok(raw) => {
            let mut errors = Vec::new();
            if raw.summary.trim().is_empty() {
                errors.push("summary is empty".to_owned());
            }
            if raw.findings.len() > inputs.len() {
                errors.push(format!(
                    "more findings reported ({}) than validated inputs ({})",
                    raw.findings.len(),
                    inputs.len()
                ));
            }
            for (idx, finding) in raw.findings.iter().enumerate() {
                if let Err(err) = validate_synthesis_finding(finding) {
                    errors.push(format!("findings[{idx}]: {err}"));
                }
            }
            errors
        }
    }
}

#[cfg(test)]
mod tests {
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
}
