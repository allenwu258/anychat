use std::{io, pin::Pin};

use async_trait::async_trait;
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncRead;
use uuid::Uuid;

pub const BACKUP_FORMAT_VERSION: u32 = 3;
pub const BACKUP_MAX_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupCounts {
    pub providers: u64,
    pub models: u64,
    pub assistant_presets: u64,
    pub assistants: u64,
    pub migrated_folders: u64,
    pub migrated_root_conversations: u64,
    pub conversations: u64,
    pub drafts: u64,
    pub turns: u64,
    pub runs: u64,
    pub run_context_items: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct RestoreSession {
    pub id: Uuid,
    pub epoch: Uuid,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePreview {
    pub restore_id: Uuid,
    pub format_version: u32,
    pub counts: BackupCounts,
    pub workspace_data_version: u64,
    pub expires_at: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RestoreCommit {
    pub restore_id: Uuid,
    pub expected_workspace_data_version: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreResult {
    pub epoch: Uuid,
    pub data_version: u64,
    pub counts: BackupCounts,
}

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("the backup exceeds the byte limit")]
    TooLarge,
    #[error("invalid backup: {0}")]
    Invalid(String),
    #[error("unsupported backup format")]
    UnsupportedFormat,
    #[error("the restore preview expired or the workspace changed")]
    PreviewChanged,
    #[error("generation tasks are still active")]
    RunActive,
    #[error("the workspace is busy with another backup or restore")]
    Busy,
    #[error("the upload did not complete")]
    Upload,
    #[error("backup storage is unavailable: {0}")]
    Storage(String),
}

pub type BackupUpload = Pin<Box<dyn Stream<Item = io::Result<Vec<u8>>> + Send>>;

pub struct BackupDownload {
    pub length: u64,
    pub reader: Pin<Box<dyn AsyncRead + Send>>,
}

#[async_trait]
pub trait BackupService: Send + Sync {
    async fn export_backup(&self) -> Result<BackupDownload, BackupError>;
    async fn preview_restore(
        &self,
        session: RestoreSession,
        upload: BackupUpload,
    ) -> Result<RestorePreview, BackupError>;
    async fn commit_restore(
        &self,
        session: RestoreSession,
        command: RestoreCommit,
    ) -> Result<RestoreResult, BackupError>;
}
