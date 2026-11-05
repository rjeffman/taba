//! Finding and report types, and the Markdown renderer.
//!
//! Structure follows `docs/review-format.md` exactly; that document is
//! the contract. Findings count toward exit code `1`; questions do not.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
    Info,
}

impl Severity {
    /// Importance rank: higher is more severe. The derived `Ord` orders
    /// variants by declaration (critical first) for display sorting and
    /// must not be used for severity comparisons.
    pub fn rank(&self) -> u8 {
        match self {
            Severity::Critical => 5,
            Severity::High => 4,
            Severity::Medium => 3,
            Severity::Low => 2,
            Severity::Info => 1,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Severity::Critical => "critical",
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
            Severity::Info => "info",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "critical" => Some(Severity::Critical),
            "high" => Some(Severity::High),
            "medium" => Some(Severity::Medium),
            "low" => Some(Severity::Low),
            "info" => Some(Severity::Info),
            _ => None,
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

impl Confidence {
    pub fn as_str(&self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Medium => "medium",
            Confidence::Low => "low",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "high" => Some(Confidence::High),
            "medium" => Some(Confidence::Medium),
            "low" => Some(Confidence::Low),
            _ => None,
        }
    }
}

impl fmt::Display for Confidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Confirmed findings are caused by the patch or expose a pre-existing
/// defect. Questions requiring human confirmation are not findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindingCategory {
    CausedByPatch,
    ExposedByPatch,
}

impl FindingCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            FindingCategory::CausedByPatch => "Caused by the patch",
            FindingCategory::ExposedByPatch => "Existing issue exposed by the patch",
        }
    }
}

/// One confirmed finding, per the finding contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub title: String,
    pub severity: Severity,
    pub confidence: Confidence,
    pub file: String,
    pub line: u32,
    pub category: FindingCategory,
    /// Why the review flagged this: the reasoning chain from the
    /// evidence to the conclusion.
    pub rationale: String,
    /// How to reproduce or demonstrate the issue (command, input, or
    /// code path), when one can be constructed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reproducer: Option<String>,
    pub problem: String,
    pub impact: String,
    pub evidence: String,
    /// How to fix the issue; absent when the provider did not supply
    /// one (e.g. guided decoding with a fixed schema).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<String>,
    /// Sub-agents that reported this finding (after merging).
    pub sources: Vec<String>,
    /// Unified-diff snippet of the hunk(s) this finding refers to,
    /// attached at synthesis time; rendered in the Markdown report
    /// and the findings modal. Absent for diff-only or hand-built
    /// findings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
}

impl Finding {
    /// Build the patch snippet for a finding from the parsed diff:
    /// every hunk of its file whose range covers the finding line.
    /// Falls back to the first hunk when the line lies outside all
    /// hunks (e.g. pre-existing issues).
    pub fn attach_patch(&mut self, files: &[crate::diff::FileDiff]) {
        let file = files
            .iter()
            .find(|f| f.path == self.file)
            .or_else(|| {
                files
                    .iter()
                    .find(|f| f.path.ends_with(&format!("/{}", self.file)))
            })
            .or_else(|| {
                files
                    .iter()
                    .find(|f| self.file.ends_with(&format!("/{}", f.path)))
            });
        let Some(file) = file else {
            self.patch = Some("(file not in diff)\n".to_owned());
            return;
        };
        if file.hunks.is_empty() {
            self.patch = Some("(no hunks)\n".to_owned());
            return;
        }
        let mut out = String::new();
        let mut matched = false;
        for hunk in &file.hunks {
            if !hunk.covers_new_line(self.line) {
                continue;
            }
            matched = true;
            out.push_str(&format!(
                "@@ -{},{} +{},{} @@\n",
                hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
            ));
            for line in &hunk.lines {
                let prefix = match line.kind {
                    crate::diff::DiffLineKind::Context => ' ',
                    crate::diff::DiffLineKind::Added => '+',
                    crate::diff::DiffLineKind::Removed => '-',
                };
                let marker =
                    if Some(self.line) == line.new_number || Some(self.line) == line.old_number {
                        ">"
                    } else {
                        " "
                    };
                out.push_str(&format!("{marker}{prefix}{}\n", line.text));
            }
        }
        if !matched {
            let hunk = &file.hunks[0];
            out.push_str(&format!(
                "@@ -{},{} +{},{} @@ (line {} outside this hunk)\n",
                hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count, self.line
            ));
            for line in &hunk.lines {
                let prefix = match line.kind {
                    crate::diff::DiffLineKind::Context => ' ',
                    crate::diff::DiffLineKind::Added => '+',
                    crate::diff::DiffLineKind::Removed => '-',
                };
                out.push_str(&format!(" {prefix}{}\n", line.text));
            }
        }
        self.patch = Some(out);
    }
}

/// A question requiring human confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub title: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    /// Why the review flagged this and what it would need to conclude;
    /// absent when the provider did not supply one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    pub problem: String,
}

/// Aggregate LLM usage for one model across all agents that used it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub model: String,
    /// Agents that ran on this model.
    pub agents: Vec<String>,
    pub rounds: u32,
    pub attempts: u32,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Total real time: earliest round start to latest round end across
    /// all agents on this model (concurrent agents are not summed).
    pub total_ms: u64,
    /// Mean output tokens per second over the real-time window.
    pub tokens_per_second: Option<f64>,
    /// Estimated cost from configured per-million token prices, when
    /// pricing is configured for this model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewMetadata {
    pub agent: String,
    pub model: String,
    /// Configuration file the run used, when any.
    pub config_source: Option<String>,
}

/// The overall action the review result asks for, derived from its
/// findings and questions: any confirmed finding => request changes;
/// otherwise any open question => clarifying questions; otherwise
/// approve merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewVerdict {
    ApproveMerge,
    RequestChanges,
    ClarifyingQuestions,
}

impl ReviewVerdict {
    /// Badge text shown as the first line of the review result.
    pub fn label(self) -> &'static str {
        match self {
            ReviewVerdict::ApproveMerge => "APPROVE MERGE",
            ReviewVerdict::RequestChanges => "REQUEST CHANGES",
            ReviewVerdict::ClarifyingQuestions => "CLARIFYING QUESTIONS",
        }
    }

    pub fn from_report(findings: usize, questions: usize) -> Self {
        if findings > 0 {
            ReviewVerdict::RequestChanges
        } else if questions > 0 {
            ReviewVerdict::ClarifyingQuestions
        } else {
            ReviewVerdict::ApproveMerge
        }
    }
}

impl fmt::Display for ReviewVerdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ReviewVerdict::ApproveMerge => "approve-merge",
            ReviewVerdict::RequestChanges => "request-changes",
            ReviewVerdict::ClarifyingQuestions => "clarifying-questions",
        })
    }
}

/// The final review report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub verdict: ReviewVerdict,
    pub summary: String,
    pub findings: Vec<Finding>,
    pub questions: Vec<Question>,
    pub checks_not_performed: Vec<String>,
    pub metadata: ReviewMetadata,
    /// LLM usage per model, aggregated across agents; sorted by name.
    pub usage: Vec<ModelUsage>,
}

impl Report {
    /// Phase 1 report: scope is parsed, but no inference has run. The
    /// report must not imply that any review agent executed.
    pub fn empty_with_scope(
        files: usize,
        hunks: usize,
        changed_lines: usize,
        repository: &Path,
    ) -> Self {
        Self {
            verdict: ReviewVerdict::from_report(0, 0),
            summary: format!(
                "Parsed the diff covering {files} file(s), {hunks} hunk(s), and \
                 {changed_lines} changed line(s) against repository `{}`.",
                repository.display()
            ),
            findings: Vec::new(),
            questions: Vec::new(),
            checks_not_performed: vec![
                "Inference was not performed: no review agents ran.".to_owned(),
                "Repository contents were not inspected.".to_owned(),
            ],
            metadata: ReviewMetadata {
                agent: "reviewer".to_owned(),
                model: "none".to_owned(),
                config_source: None,
            },
            usage: Vec::new(),
        }
    }

    pub fn has_confirmed_findings(&self) -> bool {
        !self.findings.is_empty()
    }

    /// Machine-readable output matching `schema/report-v1.json`.
    pub fn render_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("report serializes")
    }

    /// Render the Markdown report per `docs/review-format.md`.
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Code Review\n\n");
        out.push_str(&format!("**Result: {}**\n\n", self.verdict.label()));
        out.push_str("## Summary\n\n");
        out.push_str(&self.summary);
        out.push_str("\n\n");

        out.push_str("## Findings\n\n");
        if self.findings.is_empty() {
            out.push_str("No findings.\n\n");
        } else {
            let mut ordered: Vec<&Finding> = self.findings.iter().collect();
            ordered.sort_by_key(|f| f.severity);
            for finding in ordered {
                out.push_str(&format!("### [{}] {}\n\n", finding.severity, finding.title));
                out.push_str(&format!("- File: `{}`\n", finding.file));
                out.push_str(&format!("- Line: {}\n", finding.line));
                out.push_str(&format!("- Confidence: {}\n", finding.confidence));
                out.push_str(&format!("- Category: {}\n", finding.category.as_str()));
                out.push_str(&format!("- Problem: {}\n", finding.problem));
                out.push_str(&format!("- Impact: {}\n", finding.impact));
                out.push_str(&format!("- Evidence: {}\n", finding.evidence));
                out.push_str(&format!("- Rationale: {}\n", finding.rationale));
                if let Some(reproducer) = &finding.reproducer {
                    out.push_str(&format!("- Reproducer:\n\n```\n{reproducer}\n```\n"));
                }
                if let Some(recommendation) = &finding.recommendation {
                    out.push_str(&format!("- Recommendation: {recommendation}\n"));
                }
                if let Some(patch) = &finding.patch {
                    out.push_str(&format!("- Patch:\n\n```diff\n{patch}```\n"));
                }
                if !finding.sources.is_empty() {
                    out.push_str(&format!("- Sources: {}\n", finding.sources.join(", ")));
                }
                out.push('\n');
            }
        }

        out.push_str("## Questions Requiring Human Confirmation\n\n");
        if self.questions.is_empty() {
            out.push_str("None.\n\n");
        } else {
            for question in &self.questions {
                out.push_str(&format!("- {}\n", question.title));
                if let (Some(file), Some(line)) = (&question.file, question.line) {
                    out.push_str(&format!("  - File: `{file}` line {line}\n"));
                }
                out.push_str(&format!("  - {}\n", question.problem));
                if let Some(rationale) = &question.rationale {
                    out.push_str(&format!("  - Rationale: {rationale}\n"));
                }
            }
            out.push('\n');
        }

        out.push_str("## Checks Not Performed\n\n");
        if self.checks_not_performed.is_empty() {
            out.push_str("None.\n\n");
        } else {
            for check in &self.checks_not_performed {
                out.push_str(&format!("- {check}\n"));
            }
            out.push('\n');
        }

        out.push_str("## Review Metadata\n\n");
        out.push_str(&format!("- Agent: `{}`\n", self.metadata.agent));
        out.push_str(&format!("- Model: `{}`\n", self.metadata.model));
        if let Some(source) = &self.metadata.config_source {
            out.push_str(&format!("- Config: `{source}`\n"));
        }

        if !self.usage.is_empty() {
            out.push_str("\n## Usage Statistics\n\n");
            let mut has_cost = false;
            let mut total_cost = 0.0;
            for usage in &self.usage {
                out.push_str(&format!("### {}\n\n", usage.model));
                out.push_str(&format!("- Agents: {}\n", usage.agents.join(", ")));
                out.push_str(&format!(
                    "- Rounds: {} ({} attempt(s))\n",
                    usage.rounds, usage.attempts
                ));
                out.push_str(&format!("- Input tokens: {}\n", usage.prompt_tokens));
                out.push_str(&format!("- Output tokens: {}\n", usage.completion_tokens));
                out.push_str(&format!(
                    "- Total real time: {:.1}s\n",
                    usage.total_ms as f64 / 1000.0
                ));
                if let Some(tps) = usage.tokens_per_second {
                    out.push_str(&format!("- Mean speed: {tps:.1} tok/s\n"));
                }
                if let Some(cost) = usage.cost_usd {
                    has_cost = true;
                    total_cost += cost;
                    out.push_str(&format!("- Cost: ${cost:.4}\n"));
                }
                out.push('\n');
            }
            if has_cost {
                out.push_str(&format!("- **Total cost: ${total_cost:.4}**\n\n"));
            }
        }
        out
    }

    /// Render the shareable markdown report: the human-readable
    /// markdown followed by the embedded machine-readable JSON.
    pub fn render_shareable_markdown(&self) -> String {
        assemble_shareable(&self.render_markdown(), &self.render_json())
    }
}

/// Marker comment identifying the embedded machine-readable report
/// section in a shareable markdown file.
pub const MACHINE_REPORT_MARKER: &str = "<!-- code-reviewer:report-v1 -->";

/// Assemble a shareable markdown report: human-readable markdown
/// followed by the machine-readable JSON embedded behind
/// [`MACHINE_REPORT_MARKER`].
pub fn assemble_shareable(markdown: &str, json: &str) -> String {
    format!(
        "{markdown}\n## Machine-Readable Report\n\n{MACHINE_REPORT_MARKER}\n\n```json\n{json}\n```\n"
    )
}

/// Extract a [`Report`] from file contents: either raw JSON (as
/// written by `--format json`) or markdown with an embedded
/// machine-readable section.
pub fn extract_report(text: &str) -> Option<Report> {
    if let Ok(report) = serde_json::from_str::<Report>(text.trim()) {
        return Some(report);
    }
    let marker = text.find(MACHINE_REPORT_MARKER)?;
    let after_marker = &text[marker + MACHINE_REPORT_MARKER.len()..];
    let json_start = after_marker.find("```json")? + "```json".len();
    let json_body = &after_marker[json_start..];
    // Streaming parse: JSON strings may contain "```" verbatim, so the
    // closing fence cannot be located by search. The deserializer stops
    // at the end of the first JSON value, ignoring the trailing fence.
    serde_json::Deserializer::from_str(json_body.trim_start())
        .into_iter::<Report>()
        .next()?
        .ok()
}

#[cfg(test)]
mod tests {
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
            }],
            questions: vec![Question {
                title: "Is the flag documented?".into(),
                file: Some("README.md".into()),
                line: Some(3),
                rationale: Some("why".into()),
                problem: "q".into(),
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
            }],
            questions: vec![Question {
                title: "Is the flag documented?".into(),
                file: Some("README.md".into()),
                line: Some(3),
                rationale: Some("why".into()),
                problem: "q".into(),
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
}
