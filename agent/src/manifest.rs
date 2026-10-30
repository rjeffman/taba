//! Run manifest: what ran, against what, with what results. API keys
//! are never recorded.

use serde::Serialize;

use crate::agents::AgentStats;

#[derive(Debug, Clone, Serialize)]
pub struct Manifest {
    pub agent: String,
    pub version: String,
    pub provider: ProviderSummary,
    pub agents: Vec<AgentStats>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderSummary {
    pub base_url: String,
    pub model: String,
    /// True when the API key env var was set; the key itself is never stored.
    pub api_key_used: bool,
}

impl Manifest {
    pub fn new(provider: ProviderSummary) -> Self {
        Self {
            agent: "reviewer".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            provider,
            agents: Vec::new(),
        }
    }

    pub fn record(&mut self, stats: AgentStats) {
        self.agents.push(stats);
    }

    pub fn render_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("manifest serializes")
    }
}
