use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anychat_core::{
    ActiveRun, ConversationSummary, ConversationTurn, RunError, RunEvent, RunEventKind, RunRequest,
    RunService, RunSnapshot, RunUsage,
};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::providers::{
    invoke_provider_for_run, load_run_call, prepare_run_call, revalidate_run_call,
};
use crate::{
    unix_time_millis, Infrastructure, RunCancellation, MAX_ACTIVE_RUNS, MAX_RUN_TEXT_BYTES,
    RUN_EVENT_CAPACITY,
};

#[async_trait]
impl RunService for Infrastructure {
    async fn data_version(&self) -> Result<u64, RunError> {
        let version =
            sqlx::query_scalar::<_, i64>("SELECT data_version FROM workspaces WHERE singleton = 1")
                .fetch_one(&self.pool)
                .await
                .map_err(run_storage_error)?;
        u64::try_from(version).map_err(|error| RunError::Storage(error.to_string()))
    }

    async fn list_conversations(&self) -> Result<Vec<ConversationSummary>, RunError> {
        let rows = sqlx::query(
            "SELECT c.id, c.title, c.version, c.created_at, c.updated_at, r.id, r.state, r.revision FROM conversations c LEFT JOIN runs r ON r.id = (SELECT active.id FROM runs active WHERE active.conversation_id = c.id AND active.state IN ('queued', 'running') LIMIT 1) WHERE c.workspace_id = ? AND c.archived_at IS NULL ORDER BY c.last_activity_at DESC, c.id DESC",
        )
        .bind(self.workspace_info().id.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(run_storage_error)?;
        rows.into_iter()
            .map(|row| {
                let active_id: Option<String> = row.try_get(5).map_err(run_storage_error)?;
                let active_state: Option<String> = row.try_get(6).map_err(run_storage_error)?;
                let active_revision: Option<i64> = row.try_get(7).map_err(run_storage_error)?;
                let active_run = match (active_id, active_state, active_revision) {
                    (Some(id), Some(state), Some(revision)) => Some(ActiveRun {
                        run_id: Uuid::parse_str(&id)
                            .map_err(|error| RunError::Storage(error.to_string()))?,
                        state,
                        revision,
                    }),
                    _ => None,
                };
                Ok(ConversationSummary {
                    id: Uuid::parse_str(&row.try_get::<String, _>(0).map_err(run_storage_error)?)
                        .map_err(|error| RunError::Storage(error.to_string()))?,
                    title: row.try_get(1).map_err(run_storage_error)?,
                    version: row.try_get(2).map_err(run_storage_error)?,
                    created_at: row.try_get(3).map_err(run_storage_error)?,
                    updated_at: row.try_get(4).map_err(run_storage_error)?,
                    active_run,
                })
            })
            .collect()
    }

    async fn list_turns(&self, conversation_id: Uuid) -> Result<Vec<ConversationTurn>, RunError> {
        let owns_conversation = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM conversations WHERE id = ? AND workspace_id = ?",
        )
        .bind(conversation_id.to_string())
        .bind(self.workspace_info().id.to_string())
        .fetch_one(&self.pool)
        .await
        .map_err(run_storage_error)?;
        if owns_conversation == 0 {
            return Err(RunError::NotFound);
        }
        let rows = sqlx::query("SELECT t.id, t.turn_no, t.user_text, t.selected_run_id, r.id, r.turn_id, r.conversation_id, r.attempt_no, r.state, r.dispatch_state, r.revision, r.body, r.error_code, r.created_at, r.started_at, r.finished_at, r.finish_reason, r.usage_json FROM turns t LEFT JOIN runs r ON r.turn_id = t.id WHERE t.conversation_id = ? ORDER BY t.turn_no, r.attempt_no")
            .bind(conversation_id.to_string())
            .fetch_all(&self.pool)
            .await
            .map_err(run_storage_error)?;
        let mut turns = Vec::<ConversationTurn>::new();
        for row in rows {
            let turn_id = Uuid::parse_str(&row.try_get::<String, _>(0).map_err(run_storage_error)?)
                .map_err(|error| RunError::Storage(error.to_string()))?;
            if turns.last().is_none_or(|turn| turn.id != turn_id) {
                let selected_run_id: Option<String> = row.try_get(3).map_err(run_storage_error)?;
                turns.push(ConversationTurn {
                    id: turn_id,
                    turn_no: row.try_get(1).map_err(run_storage_error)?,
                    user_text: row.try_get(2).map_err(run_storage_error)?,
                    selected_run_id: selected_run_id
                        .map(|id| Uuid::parse_str(&id))
                        .transpose()
                        .map_err(|error| RunError::Storage(error.to_string()))?,
                    runs: Vec::new(),
                });
            }
            let Some(run_id) = row
                .try_get::<Option<String>, _>(4)
                .map_err(run_storage_error)?
            else {
                continue;
            };
            let run_id =
                Uuid::parse_str(&run_id).map_err(|error| RunError::Storage(error.to_string()))?;
            let body: Option<String> = row.try_get(11).map_err(run_storage_error)?;
            turns
                .last_mut()
                .expect("the turn row was added above")
                .runs
                .push(RunSnapshot {
                    run_id,
                    turn_id: Uuid::parse_str(
                        &row.try_get::<String, _>(5).map_err(run_storage_error)?,
                    )
                    .map_err(|error| RunError::Storage(error.to_string()))?,
                    conversation_id: Uuid::parse_str(
                        &row.try_get::<String, _>(6).map_err(run_storage_error)?,
                    )
                    .map_err(|error| RunError::Storage(error.to_string()))?,
                    attempt_no: row.try_get(7).map_err(run_storage_error)?,
                    state: row.try_get(8).map_err(run_storage_error)?,
                    dispatch_state: row.try_get(9).map_err(run_storage_error)?,
                    revision: row.try_get(10).map_err(run_storage_error)?,
                    text: body.unwrap_or_default(),
                    error_code: row.try_get(12).map_err(run_storage_error)?,
                    finish_reason: row.try_get(16).map_err(run_storage_error)?,
                    usage: read_run_usage(&row).map_err(run_storage_error)?,
                    created_at: row.try_get(13).map_err(run_storage_error)?,
                    started_at: row.try_get(14).map_err(run_storage_error)?,
                    finished_at: row.try_get(15).map_err(run_storage_error)?,
                });
        }
        Ok(turns)
    }

    async fn create_conversation(&self) -> Result<ConversationSummary, RunError> {
        let id = Uuid::new_v4();
        let now = unix_time_millis().map_err(|error| RunError::Storage(error.to_string()))?;
        let mut transaction = self.begin_write().await.map_err(run_storage_error)?;
        sqlx::query("INSERT INTO conversations (id, workspace_id, title, created_at, updated_at, last_activity_at) VALUES (?, ?, '新对话', ?, ?, ?)")
            .bind(id.to_string())
            .bind(self.workspace_info().id.to_string())
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        sqlx::query("INSERT INTO search_documents (conversation_id, kind, normalized_text, activity_at) VALUES (?, 'title', '新对话', ?)")
            .bind(id.to_string())
            .bind(now)
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        sqlx::query("UPDATE workspaces SET data_version = data_version + 1 WHERE singleton = 1")
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        transaction.commit().await.map_err(run_storage_error)?;
        Ok(ConversationSummary {
            id,
            title: "新对话".into(),
            version: 1,
            created_at: now,
            updated_at: now,
            active_run: None,
        })
    }

    async fn accept_run(
        &self,
        conversation_id: Uuid,
        request: RunRequest,
    ) -> Result<RunSnapshot, RunError> {
        if request.text.trim().is_empty()
            || request.text.len() > MAX_RUN_TEXT_BYTES
            || request.kind != "send"
            || request.expected_conversation_version < 1
            || request
                .expected_provider_revision
                .is_some_and(|version| version < 0)
            || request
                .expected_model_route_revision
                .is_some_and(|version| version < 0)
            || request.draft_version.is_some_and(|version| version < 0)
        {
            return Err(RunError::InvalidRequest);
        }
        let request_digest = request_digest(&request);
        let mut transaction = self.begin_write().await.map_err(run_storage_error)?;
        let prior = sqlx::query_as::<_, (String, String)>(
            "SELECT id, request_digest FROM runs WHERE conversation_id = ? AND client_request_id = ?",
        )
        .bind(conversation_id.to_string())
        .bind(request.client_request_id.to_string())
        .fetch_optional(transaction.connection())
        .await
        .map_err(run_storage_error)?;
        if let Some((run_id, prior_digest)) = prior {
            transaction.commit().await.map_err(run_storage_error)?;
            if prior_digest != request_digest {
                return Err(RunError::IdempotencyConflict);
            }
            let run_id =
                Uuid::parse_str(&run_id).map_err(|error| RunError::Storage(error.to_string()))?;
            return self.get_run(run_id).await;
        }

        let conversation = sqlx::query_as::<_, (i64, i64, Option<i64>, String, String)>(
            "SELECT version, next_turn_no, archived_at, system_prompt, title_source FROM conversations WHERE id = ? AND workspace_id = ?",
        )
        .bind(conversation_id.to_string())
        .bind(self.workspace_info().id.to_string())
        .fetch_optional(transaction.connection())
        .await
        .map_err(run_storage_error)?
        .ok_or(RunError::NotFound)?;
        if conversation.2.is_some() {
            return Err(RunError::NotFound);
        }
        if conversation.0 != request.expected_conversation_version {
            return Err(RunError::VersionConflict);
        }
        let active_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM runs WHERE state IN ('queued', 'running')",
        )
        .fetch_one(transaction.connection())
        .await
        .map_err(run_storage_error)?;
        if active_count >= MAX_ACTIVE_RUNS {
            return Err(RunError::RunLimitReached);
        }
        let conversation_has_active = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM runs WHERE conversation_id = ? AND state IN ('queued', 'running')",
        )
        .bind(conversation_id.to_string())
        .fetch_one(transaction.connection())
        .await
        .map_err(run_storage_error)?;
        if conversation_has_active > 0 {
            return Err(RunError::RunActive);
        }

        let prepared_call = prepare_run_call(
            transaction.connection(),
            self.workspace_info().id,
            request.model_id,
            request.expected_provider_revision,
            request.expected_model_route_revision,
        )
        .await
        .map_err(map_provider_run_error)?;
        let prepared_call_json = match &prepared_call {
            Some(call) => serde_json::to_string(call)
                .map_err(|error| RunError::Storage(error.to_string()))?,
            None => "{\"schemaVersion\":1,\"providerName\":\"AnyChat 模拟 Provider\",\"modelName\":\"模拟助手\",\"upstreamModelId\":\"anychat-mock\",\"protocol\":\"mock\",\"safeTarget\":\"local://mock\",\"providerRevision\":1,\"modelRouteRevision\":1,\"adapterVersion\":1}".into(),
        };
        let model_id = prepared_call.as_ref().map(|call| call.model_id.clone());
        let provider_id = prepared_call.as_ref().map(|call| call.provider_id.clone());

        let run_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let now = unix_time_millis().map_err(|error| RunError::Storage(error.to_string()))?;
        sqlx::query("INSERT INTO turns (id, conversation_id, turn_no, user_text, created_at) VALUES (?, ?, ?, ?, ?)")
            .bind(turn_id.to_string())
            .bind(conversation_id.to_string())
            .bind(conversation.1)
            .bind(&request.text)
            .bind(now)
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        sqlx::query("INSERT INTO runs (id, conversation_id, turn_id, attempt_no, client_request_id, request_kind, request_digest, state, dispatch_state, revision, model_id, provider_id, prepared_call_json, system_prompt, input_plan_json, created_at, updated_at) VALUES (?, ?, ?, 1, ?, 'send', ?, 'queued', 'not_attempted', 0, ?, ?, ?, ?, '{\"schemaVersion\":1,\"policyVersion\":1,\"projectionVersion\":1,\"estimator\":\"mock\",\"inputLimitTokens\":4096,\"estimatedInputTokens\":0,\"reservedOutputTokens\":1024,\"historyTurnLimit\":0,\"omitted\":{}}', ?, ?)")
            .bind(run_id.to_string())
            .bind(conversation_id.to_string())
            .bind(turn_id.to_string())
            .bind(request.client_request_id.to_string())
            .bind(request_digest)
            .bind(model_id)
            .bind(provider_id)
            .bind(prepared_call_json)
            .bind(&conversation.3)
            .bind(now)
            .bind(now)
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        sqlx::query("INSERT INTO search_documents (conversation_id, turn_id, kind, normalized_text, activity_at) VALUES (?, ?, 'user', ?, ?)")
            .bind(conversation_id.to_string())
            .bind(turn_id.to_string())
            .bind(request.text.to_lowercase())
            .bind(now)
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        sqlx::query("UPDATE conversations SET next_turn_no = next_turn_no + 1, version = version + 1, updated_at = ?, last_activity_at = ? WHERE id = ? AND version = ?")
            .bind(now)
            .bind(now)
            .bind(conversation_id.to_string())
            .bind(request.expected_conversation_version)
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        if conversation.4 == "placeholder" {
            let title = request.text.trim().chars().take(72).collect::<String>();
            sqlx::query("UPDATE conversations SET title = ?, title_source = 'first_message' WHERE id = ? AND title_source = 'placeholder'")
                .bind(&title)
                .bind(conversation_id.to_string())
                .execute(transaction.connection())
                .await
                .map_err(run_storage_error)?;
            sqlx::query("UPDATE search_documents SET normalized_text = ?, activity_at = ? WHERE conversation_id = ? AND kind = 'title'")
                .bind(title.to_lowercase())
                .bind(now)
                .bind(conversation_id.to_string())
                .execute(transaction.connection())
                .await
                .map_err(run_storage_error)?;
        }
        if let Some(draft_version) = request.draft_version {
            sqlx::query("DELETE FROM drafts WHERE conversation_id = ? AND version = ?")
                .bind(conversation_id.to_string())
                .bind(draft_version)
                .execute(transaction.connection())
                .await
                .map_err(run_storage_error)?;
        }
        sqlx::query("UPDATE workspaces SET data_version = data_version + 1 WHERE singleton = 1")
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        self.run_sender(run_id);
        self.run_cancellations
            .lock()
            .expect("run cancellation registry is available")
            .insert(
                run_id,
                RunCancellation {
                    token: CancellationToken::new(),
                    stopped_by_user: std::sync::Arc::new(AtomicBool::new(false)),
                },
            );
        if let Err(error) = transaction.commit().await {
            self.run_events
                .lock()
                .expect("run event registry is available")
                .remove(&run_id);
            self.run_cancellations
                .lock()
                .expect("run cancellation registry is available")
                .remove(&run_id);
            return Err(run_storage_error(error));
        }
        let infrastructure = self.clone();
        tokio::spawn(async move {
            infrastructure.execute_run(run_id).await;
        });
        self.get_run(run_id).await
    }

    async fn get_run(&self, run_id: Uuid) -> Result<RunSnapshot, RunError> {
        self.get_run_snapshot(run_id).await
    }

    async fn get_run_by_request(
        &self,
        conversation_id: Uuid,
        client_request_id: Uuid,
    ) -> Result<RunSnapshot, RunError> {
        let run_id = sqlx::query_scalar::<_, String>(
            "SELECT id FROM runs WHERE conversation_id = ? AND client_request_id = ?",
        )
        .bind(conversation_id.to_string())
        .bind(client_request_id.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(run_storage_error)?
        .ok_or(RunError::NotFound)?;
        let run_id =
            Uuid::parse_str(&run_id).map_err(|error| RunError::Storage(error.to_string()))?;
        self.get_run(run_id).await
    }

    async fn stop_run(&self, run_id: Uuid) -> Result<RunSnapshot, RunError> {
        let current = self.get_run(run_id).await?;
        if is_terminal(&current.state) {
            return Ok(current);
        }
        let control = self
            .run_cancellations
            .lock()
            .expect("run cancellation registry is available")
            .get(&run_id)
            .cloned()
            .ok_or(RunError::Storage(
                "active run has no cancellation control".into(),
            ))?;
        control.stopped_by_user.store(true, Ordering::Release);
        control.token.cancel();
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                let snapshot = self.get_run(run_id).await?;
                if is_terminal(&snapshot.state) {
                    return Ok(snapshot);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| RunError::Storage("run did not reach a terminal state after stop".into()))?
    }

    fn subscribe(&self, run_id: Uuid) -> Option<broadcast::Receiver<RunEvent>> {
        self.run_events
            .lock()
            .ok()?
            .get(&run_id)
            .map(broadcast::Sender::subscribe)
    }
}

impl Infrastructure {
    pub(crate) async fn recover_interrupted_runs(&self) -> Result<(), crate::InfrastructureError> {
        let run_ids = sqlx::query_scalar::<_, String>(
            "SELECT id FROM runs WHERE state IN ('queued', 'running') ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        for run_id in run_ids {
            let mut transaction = self.begin_write().await?;
            let chunks = sqlx::query_scalar::<_, String>(
                "SELECT text_delta FROM run_chunks WHERE run_id = ? ORDER BY revision",
            )
            .bind(&run_id)
            .fetch_all(transaction.connection())
            .await?;
            let body = chunks.concat();
            let now = unix_time_millis()?;
            sqlx::query("UPDATE runs SET state = 'interrupted', body = ?, revision = revision + 1, updated_at = ?, finished_at = ? WHERE id = ? AND state IN ('queued', 'running')")
                .bind(body)
                .bind(now)
                .bind(now)
                .bind(&run_id)
                .execute(transaction.connection())
                .await?;
            sqlx::query("DELETE FROM run_chunks WHERE run_id = ?")
                .bind(run_id)
                .execute(transaction.connection())
                .await?;
            transaction.commit().await?;
        }
        Ok(())
    }

    pub async fn shutdown_runs(&self) {
        let controls: Vec<RunCancellation> = self
            .run_cancellations
            .lock()
            .map(|controls| controls.values().cloned().collect())
            .unwrap_or_default();
        for control in controls {
            control.token.cancel();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let active = sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM runs WHERE state IN ('queued', 'running')",
            )
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);
            if active == 0 || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = self.recover_interrupted_runs().await;
    }

    fn run_sender(&self, run_id: Uuid) -> broadcast::Sender<RunEvent> {
        let mut events = self
            .run_events
            .lock()
            .expect("run event registry is available");
        events
            .entry(run_id)
            .or_insert_with(|| broadcast::channel(RUN_EVENT_CAPACITY).0)
            .clone()
    }

    fn publish_run_event(&self, event: RunEvent) {
        if let Some(sender) = self
            .run_events
            .lock()
            .ok()
            .and_then(|events| events.get(&event.run_id).cloned())
        {
            let _ = sender.send(event);
        }
    }

    async fn execute_run(&self, run_id: Uuid) {
        let control = self
            .run_cancellations
            .lock()
            .expect("run cancellation registry is available")
            .get(&run_id)
            .cloned();
        let Some(control) = control else { return };
        let provider_call = match load_run_call(self, run_id).await {
            Ok(call) => call,
            Err(_) => {
                let _ = self
                    .finish_run(run_id, "failed", None, Some("PREPARED_CALL_INVALID"))
                    .await;
                return;
            }
        };
        if let Some((call, _, _)) = provider_call.as_ref() {
            if revalidate_run_call(self, call).await.is_err() {
                let _ = self
                    .finish_run(
                        run_id,
                        "failed",
                        None,
                        Some("PROVIDER_CONFIGURATION_CHANGED"),
                    )
                    .await;
                return;
            }
        }
        if self.start_run(run_id).await.is_err() {
            return;
        }
        let execution = self.run_execution_input(run_id).await;
        let Ok(Some((system_prompt, input, revision))) = execution else {
            return;
        };
        if let Some((call, _, _)) = provider_call {
            match invoke_provider_for_run(
                self,
                &call,
                &system_prompt,
                &input,
                &control.token,
                revision,
                run_id,
            )
            .await
            {
                Ok(completion) => {
                    let _ = self
                        .finish_run(run_id, "succeeded", Some(completion), None)
                        .await;
                }
                Err("CANCELLED") if control.stopped_by_user.load(Ordering::Acquire) => {
                    let _ = self.finish_run(run_id, "stopped", None, None).await;
                }
                Err("CANCELLED") => {
                    let _ = self
                        .finish_run(
                            run_id,
                            "failed",
                            None,
                            Some("PROVIDER_CONFIGURATION_CHANGED"),
                        )
                        .await;
                }
                Err(code) => {
                    let _ = self.finish_run(run_id, "failed", None, Some(code)).await;
                }
            }
            return;
        }
        let response = format!(
            "这是 AnyChat 模拟助手的回复。我收到了你的问题：\n\n{}\n\n这是本地模拟生成结果，用于验证任务持久化、停止和实时观察流程。",
            input
        );
        let mut current_revision = revision;
        for chunk in response.chars().collect::<Vec<_>>().chunks(12) {
            if control.token.is_cancelled() {
                let state = if control.stopped_by_user.load(Ordering::Acquire) {
                    "stopped"
                } else {
                    "interrupted"
                };
                let _ = self.finish_run(run_id, state, None, None).await;
                return;
            }
            let text_delta: String = chunk.iter().collect();
            match self
                .append_run_chunk(run_id, current_revision, &text_delta)
                .await
            {
                Ok(Some(next_revision)) => current_revision = next_revision,
                _ => return,
            }
            tokio::select! {
                _ = control.token.cancelled() => {},
                _ = tokio::time::sleep(Duration::from_millis(55)) => {},
            }
        }
        if control.token.is_cancelled() {
            let state = if control.stopped_by_user.load(Ordering::Acquire) {
                "stopped"
            } else {
                "interrupted"
            };
            let _ = self.finish_run(run_id, state, None, None).await;
        } else {
            let _ = self
                .finish_run(run_id, "succeeded", Some(("stop", None)), None)
                .await;
        }
    }

    async fn start_run(&self, run_id: Uuid) -> Result<(), RunError> {
        let mut transaction = self.begin_write().await.map_err(run_storage_error)?;
        let Some((state, revision)) =
            sqlx::query_as::<_, (String, i64)>("SELECT state, revision FROM runs WHERE id = ?")
                .bind(run_id.to_string())
                .fetch_optional(transaction.connection())
                .await
                .map_err(run_storage_error)?
        else {
            return Err(RunError::NotFound);
        };
        if state != "queued" {
            transaction.commit().await.map_err(run_storage_error)?;
            return Ok(());
        }
        let next_revision = revision + 1;
        let now = unix_time_millis().map_err(|error| RunError::Storage(error.to_string()))?;
        sqlx::query("UPDATE runs SET state = 'running', dispatch_state = 'attempted', revision = ?, started_at = ?, updated_at = ? WHERE id = ? AND state = 'queued'")
            .bind(next_revision)
            .bind(now)
            .bind(now)
            .bind(run_id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        transaction.commit().await.map_err(run_storage_error)?;
        self.publish_run_event(RunEvent {
            epoch: self.workspace_info().epoch,
            run_id,
            base_revision: revision,
            revision: next_revision,
            kind: RunEventKind::State {
                state: "running".into(),
                dispatch_state: "attempted".into(),
            },
        });
        Ok(())
    }

    async fn run_execution_input(
        &self,
        run_id: Uuid,
    ) -> Result<Option<(String, String, i64)>, crate::InfrastructureError> {
        Ok(sqlx::query_as::<_, (String, String, i64)>(
            "SELECT runs.system_prompt, turns.user_text, runs.revision FROM runs JOIN turns ON turns.id = runs.turn_id WHERE runs.id = ? AND runs.state = 'running'",
        )
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?)
    }

    pub(crate) async fn append_run_chunk(
        &self,
        run_id: Uuid,
        expected_revision: i64,
        text_delta: &str,
    ) -> Result<Option<i64>, RunError> {
        let mut transaction = self.begin_write().await.map_err(run_storage_error)?;
        let current =
            sqlx::query_as::<_, (String, i64)>("SELECT state, revision FROM runs WHERE id = ?")
                .bind(run_id.to_string())
                .fetch_optional(transaction.connection())
                .await
                .map_err(run_storage_error)?;
        let Some((state, revision)) = current else {
            return Err(RunError::NotFound);
        };
        if state != "running" || revision != expected_revision {
            transaction.rollback().await.map_err(run_storage_error)?;
            return Ok(None);
        }
        let next_revision = revision + 1;
        let now = unix_time_millis().map_err(|error| RunError::Storage(error.to_string()))?;
        sqlx::query(
            "INSERT INTO run_chunks (run_id, revision, text_delta, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(next_revision)
        .bind(text_delta)
        .bind(now)
        .execute(transaction.connection())
        .await
        .map_err(run_storage_error)?;
        sqlx::query("UPDATE runs SET revision = ?, first_fragment_at = COALESCE(first_fragment_at, ?), updated_at = ? WHERE id = ? AND state = 'running' AND revision = ?")
            .bind(next_revision)
            .bind(now)
            .bind(now)
            .bind(run_id.to_string())
            .bind(revision)
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        transaction.commit().await.map_err(run_storage_error)?;
        self.publish_run_event(RunEvent {
            epoch: self.workspace_info().epoch,
            run_id,
            base_revision: revision,
            revision: next_revision,
            kind: RunEventKind::Delta {
                text_delta: text_delta.to_owned(),
            },
        });
        Ok(Some(next_revision))
    }

    async fn finish_run(
        &self,
        run_id: Uuid,
        terminal_state: &str,
        completion: Option<(&str, Option<RunUsage>)>,
        error_code: Option<&str>,
    ) -> Result<RunSnapshot, RunError> {
        let mut transaction = self.begin_write().await.map_err(run_storage_error)?;
        let current = load_run_snapshot(transaction.connection(), run_id)
            .await
            .map_err(run_storage_error)?
            .ok_or(RunError::NotFound)?;
        if is_terminal(&current.state) {
            transaction.commit().await.map_err(run_storage_error)?;
            return Ok(current);
        }
        let chunks = sqlx::query_scalar::<_, String>(
            "SELECT text_delta FROM run_chunks WHERE run_id = ? ORDER BY revision",
        )
        .bind(run_id.to_string())
        .fetch_all(transaction.connection())
        .await
        .map_err(run_storage_error)?;
        let body = chunks.concat();
        let next_revision = current.revision + 1;
        let now = unix_time_millis().map_err(|error| RunError::Storage(error.to_string()))?;
        let dispatch_state = if terminal_state == "succeeded" {
            "response_observed"
        } else {
            current.dispatch_state.as_str()
        };
        let finish_reason = completion.as_ref().map(|(reason, _)| *reason);
        let usage_json = completion
            .as_ref()
            .and_then(|(_, usage)| usage.as_ref())
            .map(serde_json::to_string)
            .transpose()
            .map_err(run_storage_error)?;
        sqlx::query("UPDATE runs SET state = ?, dispatch_state = ?, revision = ?, body = ?, finish_reason = ?, usage_json = ?, error_code = ?, updated_at = ?, finished_at = ? WHERE id = ? AND state IN ('queued', 'running')")
            .bind(terminal_state)
            .bind(dispatch_state)
            .bind(next_revision)
            .bind(&body)
            .bind(finish_reason)
            .bind(usage_json)
            .bind(error_code)
            .bind(now)
            .bind(now)
            .bind(run_id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        sqlx::query("DELETE FROM run_chunks WHERE run_id = ?")
            .bind(run_id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        if terminal_state == "succeeded" {
            sqlx::query("UPDATE turns SET selected_run_id = ? WHERE id = ?")
                .bind(run_id.to_string())
                .bind(current.turn_id.to_string())
                .execute(transaction.connection())
                .await
                .map_err(run_storage_error)?;
            sqlx::query("INSERT INTO search_documents (conversation_id, turn_id, run_id, kind, normalized_text, activity_at) VALUES (?, ?, ?, 'assistant', ?, ?)")
                .bind(current.conversation_id.to_string())
                .bind(current.turn_id.to_string())
                .bind(run_id.to_string())
                .bind(body.to_lowercase())
                .bind(now)
                .execute(transaction.connection())
                .await
                .map_err(run_storage_error)?;
        }
        sqlx::query("UPDATE conversations SET version = version + 1, updated_at = ?, last_activity_at = ? WHERE id = ?")
            .bind(now)
            .bind(now)
            .bind(current.conversation_id.to_string())
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        sqlx::query("UPDATE workspaces SET data_version = data_version + 1 WHERE singleton = 1")
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        transaction.commit().await.map_err(run_storage_error)?;
        let snapshot = self.get_run_snapshot(run_id).await?;
        self.publish_run_event(RunEvent {
            epoch: self.workspace_info().epoch,
            run_id,
            base_revision: current.revision,
            revision: next_revision,
            kind: RunEventKind::Terminal {
                snapshot: Box::new(snapshot.clone()),
            },
        });
        self.run_events
            .lock()
            .expect("run event registry is available")
            .remove(&run_id);
        self.run_cancellations
            .lock()
            .expect("run cancellation registry is available")
            .remove(&run_id);
        Ok(snapshot)
    }

    async fn get_run_snapshot(&self, run_id: Uuid) -> Result<RunSnapshot, RunError> {
        let mut transaction = self.pool.begin().await.map_err(run_storage_error)?;
        let snapshot = load_run_snapshot(&mut transaction, run_id)
            .await
            .map_err(run_storage_error)?
            .ok_or(RunError::NotFound)?;
        transaction.commit().await.map_err(run_storage_error)?;
        Ok(snapshot)
    }
}

async fn load_run_snapshot(
    connection: &mut SqliteConnection,
    run_id: Uuid,
) -> Result<Option<RunSnapshot>, sqlx::Error> {
    let row = sqlx::query("SELECT id, turn_id, conversation_id, attempt_no, state, dispatch_state, revision, body, error_code, created_at, started_at, finished_at, finish_reason, usage_json FROM runs WHERE id = ?")
        .bind(run_id.to_string())
        .fetch_optional(&mut *connection)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let chunks = sqlx::query_scalar::<_, String>(
        "SELECT text_delta FROM run_chunks WHERE run_id = ? ORDER BY revision",
    )
    .bind(run_id.to_string())
    .fetch_all(&mut *connection)
    .await?;
    let body: Option<String> = row.try_get(7)?;
    Ok(Some(RunSnapshot {
        run_id: Uuid::parse_str(&row.try_get::<String, _>(0)?)
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
        turn_id: Uuid::parse_str(&row.try_get::<String, _>(1)?)
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
        conversation_id: Uuid::parse_str(&row.try_get::<String, _>(2)?)
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
        attempt_no: row.try_get(3)?,
        state: row.try_get(4)?,
        dispatch_state: row.try_get(5)?,
        revision: row.try_get(6)?,
        text: body.unwrap_or_else(|| chunks.concat()),
        error_code: row.try_get(8)?,
        finish_reason: row.try_get(12)?,
        usage: read_run_usage(&row)?,
        created_at: row.try_get(9)?,
        started_at: row.try_get(10)?,
        finished_at: row.try_get(11)?,
    }))
}

fn read_run_usage(row: &sqlx::sqlite::SqliteRow) -> Result<Option<RunUsage>, sqlx::Error> {
    row.try_get::<Option<String>, _>("usage_json")?
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

fn request_digest(request: &RunRequest) -> String {
    let mut input = format!(
        "{}\0{}\0{}\0{}\0mock-v1:{}:{}",
        request.kind,
        request.text,
        request.expected_conversation_version,
        request
            .draft_version
            .map_or_else(String::new, |value| value.to_string()),
        request.expected_provider_revision.unwrap_or_default(),
        request.expected_model_route_revision.unwrap_or_default()
    );
    if let Some(model_id) = request.model_id {
        input.push('\0');
        input.push_str(&model_id.to_string());
    }
    let digest = Sha256::digest(input);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn run_storage_error(error: impl std::fmt::Display) -> RunError {
    RunError::Storage(error.to_string())
}

fn map_provider_run_error(error: anychat_core::ProviderError) -> RunError {
    match error {
        anychat_core::ProviderError::NotFound => RunError::ModelUnavailable,
        anychat_core::ProviderError::VersionConflict
        | anychat_core::ProviderError::RemoteDisabled
        | anychat_core::ProviderError::RemoteConfirmationRequired => RunError::ProviderChanged,
        anychat_core::ProviderError::CredentialMissing => RunError::ModelUnavailable,
        other => RunError::Storage(other.to_string()),
    }
}

fn is_terminal(state: &str) -> bool {
    matches!(state, "succeeded" | "stopped" | "failed" | "interrupted")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(client_request_id: Uuid, text: &str) -> RunRequest {
        RunRequest {
            kind: "send".into(),
            client_request_id,
            expected_conversation_version: 1,
            expected_provider_revision: None,
            expected_model_route_revision: None,
            model_id: None,
            draft_version: None,
            text: text.into(),
        }
    }

    async fn wait_for_terminal(service: &Infrastructure, run_id: Uuid) -> RunSnapshot {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = service.get_run(run_id).await.unwrap();
                if is_terminal(&snapshot.state) {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn accepted_run_is_idempotent_and_persists_a_single_successful_answer() {
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let conversation = service.create_conversation().await.unwrap();
        let request = request(Uuid::new_v4(), "解释本地优先架构");
        let accepted = service
            .accept_run(conversation.id, request.clone())
            .await
            .unwrap();
        let retry = service
            .accept_run(conversation.id, request.clone())
            .await
            .unwrap();
        assert_eq!(accepted.run_id, retry.run_id);
        assert_eq!(accepted.turn_id, retry.turn_id);

        let mut receiver = service.subscribe(accepted.run_id).unwrap();
        let mut revision = service.get_run(accepted.run_id).await.unwrap().revision;
        let mut observed_delta = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = receiver.recv().await.unwrap();
                if event.revision <= revision {
                    continue;
                }
                assert_eq!(event.base_revision, revision);
                revision = event.revision;
                match event.kind {
                    RunEventKind::Delta { .. } => observed_delta = true,
                    RunEventKind::Terminal { snapshot } => {
                        assert_eq!(snapshot.state, "succeeded");
                        break;
                    }
                    RunEventKind::State { .. } => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(observed_delta);

        let terminal = wait_for_terminal(&service, accepted.run_id).await;
        assert_eq!(terminal.state, "succeeded");
        assert!(terminal.text.contains("本地模拟生成结果"));
        assert!(terminal.finished_at.is_some());
        let run_count =
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM runs WHERE conversation_id = ?")
                .bind(conversation.id.to_string())
                .fetch_one(service.pool())
                .await
                .unwrap();
        let chunk_count =
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM run_chunks WHERE run_id = ?")
                .bind(accepted.run_id.to_string())
                .fetch_one(service.pool())
                .await
                .unwrap();
        let indexed_answer_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM search_documents WHERE run_id = ? AND kind = 'assistant'",
        )
        .bind(accepted.run_id.to_string())
        .fetch_one(service.pool())
        .await
        .unwrap();
        assert_eq!(run_count, 1);
        assert_eq!(chunk_count, 0);
        assert_eq!(indexed_answer_count, 1);

        let conflict = service
            .accept_run(
                conversation.id,
                RunRequest {
                    text: "different payload".into(),
                    ..request
                },
            )
            .await;
        assert!(matches!(conflict, Err(RunError::IdempotencyConflict)));
    }

    #[tokio::test]
    async fn stop_persists_a_terminal_snapshot_with_only_committed_text() {
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let conversation = service.create_conversation().await.unwrap();
        let accepted = service
            .accept_run(
                conversation.id,
                request(Uuid::new_v4(), &"停止测试".repeat(20_000)),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !service
                    .get_run(accepted.run_id)
                    .await
                    .unwrap()
                    .text
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let stopped = service.stop_run(accepted.run_id).await.unwrap();
        assert_eq!(stopped.state, "stopped");
        assert!(stopped.finished_at.is_some());
        assert!(!stopped.text.is_empty());
        assert_eq!(service.stop_run(accepted.run_id).await.unwrap(), stopped);
    }

    #[tokio::test]
    async fn startup_recovers_partial_runs_as_interrupted_without_replaying_them() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("workspace");
        let service = Infrastructure::open(&workspace).await.unwrap();
        let conversation = service.create_conversation().await.unwrap();
        let run_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        let request_id = Uuid::new_v4();
        let now = unix_time_millis().unwrap();
        let mut transaction = service.begin_write().await.unwrap();
        sqlx::query("INSERT INTO turns (id, conversation_id, turn_no, user_text, created_at) VALUES (?, ?, 1, 'recover me', ?)")
            .bind(turn_id.to_string())
            .bind(conversation.id.to_string())
            .bind(now)
            .execute(transaction.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO runs (id, conversation_id, turn_id, attempt_no, client_request_id, request_kind, request_digest, state, dispatch_state, revision, prepared_call_json, system_prompt, input_plan_json, created_at, updated_at, started_at) VALUES (?, ?, ?, 1, ?, 'send', ?, 'running', 'attempted', 3, '{}', '', '{}', ?, ?, ?)")
            .bind(run_id.to_string())
            .bind(conversation.id.to_string())
            .bind(turn_id.to_string())
            .bind(request_id.to_string())
            .bind("a".repeat(64))
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(transaction.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO run_chunks (run_id, revision, text_delta, created_at) VALUES (?, 1, 'partial ', ?), (?, 3, 'answer', ?)")
            .bind(run_id.to_string())
            .bind(now)
            .bind(run_id.to_string())
            .bind(now)
            .execute(transaction.connection())
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        service.close().await;

        let reopened = Infrastructure::open(&workspace).await.unwrap();
        let recovered = reopened.get_run(run_id).await.unwrap();
        assert_eq!(recovered.state, "interrupted");
        assert_eq!(recovered.text, "partial answer");
        assert_eq!(recovered.revision, 4);
        assert_eq!(recovered.dispatch_state, "attempted");
        assert!(recovered.finished_at.is_some());
        let by_request = reopened
            .get_run_by_request(conversation.id, request_id)
            .await
            .unwrap();
        assert_eq!(by_request.run_id, run_id);
        assert_eq!(by_request.state, "interrupted");
        assert!(reopened
            .run_cancellations
            .lock()
            .unwrap()
            .get(&run_id)
            .is_none());
    }
}
