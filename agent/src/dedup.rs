//! Deduplication: one LLM pass that groups items referring to the
//! same underlying defect instead of rewriting text. The synthesizer
//! keeps ordering and summary writing; this pass collapses duplicates
//! — within a single review and, on re-review, against the cached
//! report of the previous run. Every rule is enforced mechanically
//! after the call.

use serde::Deserialize;
use std::sync::mpsc::Sender;

use crate::ReviewEvent;
use crate::agents::{AgentStats, accumulate_usage, emit_usage, validate};
use crate::diff::FileDiff;
use crate::llm::{ChatMessage, LlmClient, LlmOutput};
use crate::report::{Confidence, Finding, FindingCategory, Question, Report, Severity};

pub(crate) const DEDUPLICATOR_ID: &str = "deduplicator";

/// Result of the deduplication stage.
#[derive(Debug)]
pub(crate) struct DedupOutcome {
    pub findings: Vec<Finding>,
    pub questions: Vec<Question>,
    pub stats: AgentStats,
}

/// Raw deduplicator reply after JSON extraction.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDedupResult {
    #[serde(default, deserialize_with = "validate::null_as_default")]
    groups: Vec<RawGroup>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGroup {
    #[serde(default, deserialize_with = "validate::null_as_default")]
    items: Vec<String>,
}

/// An id known to the validator: which collection it refers to and
/// its index inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemRef {
    CurrentFinding(usize),
    CurrentQuestion(usize),
    PreviousFinding(usize),
    PreviousQuestion(usize),
}

impl ItemRef {
    fn is_finding(self) -> bool {
        matches!(
            self,
            ItemRef::CurrentFinding(_) | ItemRef::PreviousFinding(_)
        )
    }

    fn is_previous(self) -> bool {
        matches!(
            self,
            ItemRef::PreviousFinding(_) | ItemRef::PreviousQuestion(_)
        )
    }
}

fn item_ids(
    current_findings: &[Finding],
    current_questions: &[Question],
    previous_findings: &[Finding],
    previous_questions: &[Question],
) -> std::collections::BTreeMap<String, ItemRef> {
    let mut ids = std::collections::BTreeMap::new();
    for (i, _) in current_findings.iter().enumerate() {
        ids.insert(format!("cf{}", i + 1), ItemRef::CurrentFinding(i));
    }
    for (i, _) in current_questions.iter().enumerate() {
        ids.insert(format!("cq{}", i + 1), ItemRef::CurrentQuestion(i));
    }
    for (i, _) in previous_findings.iter().enumerate() {
        ids.insert(format!("pf{}", i + 1), ItemRef::PreviousFinding(i));
    }
    for (i, _) in previous_questions.iter().enumerate() {
        ids.insert(format!("pq{}", i + 1), ItemRef::PreviousQuestion(i));
    }
    ids
}

fn build_user_message(
    current_findings: &[Finding],
    current_questions: &[Question],
    previous_findings: &[Finding],
    previous_questions: &[Question],
) -> String {
    let finding_item = |id: &str, f: &Finding| {
        serde_json::json!({
            "id": id,
            "title": f.title,
            "file": f.file,
            "line": f.line,
            "severity": f.severity.to_string(),
            "confidence": f.confidence.to_string(),
            "problem": f.problem,
            "impact": f.impact,
            "evidence": f.evidence,
            "category": match f.category {
                FindingCategory::CausedByPatch => "caused-by-patch",
                FindingCategory::ExposedByPatch => "exposed-by-patch",
            },
        })
    };
    let question_item = |id: &str, q: &Question| {
        serde_json::json!({
            "id": id,
            "title": q.title,
            "file": q.file,
            "line": q.line,
            "confidence": q.confidence.to_string(),
            "problem": q.problem,
        })
    };
    let payload = serde_json::json!({
        "current_findings": current_findings
            .iter()
            .enumerate()
            .map(|(i, f)| finding_item(&format!("cf{}", i + 1), f))
            .collect::<Vec<_>>(),
        "current_questions": current_questions
            .iter()
            .enumerate()
            .map(|(i, q)| question_item(&format!("cq{}", i + 1), q))
            .collect::<Vec<_>>(),
        "previous_findings": previous_findings
            .iter()
            .enumerate()
            .map(|(i, f)| finding_item(&format!("pf{}", i + 1), f))
            .collect::<Vec<_>>(),
        "previous_questions": previous_questions
            .iter()
            .enumerate()
            .map(|(i, q)| question_item(&format!("pq{}", i + 1), q))
            .collect::<Vec<_>>(),
    });
    format!(
        "Findings and questions from the current review run, plus the \
         previous (cached) run's items when a re-review is in progress \
         (JSON). Group the items that refer to the same underlying \
         defect per the system prompt.\n\n--- BEGIN ITEMS ---\n{}\n--- END ITEMS ---",
        serde_json::to_string_pretty(&payload).expect("items serialize")
    )
}

/// Parse a deduplicator reply: a JSON object with a `groups` array of
/// non-empty `items` arrays.
fn parse_dedup(text: &str) -> Result<RawDedupResult, String> {
    let json = validate::extract_json_object(text)
        .ok_or_else(|| "reply contains no JSON object".to_owned())?;
    let parsed: RawDedupResult = serde_json::from_str(json)
        .map_err(|e| format!("reply is not valid JSON for the schema: {e}"))?;
    Ok(parsed)
}

/// Schema check on a parsed reply, given the id registry. Returns a
/// list of human-readable errors (empty = valid).
fn dedup_errors(
    result: &Result<RawDedupResult, String>,
    ids: &std::collections::BTreeMap<String, ItemRef>,
) -> Vec<String> {
    let raw = match result {
        Err(err) => return vec![err.clone()],
        Ok(raw) => raw,
    };
    let mut errors = Vec::new();
    let mut referenced: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for (group_idx, group) in raw.groups.iter().enumerate() {
        if group.items.is_empty() {
            errors.push(format!("groups[{group_idx}]: group is empty"));
            continue;
        }
        let mut findings = 0usize;
        let mut questions = 0usize;
        let mut previous = 0usize;
        for id in &group.items {
            let Some(item) = ids.get(id) else {
                errors.push(format!("groups[{group_idx}]: unknown id {id:?}"));
                continue;
            };
            if item.is_finding() {
                findings += 1;
            } else {
                questions += 1;
            }
            if item.is_previous() {
                previous += 1;
            }
            if !referenced.insert(id.as_str()) {
                errors.push(format!(
                    "groups[{group_idx}]: id {id:?} referenced more than once"
                ));
            }
        }
        if findings > 0 && questions > 0 {
            errors.push(format!(
                "groups[{group_idx}]: group mixes finding and question ids"
            ));
        }
        if previous > 1 {
            errors.push(format!(
                "groups[{group_idx}]: group contains more than one previous-run item"
            ));
        }
    }
    errors
}

/// Deterministically merge several current findings (input order)
/// into one, keeping the first item's wording and location.
fn merge_current_findings(members: Vec<Finding>) -> Finding {
    let mut members = members.into_iter();
    let first = members.next().expect("at least one member");
    let mut merged = first;
    let mut evidence_len = merged.evidence.len();
    let mut sources: Vec<String> = merged.sources.clone();
    for member in members {
        if member.severity.rank() > merged.severity.rank() {
            merged.severity = member.severity;
        }
        if member.confidence.rank() > merged.confidence.rank() {
            merged.confidence = member.confidence;
        }
        if member.evidence.len() > evidence_len {
            merged.evidence = member.evidence;
            evidence_len = merged.evidence.len();
        }
        sources.extend(member.sources);
    }
    sources.sort();
    sources.dedup();
    merged.sources = sources;
    merged
}

/// Deterministically merge several current questions (input order)
/// into one, keeping the first item's wording.
fn merge_current_questions(members: Vec<Question>) -> Question {
    let mut members = members.into_iter();
    let first = members.next().expect("at least one member");
    let mut merged = first;
    for member in members {
        if member.confidence.rank() > merged.confidence.rank() {
            merged.confidence = member.confidence;
        }
    }
    merged
}

fn max_severity(a: Severity, b: Severity) -> Severity {
    if a.rank() >= b.rank() { a } else { b }
}

fn max_confidence(a: Confidence, b: Confidence) -> Confidence {
    if a.rank() >= b.rank() { a } else { b }
}

fn non_empty(text: String) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then_some(text)
}

fn merge_finding_with_previous(current: Finding, previous: &Finding) -> Finding {
    let opt_string = |s: &Option<String>| s.clone().filter(|v| !v.trim().is_empty());
    let mut sources = current.sources.clone();
    sources.extend(previous.sources.iter().cloned());
    sources.sort();
    sources.dedup();
    Finding {
        title: non_empty(previous.title.clone()).unwrap_or(current.title.clone()),
        severity: max_severity(current.severity, previous.severity),
        confidence: max_confidence(current.confidence, previous.confidence),
        file: current.file,
        line: current.line,
        category: current.category,
        rationale: non_empty(previous.rationale.clone()).unwrap_or(current.rationale.clone()),
        reproducer: opt_string(&previous.reproducer).or(current.reproducer),
        problem: non_empty(previous.problem.clone()).unwrap_or(current.problem.clone()),
        impact: non_empty(previous.impact.clone()).unwrap_or(current.impact.clone()),
        evidence: current.evidence,
        recommendation: opt_string(&previous.recommendation)
            .or_else(|| current.recommendation.clone()),
        sources,
        patch: None,
        // A comment item merged with its cached previous entry keeps the
        // permalink and verdict, so re-reviews never lose the link.
        comment_verdict: current.comment_verdict.or(previous.comment_verdict),
        comment_url: current.comment_url.or_else(|| previous.comment_url.clone()),
    }
}

fn merge_question_with_previous(current: Question, previous: &Question) -> Question {
    let rationale = previous
        .rationale
        .clone()
        .filter(|v| !v.trim().is_empty())
        .or(current.rationale);
    Question {
        title: non_empty(previous.title.clone()).unwrap_or(current.title.clone()),
        file: current.file,
        line: current.line,
        confidence: max_confidence(current.confidence, previous.confidence),
        rationale,
        problem: non_empty(previous.problem.clone()).unwrap_or(current.problem.clone()),
        comment_verdict: current.comment_verdict.or(previous.comment_verdict),
        comment_url: current.comment_url.or_else(|| previous.comment_url.clone()),
    }
}

struct EmittedFinding {
    min_current_index: usize,
    finding: Finding,
}

struct EmittedQuestion {
    min_current_index: usize,
    question: Question,
}

/// Apply a validated reply to the input items. Infallible: every id
/// resolves and every group shape has been checked.
fn finalize_dedup(
    raw: &RawDedupResult,
    mut current_findings: Vec<Finding>,
    mut current_questions: Vec<Question>,
    previous_findings: &[Finding],
    previous_questions: &[Question],
    files: &[FileDiff],
) -> (Vec<Finding>, Vec<Question>) {
    let ids = item_ids(
        &current_findings,
        &current_questions,
        previous_findings,
        previous_questions,
    );

    let mut emitted_findings: Vec<EmittedFinding> = Vec::new();
    let mut emitted_questions: Vec<EmittedQuestion> = Vec::new();

    // Implicit singleton groups for current items the model never
    // referenced: they pass through unchanged, keeping input order.
    let mut implicit: Vec<Vec<ItemRef>> = Vec::new();
    let referenced_current_findings: std::collections::BTreeSet<usize> = raw
        .groups
        .iter()
        .flat_map(|g| g.items.iter())
        .filter_map(|id| match ids.get(id) {
            Some(ItemRef::CurrentFinding(i)) => Some(*i),
            _ => None,
        })
        .collect();
    let referenced_current_questions: std::collections::BTreeSet<usize> = raw
        .groups
        .iter()
        .flat_map(|g| g.items.iter())
        .filter_map(|id| match ids.get(id) {
            Some(ItemRef::CurrentQuestion(i)) => Some(*i),
            _ => None,
        })
        .collect();
    for i in 0..current_findings.len() {
        if !referenced_current_findings.contains(&i) {
            implicit.push(vec![ItemRef::CurrentFinding(i)]);
        }
    }
    for i in 0..current_questions.len() {
        if !referenced_current_questions.contains(&i) {
            implicit.push(vec![ItemRef::CurrentQuestion(i)]);
        }
    }

    // Explicit groups (validated: non-empty, ids known, disjoint, no
    // finding/question mix, at most one previous member each).
    let mut groups: Vec<Vec<ItemRef>> = raw
        .groups
        .iter()
        .map(|g| g.items.iter().map(|id| ids[id]).collect())
        .collect();

    // Process explicit groups first, then implicit singletons; the
    // final sort restores the required output order.
    groups.extend(implicit);

    // Take ownership of the inputs by index. `Finding`/`Question` are
    // large; swap out of the vectors rather than cloning.
    let mut take_finding = |i: usize| -> Finding {
        std::mem::replace(
            &mut current_findings[i],
            Finding {
                title: String::new(),
                severity: Severity::Info,
                confidence: Confidence::Low,
                file: String::new(),
                line: 1,
                category: FindingCategory::CausedByPatch,
                rationale: String::new(),
                reproducer: None,
                problem: String::new(),
                impact: String::new(),
                evidence: String::new(),
                recommendation: None,
                sources: Vec::new(),
                patch: None,
                comment_verdict: None,
                comment_url: None,
            },
        )
    };
    let mut take_question = |i: usize| -> Question {
        std::mem::replace(
            &mut current_questions[i],
            Question {
                title: String::new(),
                file: None,
                line: None,
                confidence: Confidence::Low,
                rationale: None,
                problem: String::new(),
                comment_verdict: None,
                comment_url: None,
            },
        )
    };

    for group in groups {
        let mut cf: Vec<usize> = Vec::new();
        let mut cq: Vec<usize> = Vec::new();
        let mut pf: Option<usize> = None;
        let mut pq: Option<usize> = None;
        for item in group {
            match item {
                ItemRef::CurrentFinding(i) => cf.push(i),
                ItemRef::CurrentQuestion(i) => cq.push(i),
                ItemRef::PreviousFinding(i) => pf = Some(i),
                ItemRef::PreviousQuestion(i) => pq = Some(i),
            }
        }
        cf.sort_unstable();
        cq.sort_unstable();

        if !cf.is_empty() {
            debug_assert!(cq.is_empty());
            debug_assert!(pq.is_none());
            let members: Vec<Finding> = cf.iter().map(|&i| take_finding(i)).collect();
            let mut merged = merge_current_findings(members);
            let min_current_index = cf[0];
            if let Some(i) = pf {
                merged = merge_finding_with_previous(merged, &previous_findings[i]);
            }
            merged.patch = None;
            emitted_findings.push(EmittedFinding {
                min_current_index,
                finding: merged,
            });
        } else if !cq.is_empty() {
            debug_assert!(pf.is_none());
            let members: Vec<Question> = cq.iter().map(|&i| take_question(i)).collect();
            let mut merged = merge_current_questions(members);
            let min_current_index = cq[0];
            if let Some(i) = pq {
                merged = merge_question_with_previous(merged, &previous_questions[i]);
            }
            emitted_questions.push(EmittedQuestion {
                min_current_index,
                question: merged,
            });
        } else {
            // Only previous ids: the defect was fixed or the question
            // no longer arises. Drop the members.
        }
    }

    emitted_findings.sort_by(|a, b| {
        a.finding
            .severity
            .cmp(&b.finding.severity)
            .then(a.min_current_index.cmp(&b.min_current_index))
    });
    emitted_questions.sort_by_key(|q| q.min_current_index);

    let mut findings: Vec<Finding> = emitted_findings.into_iter().map(|e| e.finding).collect();
    let questions: Vec<Question> = emitted_questions.into_iter().map(|e| e.question).collect();

    for finding in &mut findings {
        finding.attach_patch(files);
    }
    (findings, questions)
}

/// Run the deduplication pass.
///
/// `current_findings`/`current_questions`: synthesizer output plus
/// demotions (owned, consumed). `previous`: the cached report from a
/// confirmed re-run, when any. `files`: the diff under review (for
/// patch re-attachment). Returns the merged report content. Never
/// panics on model/transport failure; those are returned as `Err` and
/// the caller decides the fallback.
pub(crate) fn run_dedup(
    client: &LlmClient,
    current_findings: Vec<Finding>,
    current_questions: Vec<Question>,
    previous: Option<&Report>,
    files: &[FileDiff],
    events: Option<&Sender<ReviewEvent>>,
) -> anyhow::Result<DedupOutcome> {
    let previous_findings: Vec<Finding> = previous.map(|r| r.findings.clone()).unwrap_or_default();
    let previous_questions: Vec<Question> =
        previous.map(|r| r.questions.clone()).unwrap_or_default();
    let model_label = client
        .config()
        .model
        .clone()
        .unwrap_or_else(|| crate::agents::DEFAULT_MODEL_LABEL.to_owned());

    // Nothing to do: at most one current item and no cached items to
    // match it against. Build the outcome locally; no LLM call, no
    // events. With a non-empty previous report the pass always runs
    // (cross-run matching is needed even for a single current finding).
    if current_findings.len() + current_questions.len() <= 1
        && previous_findings.is_empty()
        && previous_questions.is_empty()
    {
        let mut findings = current_findings;
        for finding in &mut findings {
            finding.patch = None;
            finding.attach_patch(files);
        }
        findings.sort_by_key(|f| f.severity);
        let stats = AgentStats {
            id: DEDUPLICATOR_ID.to_owned(),
            model: model_label,
            findings_accepted: findings.len(),
            ..Default::default()
        };
        return Ok(DedupOutcome {
            findings,
            questions: current_questions,
            stats,
        });
    }

    if let Some(tx) = events {
        tx.send(ReviewEvent::DeduplicationStarted)?;
    }
    let mut stats = AgentStats {
        id: DEDUPLICATOR_ID.to_owned(),
        model: model_label,
        ..Default::default()
    };

    let user = build_user_message(
        &current_findings,
        &current_questions,
        &previous_findings,
        &previous_questions,
    );
    let ids = item_ids(
        &current_findings,
        &current_questions,
        &previous_findings,
        &previous_questions,
    );

    let run_round =
        |user_message: &str| -> anyhow::Result<(Result<RawDedupResult, String>, LlmOutput)> {
            let messages = [
                ChatMessage::system(include_str!("../prompts/deduplicator.md")),
                ChatMessage::user(user_message),
            ];
            let retry_hook = |attempt: u32, error: &crate::llm::LlmError| {
                if let Some(tx) = events {
                    let _ = tx.send(ReviewEvent::AgentRetrying {
                        agent: DEDUPLICATOR_ID.to_owned(),
                        attempt,
                        error: error.to_string(),
                    });
                }
            };
            let last_emit = std::cell::Cell::new(None::<std::time::Instant>);
            let progress_hook = |progress: &crate::llm::StreamProgress| {
                let Some(tx) = events else { return };
                let now = std::time::Instant::now();
                let due = last_emit.get().is_none_or(|last| {
                    now.duration_since(last) >= std::time::Duration::from_millis(100)
                });
                if !due {
                    return;
                }
                last_emit.set(Some(now));
                let _ = tx.send(ReviewEvent::AgentStreaming {
                    agent: DEDUPLICATOR_ID.to_owned(),
                    content_chars: progress.content_chars,
                    reasoning_chars: progress.reasoning_chars,
                });
            };
            let reply = client.complete(
                &messages,
                &crate::llm::LlmHooks {
                    retry: Some(&retry_hook),
                    progress: Some(&progress_hook),
                },
            )?;
            Ok((parse_dedup(&reply.content), reply))
        };

    let wall_started_ms = crate::agents::epoch_ms();
    let (parsed, first_out) = run_round(&user)?;
    let mut total_attempts = first_out.attempts;
    let mut rounds = 1u32;
    let mut latency_ms = first_out.latency.as_millis() as u64;
    let mut prompt_tokens = first_out.usage.as_ref().and_then(|u| u.prompt_tokens);
    let mut completion_tokens = first_out.usage.as_ref().and_then(|u| u.completion_tokens);
    emit_usage(events, DEDUPLICATOR_ID, &first_out.usage);
    let mut result = parsed;
    let mut errors = dedup_errors(&result, &ids);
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
        emit_usage(events, DEDUPLICATOR_ID, &repair_out.usage);
        result = reparsed;
        errors = dedup_errors(&result, &ids);
        if !errors.is_empty() {
            anyhow::bail!(
                "deduplicator produced invalid output after repair: {}",
                errors.join("; ")
            );
        }
    }
    let raw = match result {
        Ok(raw) => raw,
        Err(err) => anyhow::bail!("deduplicator produced invalid output after repair: {err}"),
    };

    stats.attempts = total_attempts;
    stats.rounds = rounds;
    stats.latency_ms = Some(latency_ms);
    stats.wall_started_ms = Some(wall_started_ms);
    stats.wall_ended_ms = Some(crate::agents::epoch_ms());
    stats.prompt_tokens = prompt_tokens;
    stats.completion_tokens = completion_tokens;

    let (findings, questions) = finalize_dedup(
        &raw,
        current_findings,
        current_questions,
        &previous_findings,
        &previous_questions,
        files,
    );
    stats.findings_accepted = findings.len();

    if let Some(tx) = events {
        tx.send(ReviewEvent::DeduplicationFinished {
            findings: findings.len(),
            questions: questions.len(),
            prompt_tokens: stats.prompt_tokens,
            completion_tokens: stats.completion_tokens,
            latency_ms: stats.latency_ms,
            attempts: stats.attempts,
        })?;
    }
    Ok(DedupOutcome {
        findings,
        questions,
        stats,
    })
}

#[cfg(test)]
mod tests;
