use anychat_core::{ReasoningKind, RunOutputMeta, RunReasoning, MAX_REASONING_BYTES};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredReasoning {
    pub text: String,
    pub kind: ReasoningKind,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub answer_started_at: Option<i64>,
    pub truncated: bool,
}

impl StoredReasoning {
    pub fn metadata(&self, full: bool) -> RunReasoning {
        RunReasoning {
            kind: self.kind,
            started_at: self.started_at,
            ended_at: self.ended_at,
            truncated: self.truncated,
            text: full.then(|| self.text.clone()),
        }
    }

    pub fn is_valid(&self) -> bool {
        !self.text.trim().is_empty()
            && self.text.len() <= MAX_REASONING_BYTES
            && self.started_at >= 0
            && self.ended_at.is_none_or(|end| end >= self.started_at)
            && self.answer_started_at.is_none_or(|start| start >= 0)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ActiveOutput {
    pub text: String,
    pub reasoning: Option<StoredReasoning>,
    pub first_fragment_at: Option<i64>,
    pub answer_started_at: Option<i64>,
    pub revision: i64,
    pub saved_revision: i64,
    pub reasoning_saved: bool,
    pub response_observed: bool,
}

impl ActiveOutput {
    pub fn metadata(&self, full: bool) -> RunOutputMeta {
        RunOutputMeta {
            answer_started_at: self.answer_started_at,
            reasoning: self
                .reasoning
                .as_ref()
                .map(|reasoning| reasoning.metadata(full)),
        }
    }

    pub fn append_reasoning(&mut self, kind: ReasoningKind, text: &str, now: i64) -> String {
        if self.reasoning.is_none() && text.trim().is_empty() {
            return String::new();
        }
        let reasoning = self.reasoning.get_or_insert_with(|| StoredReasoning {
            text: String::new(),
            kind,
            started_at: now,
            ended_at: None,
            answer_started_at: self.answer_started_at,
            truncated: false,
        });
        if reasoning.truncated {
            return String::new();
        }
        let available = MAX_REASONING_BYTES - reasoning.text.len();
        let text = if reasoning.text.is_empty() && text.len() > available {
            text.trim_start()
        } else {
            text
        };
        let end = text.floor_char_boundary(available.min(text.len()));
        let delta = &text[..end];
        reasoning.text.push_str(delta);
        reasoning.truncated = end < text.len();
        delta.to_owned()
    }
}
