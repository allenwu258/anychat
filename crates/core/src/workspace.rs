use crate::{chat::nullable_id, ConversationSummary, ConversationTurn};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AssistantSummary {
    pub id: Uuid,
    pub name: String,
    pub model_id: Option<Uuid>,
    pub model_revision: i64,
    pub version: i64,
    pub is_default: bool,
    pub legacy_path: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Assistant {
    #[serde(flatten)]
    pub summary: AssistantSummary,
    pub system_prompt: String,
    pub params: crate::GenerationParams,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssistantCreate {
    pub name: String,
    pub system_prompt: Option<String>,
    #[serde(default, deserialize_with = "nullable_id")]
    pub model_id: Option<Option<Uuid>>,
    pub preset_id: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssistantUpdate {
    pub expected_version: i64,
    pub name: Option<String>,
    pub system_prompt: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssistantModelUpdate {
    pub expected_model_revision: i64,
    pub model_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationListQuery {
    pub assistant_id: Option<Uuid>,
    pub archived: Option<bool>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T = ConversationSummary> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PageQuery {
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TurnListQuery {
    pub cursor: Option<String>,
    pub limit: Option<usize>,
    pub around_turn_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnPage {
    #[serde(flatten)]
    pub page: Page<ConversationTurn>,
    pub target_turn_id: Option<Uuid>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationCreate {
    pub title: Option<String>,
    pub client_request_id: Option<Uuid>,
}
