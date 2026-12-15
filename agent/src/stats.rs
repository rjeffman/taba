//! Aggregated statistics for one review run, printed by `--stats`.
//!
//! The funnel: specialists emit raw considerations; evidence/line
//! checks and the `max_findings` cap decide which survive as confirmed
//! findings; pre-merge compacts them; the synthesizer re-validates;
//! the deduplicator collapses repeats; a confidence gate drops weak
//! questions. `ReviewStats` carries every counter both `--stats`
//! call sites render.

use crate::agents::AgentStats;
use crate::report::ModelUsage;

/// Aggregated statistics for one review run. Built inside
/// `run_review_with_clients_inner`; cloned into `ReviewEvent::Finished`
/// and returned in `ReviewOutcome::stats`.
#[derive(Debug, Clone)]
pub struct ReviewStats {
    pub scope_files: usize,
    pub scope_hunks: usize,
    pub scope_changed_lines: usize,
    /// Raw considerations in the specialists' final replies (post-repair),
    /// summed over specialists only.
    pub considerations_emitted: usize,
    /// Raw findings with category confirmed-by-patch checks passed +
    /// evidence/line checks passed + under the `max_findings` cap
    /// (pre-merge), i.e. specialists' accepted findings.
    pub considerations_accepted: usize,
    /// Confirmed raw findings demoted to questions by the
    /// evidence/line-in-diff checks.
    pub considerations_refuted: usize,
    /// Confirmed raw findings dropped by the per-agent `max_findings` cap.
    pub considerations_capped: usize,
    /// Raw findings with category `question`, summed over specialists.
    pub questions_raw: usize,
    /// Findings entering the deterministic pre-merge (== sum of specialist
    /// accepted).
    pub pre_merge_input: usize,
    /// Findings after pre-merge (synthesizer input).
    pub pre_merge_output: usize,
    /// Findings after pre-merge (== pre_merge_output), synthesizer input.
    pub synthesis_input: usize,
    /// Synthesizer findings surviving post-synthesis validation.
    pub synthesis_accepted: usize,
    /// Synthesized findings demoted to questions on evidence re-verification failure.
    pub synthesis_refuted: usize,
    /// Findings entering the deduplication pass (post-synthesis, pre-dedup).
    pub dedup_input: usize,
    /// Findings surviving deduplication (== fallback input when dedup fails).
    pub dedup_output: usize,
    /// Questions dropped by the `limits.min_question_confidence` gate.
    pub questions_dropped_gate: usize,
    pub findings_final: usize,
    pub questions_final: usize,
    /// Per-agent stats, `agent_stats` push order (specialists in registry
    /// order, then planner, synthesizer, deduplicator).
    pub agents: Vec<AgentStats>,
    /// Per-model usage (== `Report::usage`), cloned for standalone rendering.
    pub usage: Vec<ModelUsage>,
}

impl ReviewStats {
    /// Findings removed by deduplication (`input - output`, saturating).
    pub fn dedup_removed(&self) -> usize {
        self.dedup_input.saturating_sub(self.dedup_output)
    }

    /// Total tool calls across all agents (specialists + planner +
    /// synthesizer + deduplicator), from `agents[].tool_calls`.
    pub fn total_tools(&self) -> u32 {
        self.agents.iter().map(|a| a.tool_calls).sum()
    }

    /// Human-readable block printed by both call sites. No trailing newline.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("taba: review statistics\n");
        out.push_str(&format!(
            "  scope: {} file(s) · {} hunk(s) · {} changed line(s)\n",
            self.scope_files, self.scope_hunks, self.scope_changed_lines
        ));
        out.push_str(&format!(
            "  considerations emitted (specialists): {}\n",
            self.considerations_emitted
        ));
        out.push_str(&format!(
            "  considerations confirmed (post-validation): {}\n",
            self.considerations_accepted
        ));
        out.push_str(&format!(
            "  considerations refuted (demoted to question): {}\n",
            self.considerations_refuted
        ));
        out.push_str(&format!(
            "  considerations capped (dropped by max_findings): {}\n",
            self.considerations_capped
        ));
        out.push_str(&format!(
            "  pre-merge: {} in · {} out · {} merged\n",
            self.pre_merge_input,
            self.pre_merge_output,
            self.pre_merge_input.saturating_sub(self.pre_merge_output)
        ));
        out.push_str(&format!(
            "  synthesizer: {} in · {} accepted · {} refuted\n",
            self.synthesis_input, self.synthesis_accepted, self.synthesis_refuted
        ));
        out.push_str(&format!(
            "  deduplication: {} in · {} out · {} removed\n",
            self.dedup_input,
            self.dedup_output,
            self.dedup_removed()
        ));
        out.push_str(&format!(
            "  questions: {} raw · {} dropped by confidence gate · {} final\n",
            self.questions_raw, self.questions_dropped_gate, self.questions_final
        ));
        out.push_str(&format!(
            "  final report: {} finding(s) · {} question(s)\n",
            self.findings_final, self.questions_final
        ));
        out.push_str(&format!("  tools executed: {} total\n", self.total_tools()));
        let prompt: u64 = self.agents.iter().filter_map(|a| a.prompt_tokens).sum();
        let completion: u64 = self.agents.iter().filter_map(|a| a.completion_tokens).sum();
        out.push_str(&format!(
            "  total tokens: {} in · {} out",
            prompt, completion
        ));
        let cost: Option<f64> = self
            .usage
            .iter()
            .filter_map(|u| u.cost_usd)
            .reduce(|a, b| a + b);
        if let Some(cost) = cost {
            out.push_str(&format!("\n  estimated cost: ${cost:.4}"));
        }
        out.push_str("\nper agent:");
        for agent in &self.agents {
            let prompt = agent
                .prompt_tokens
                .map_or_else(|| "?".to_string(), |t| t.to_string());
            let completion = agent
                .completion_tokens
                .map_or_else(|| "?".to_string(), |t| t.to_string());
            let latency = agent.latency_ms.map_or_else(
                || "n/a".to_string(),
                |ms| format!("{:.1}s", ms as f64 / 1000.0),
            );
            out.push_str(&format!(
                "\n  {}: model={} · emitted={} accepted={} refuted={} capped={} questions={} · rounds={} attempts={} · tools={} files-requested={} · tokens={}/{} · latency={}",
                agent.id,
                agent.model,
                agent.findings_raw,
                agent.findings_accepted,
                agent.findings_refuted,
                agent.findings_capped,
                agent.questions_raw,
                agent.rounds,
                agent.attempts,
                agent.tool_calls,
                agent.files_requested,
                prompt,
                completion,
                latency,
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentStats;

    fn sample_stats() -> ReviewStats {
        ReviewStats {
            scope_files: 1,
            scope_hunks: 1,
            scope_changed_lines: 2,
            considerations_emitted: 2,
            considerations_accepted: 1,
            considerations_refuted: 1,
            considerations_capped: 0,
            questions_raw: 1,
            pre_merge_input: 1,
            pre_merge_output: 1,
            synthesis_input: 1,
            synthesis_accepted: 1,
            synthesis_refuted: 0,
            dedup_input: 2,
            dedup_output: 1,
            questions_dropped_gate: 0,
            findings_final: 1,
            questions_final: 1,
            agents: vec![AgentStats {
                id: "correctness".to_owned(),
                model: "test-model".to_owned(),
                rounds: 1,
                attempts: 1,
                latency_ms: Some(1000),
                prompt_tokens: Some(1200),
                completion_tokens: Some(300),
                findings_accepted: 1,
                findings_raw: 3,
                findings_refuted: 1,
                ..AgentStats::default()
            }],
            usage: vec![ModelUsage {
                model: "test-model".to_owned(),
                agents: vec!["correctness".to_owned()],
                rounds: 1,
                attempts: 1,
                prompt_tokens: 1200,
                completion_tokens: 300,
                total_ms: 1000,
                tokens_per_second: None,
                cost_usd: Some(0.01),
            }],
        }
    }

    #[test]
    fn render_contains_funnel_lines() {
        let out = sample_stats().render();
        for line in [
            "taba: review statistics",
            "  scope: 1 file(s) · 1 hunk(s) · 2 changed line(s)",
            "  considerations emitted (specialists): 2",
            "  considerations confirmed (post-validation): 1",
            "  considerations refuted (demoted to question): 1",
            "  considerations capped (dropped by max_findings): 0",
            "  pre-merge: 1 in · 1 out · 0 merged",
            "  synthesizer: 1 in · 1 accepted · 0 refuted",
            "  deduplication: 2 in · 1 out · 1 removed",
            "  questions: 1 raw · 0 dropped by confidence gate · 1 final",
            "  final report: 1 finding(s) · 1 question(s)",
            "  tools executed: 0 total",
            "  total tokens: 1200 in · 300 out",
            "  estimated cost: $0.0100",
            "per agent:",
            "  correctness: model=test-model · emitted=3 accepted=1 refuted=1 capped=0 questions=0 · rounds=1 attempts=1 · tools=0 files-requested=0 · tokens=1200/300 · latency=1.0s",
        ] {
            assert!(
                out.lines().any(|l| l == line),
                "missing line: {line}\n{out}"
            );
        }
    }

    #[test]
    fn dedup_removed_saturates() {
        let mut stats = sample_stats();
        stats.dedup_input = 1;
        stats.dedup_output = 5;
        assert_eq!(stats.dedup_removed(), 0);
    }
}
