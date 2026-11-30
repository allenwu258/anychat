use std::pin::Pin;

use async_trait::async_trait;
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Page, WorkspaceError};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SearchQuery {
    pub q: String,
    pub scope: Option<String>,
    pub folder_id: Option<Uuid>,
    pub recursive: Option<bool>,
    pub archived: Option<bool>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub kind: String,
    pub conversation_id: Uuid,
    pub conversation_title: String,
    pub turn_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub snippet: String,
    pub highlights: Vec<Highlight>,
}

#[derive(Debug, Serialize)]
pub struct Highlight {
    pub start: usize,
    pub end: usize,
}

pub type MarkdownStream = Pin<Box<dyn Stream<Item = Result<String, WorkspaceError>> + Send>>;

pub struct MarkdownExport {
    pub filename: String,
    pub stream: MarkdownStream,
}

#[async_trait]
pub trait SearchService: Send + Sync {
    async fn search(&self, query: SearchQuery) -> Result<Page<SearchHit>, WorkspaceError>;
    async fn export_markdown(&self, id: Uuid) -> Result<MarkdownExport, WorkspaceError>;
}
