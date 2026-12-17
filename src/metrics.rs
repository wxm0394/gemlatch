use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskMetrics {
    #[serde(default)]
    pub queue_wait_ms: u64,
    #[serde(default)]
    pub cdp_dispatch_wait_ms: u64,
    #[serde(default)]
    pub generation_ms: u64,
    #[serde(default)]
    pub mcp_tool_calls: u64,
    #[serde(default)]
    pub mcp_tool_time_ms: u64,
    #[serde(default)]
    pub acceptance_ms: u64,
    #[serde(default)]
    pub total_ms: u64,
}

impl TaskMetrics {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchMetrics {
    #[serde(default)]
    pub queue_wait_ms: u64,
    #[serde(default)]
    pub cdp_dispatch_wait_ms: u64,
    #[serde(default)]
    pub generation_ms: u64,
    #[serde(default)]
    pub mcp_tool_calls: u64,
    #[serde(default)]
    pub mcp_tool_time_ms: u64,
    #[serde(default)]
    pub acceptance_ms: u64,
    #[serde(default)]
    pub task_total_ms: u64,
    #[serde(default)]
    pub wall_total_ms: u64,
}

impl BatchMetrics {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

impl BatchMetrics {
    pub fn add(&mut self, metrics: &TaskMetrics) {
        self.queue_wait_ms = self.queue_wait_ms.saturating_add(metrics.queue_wait_ms);
        self.cdp_dispatch_wait_ms = self
            .cdp_dispatch_wait_ms
            .saturating_add(metrics.cdp_dispatch_wait_ms);
        self.generation_ms = self.generation_ms.saturating_add(metrics.generation_ms);
        self.mcp_tool_calls = self.mcp_tool_calls.saturating_add(metrics.mcp_tool_calls);
        self.mcp_tool_time_ms = self
            .mcp_tool_time_ms
            .saturating_add(metrics.mcp_tool_time_ms);
        self.acceptance_ms = self.acceptance_ms.saturating_add(metrics.acceptance_ms);
        self.task_total_ms = self.task_total_ms.saturating_add(metrics.total_ms);
    }
}
