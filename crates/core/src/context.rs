use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{RunError, RunUsage};

const DEFAULT_SHARED_WINDOW: u32 = 4096;
pub const DEFAULT_OUTPUT_TOKENS: u32 = 1024;
const REQUEST_OVERHEAD: u32 = 32;
const MESSAGE_OVERHEAD: u32 = 8;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GenerationParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
}

impl GenerationParams {
    pub fn is_valid(self) -> bool {
        self.max_output_tokens
            .is_none_or(|limit| (1..=65536).contains(&limit))
            && self
                .temperature
                .is_none_or(|value| (0.0..=2.0).contains(&value))
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
pub struct ModelTokenLimits {
    pub shared: Option<u32>,
    pub input: Option<u32>,
    pub output: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ContextItem {
    pub position: usize,
    pub source_turn_id: Uuid,
    pub source_run_id: Uuid,
}

pub struct ContextCandidate {
    pub turn_id: Uuid,
    pub answer_id: Uuid,
    pub user_bytes: u32,
    pub answer_bytes: u32,
}

pub struct ContextHistory {
    pub newest_first: Vec<ContextCandidate>,
    pub eligible_count: usize,
    pub preceding_turns: usize,
    pub turn_limit: usize,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ContextOmissions {
    pub without_successful_answer: usize,
    pub history_limit: usize,
    pub input_budget: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ContextBudget {
    pub input_limit_tokens: Option<u32>,
    pub reserved_output_tokens: u32,
    pub estimated_input_tokens: u32,
    pub history_turn_limit: usize,
    pub input_limit_source: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ContextPlan {
    pub schema_version: u32,
    pub policy_version: u32,
    pub projection_version: u32,
    pub estimator: String,
    pub selected_turns: usize,
    pub params: GenerationParams,
    pub budget: ContextBudget,
    pub omitted: ContextOmissions,
}

pub fn plan_context(
    system: &str,
    current: &str,
    history: &ContextHistory,
    limits: ModelTokenLimits,
    params: GenerationParams,
) -> Result<(ContextPlan, Vec<ContextItem>), RunError> {
    let default_reservation = DEFAULT_OUTPUT_TOKENS
        .min(limits.output.unwrap_or(DEFAULT_OUTPUT_TOKENS))
        .min(
            limits
                .shared
                .map_or(DEFAULT_OUTPUT_TOKENS, |window| (window / 4).max(1)),
        );
    let reserved_output_tokens = params.max_output_tokens.unwrap_or(default_reservation);
    if params.max_output_tokens.is_some_and(|requested| {
        requested == 0
            || limits.output.is_some_and(|limit| requested > limit)
            || limits.shared.is_some_and(|window| requested >= window)
    }) {
        return Err(RunError::OutputBudgetInvalid);
    }
    let (limit, source) = match (limits.input, limits.shared) {
        (Some(input), Some(shared)) => (
            input.min(shared.saturating_sub(reserved_output_tokens)),
            "model_catalog",
        ),
        (Some(input), None) => (input, "model_catalog"),
        (None, Some(shared)) => (
            shared.saturating_sub(reserved_output_tokens),
            "model_catalog",
        ),
        // An explicit output cap above the default reserve is only used to
        // tighten the input budget when the model's shared window is known.
        (None, None) => (
            DEFAULT_SHARED_WINDOW - reserved_output_tokens.min(DEFAULT_OUTPUT_TOKENS),
            "local_fallback",
        ),
    };
    let mut estimated = REQUEST_OVERHEAD.saturating_add(message_cost(current.len() as u32));
    if !system.is_empty() {
        estimated = estimated.saturating_add(message_cost(system.len() as u32));
    }
    if estimated > limit {
        return Err(RunError::ContextTooLarge);
    }
    let mut retained = Vec::new();
    for pair in history.newest_first.iter().take(history.turn_limit) {
        let next = estimated
            .saturating_add(message_cost(pair.user_bytes))
            .saturating_add(message_cost(pair.answer_bytes));
        if next > limit {
            break;
        }
        estimated = next;
        retained.push(pair);
    }
    let within_turn_limit = history.eligible_count.min(history.turn_limit);
    let omitted = ContextOmissions {
        without_successful_answer: history
            .preceding_turns
            .saturating_sub(history.eligible_count),
        history_limit: history.eligible_count - within_turn_limit,
        input_budget: within_turn_limit.saturating_sub(retained.len()),
    };
    let selected_turns = retained.len();
    let items = retained
        .into_iter()
        .rev()
        .enumerate()
        .map(|(position, pair)| ContextItem {
            position,
            source_turn_id: pair.turn_id,
            source_run_id: pair.answer_id,
        })
        .collect();
    Ok((
        ContextPlan {
            schema_version: 2,
            policy_version: 3,
            projection_version: 1,
            estimator: "utf8_bytes_v1".into(),
            selected_turns,
            params,
            budget: ContextBudget {
                input_limit_tokens: Some(limit),
                reserved_output_tokens,
                estimated_input_tokens: estimated,
                history_turn_limit: history.turn_limit,
                input_limit_source: source.into(),
            },
            omitted,
        },
        items,
    ))
}

fn message_cost(bytes: u32) -> u32 {
    bytes.saturating_add(MESSAGE_OVERHEAD)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnswerSelection {
    pub expected_conversation_version: i64,
    pub selected_run_id: Uuid,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectedAnswer {
    pub turn_id: Uuid,
    pub selected_run_id: Uuid,
    pub conversation_version: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunContext {
    pub run_id: Uuid,
    pub current_turn_id: Uuid,
    pub items: Vec<ContextItem>,
    pub system_prompt: String,
    #[serde(flatten)]
    pub plan: Option<ContextPlan>,
    pub dispatch_state: String,
    pub usage: Option<RunUsage>,
    pub legacy: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationContext {
    pub id: Uuid,
    pub version: i64,
    pub system_prompt: String,
    pub history_turn_limit: u32,
    pub params: GenerationParams,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationContextUpdate {
    pub expected_version: i64,
    pub system_prompt: Option<String>,
    pub history_turn_limit: Option<u32>,
    pub params: Option<GenerationParams>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(answer_bytes: u32) -> ContextCandidate {
        ContextCandidate {
            turn_id: Uuid::new_v4(),
            answer_id: Uuid::new_v4(),
            user_bytes: 8,
            answer_bytes,
        }
    }

    #[test]
    fn plan_keeps_newest_complete_pairs_and_reports_each_omission_reason() {
        let history = ContextHistory {
            newest_first: vec![candidate(12), candidate(12), candidate(400), candidate(8)],
            eligible_count: 5,
            preceding_turns: 7,
            turn_limit: 4,
        };
        let (plan, retained) = plan_context(
            "指令",
            "继续",
            &history,
            ModelTokenLimits {
                input: Some(200),
                output: Some(80),
                shared: None,
            },
            GenerationParams::default(),
        )
        .unwrap();
        assert_eq!(
            retained
                .iter()
                .map(|item| item.source_run_id)
                .collect::<Vec<_>>(),
            vec![
                history.newest_first[1].answer_id,
                history.newest_first[0].answer_id
            ]
        );
        assert_eq!(plan.budget.reserved_output_tokens, 80);
        assert_eq!(plan.params.max_output_tokens, None);
        assert_eq!(
            plan.omitted,
            ContextOmissions {
                without_successful_answer: 2,
                history_limit: 1,
                input_budget: 2
            }
        );
    }

    #[test]
    fn required_text_over_budget_is_rejected_even_without_history() {
        let history = ContextHistory {
            newest_first: Vec::new(),
            eligible_count: 0,
            preceding_turns: 0,
            turn_limit: 32,
        };
        assert!(matches!(
            plan_context(
                "系统指令",
                &"中文".repeat(550),
                &history,
                ModelTokenLimits::default(),
                GenerationParams::default()
            ),
            Err(RunError::ContextTooLarge)
        ));
    }

    #[test]
    fn fallback_input_budget_and_requested_output_limit_are_independent() {
        let history = ContextHistory {
            newest_first: vec![candidate(20_000), candidate(30_000)],
            eligible_count: 2,
            preceding_turns: 2,
            turn_limit: 32,
        };
        let (plan, items) = plan_context(
            "",
            "继续",
            &history,
            ModelTokenLimits::default(),
            GenerationParams {
                max_output_tokens: Some(8192),
                temperature: None,
            },
        )
        .unwrap();
        assert!(items.is_empty());
        assert_eq!(plan.budget.input_limit_tokens, Some(3072));
        assert_eq!(plan.budget.reserved_output_tokens, 8192);
        assert_eq!(plan.params.max_output_tokens, Some(8192));
        assert_eq!(plan.omitted.input_budget, 2);
    }
}
