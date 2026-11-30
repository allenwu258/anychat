use serde::{Deserialize, Serialize};

pub const MAX_REASONING_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningKind {
    Thinking,
    Summary,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunReasoning {
    pub kind: ReasoningKind,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunOutputMeta {
    pub answer_started_at: Option<i64>,
    pub reasoning: Option<RunReasoning>,
}
