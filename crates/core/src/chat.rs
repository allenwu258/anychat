use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::GenerationParams;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    pub conversation_id: Uuid,
    pub body: String,
    pub version: i64,
    pub updated_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DraftUpdate {
    pub expected_version: i64,
    pub body: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantPreset {
    pub id: Uuid,
    pub name: String,
    pub system_prompt: String,
    pub default_model_id: Option<Uuid>,
    pub params: GenerationParams,
    pub version: i64,
    pub builtin: bool,
}

// PATCH distinguishes an omitted reference from an explicit null.
pub(crate) fn nullable_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<Uuid>>, D::Error> {
    Option::<Uuid>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PresetUpdate {
    pub expected_version: Option<i64>,
    pub name: Option<String>,
    pub system_prompt: Option<String>,
    #[serde(default, deserialize_with = "nullable_id")]
    pub default_model_id: Option<Option<Uuid>>,
    pub params: Option<GenerationParams>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationRouteUpdate {
    pub expected_version: i64,
    #[serde(default, deserialize_with = "nullable_id")]
    pub model_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "nullable_id")]
    pub preset_id: Option<Option<Uuid>>,
    pub title: Option<String>,
    #[serde(default, deserialize_with = "nullable_id")]
    pub folder_id: Option<Option<Uuid>>,
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
    pub system_prompt: Option<String>,
    pub params: Option<GenerationParams>,
    pub history_turn_limit: Option<u32>,
}

pub type ConversationRoute = crate::ConversationSummary;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatPreferences {
    pub version: i64,
    pub theme: String,
    pub send_shortcut: String,
    pub remote_enabled: bool,
    pub default_model_id: Option<Uuid>,
    pub updated_at: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatPreferencesUpdate {
    pub expected_version: i64,
    pub theme: Option<String>,
    pub send_shortcut: Option<String>,
}
