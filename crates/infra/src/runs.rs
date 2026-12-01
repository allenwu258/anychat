mod output;

pub(crate) use output::{ActiveOutput, StoredReasoning};

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anychat_core::{
    plan_context, AnswerSelection, ContextCandidate, ContextHistory, ContextItem, ContextPlan,
    ConversationContext, ConversationContextUpdate, GenerationParams, ReasoningKind, RunContext,
    RunError, RunEvent, RunEventKind, RunOutputMeta, RunRequest, RunService, RunSnapshot, RunUsage,
    SelectedAnswer,
};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::provider_transport::{ChatInput, ProviderCall, ReasoningOptions};
use crate::providers::{
    invoke_provider_for_run, prepare_provider_request, prepare_run_call, revalidate_run_call,
};
use crate::{
    unix_time_millis, Infrastructure, RunCancellation, MAX_ACTIVE_RUNS, MAX_RUN_TEXT_BYTES,
    RUN_EVENT_CAPACITY,
};

#[async_trait]
impl RunService for Infrastructure {
    async fn get_draft(&self, id: Uuid) -> Result<anychat_core::Draft, RunError> {
        self.read_chat_draft(id).await
    }
    async fn save_draft(
        &self,
        id: Uuid,
        update: anychat_core::DraftUpdate,
    ) -> Result<anychat_core::Draft, RunError> {
        self.write_chat_draft(id, update).await
    }
    async fn list_presets(&self) -> Result<Vec<anychat_core::AssistantPreset>, RunError> {
        self.assistant_presets().await
    }
    async fn save_preset(
        &self,
        id: Option<Uuid>,
        update: anychat_core::PresetUpdate,
    ) -> Result<anychat_core::AssistantPreset, RunError> {
        self.write_assistant_preset(id, update).await
    }
    async fn delete_preset(&self, id: Uuid, version: i64) -> Result<(), RunError> {
        self.remove_assistant_preset(id, version).await
    }
    async fn set_conversation_route(
        &self,
        id: Uuid,
        update: anychat_core::ConversationRouteUpdate,
    ) -> Result<anychat_core::ConversationRoute, RunError> {
        self.write_conversation_route(id, update).await
    }
    async fn chat_preferences(&self) -> Result<anychat_core::ChatPreferences, RunError> {
        self.read_chat_preferences().await
    }
    async fn update_chat_preferences(
        &self,
        update: anychat_core::ChatPreferencesUpdate,
    ) -> Result<anychat_core::ChatPreferences, RunError> {
        self.write_chat_preferences(update).await
    }
    async fn data_version(&self) -> Result<u64, RunError> {
        let version =
            sqlx::query_scalar::<_, i64>("SELECT data_version FROM workspaces WHERE singleton = 1")
                .fetch_one(&self.pool)
                .await
                .map_err(run_storage_error)?;
        u64::try_from(version).map_err(|error| RunError::Storage(error.to_string()))
    }

    async fn select_answer(
        &self,
        turn_id: Uuid,
        request: AnswerSelection,
    ) -> Result<SelectedAnswer, RunError> {
        let mut write = self.begin_write().await.map_err(run_storage_error)?;
        let row = sqlx::query("SELECT t.conversation_id, t.turn_no, t.selected_run_id, c.next_turn_no, c.version, r.state, EXISTS(SELECT 1 FROM runs ar WHERE ar.conversation_id = c.id AND ar.state IN ('queued','running')) AS active FROM turns t JOIN conversations c ON c.id = t.conversation_id LEFT JOIN runs r ON r.turn_id = t.id AND r.id = ? WHERE t.id = ? AND c.workspace_id = ? AND c.archived_at IS NULL")
            .bind(request.selected_run_id.to_string()).bind(turn_id.to_string()).bind(self.workspace_info().id.to_string())
            .fetch_optional(write.connection()).await.map_err(run_storage_error)?.ok_or(RunError::NotFound)?;
        let mut version: i64 = row.try_get("version").map_err(run_storage_error)?;
        if version != request.expected_conversation_version {
            return Err(RunError::VersionConflict);
        }
        let turn_no: i64 = row.try_get("turn_no").map_err(run_storage_error)?;
        let next_turn_no: i64 = row.try_get("next_turn_no").map_err(run_storage_error)?;
        if turn_no != next_turn_no - 1 {
            return Err(RunError::TurnFrozen);
        }
        if row
            .try_get::<bool, _>("active")
            .map_err(run_storage_error)?
        {
            return Err(RunError::RunActive);
        }
        match row
            .try_get::<Option<&str>, _>("state")
            .map_err(run_storage_error)?
        {
            Some("succeeded") => {}
            Some(_) => return Err(RunError::AnswerNotSuccessful),
            None => return Err(RunError::NotFound),
        }
        let selected = request.selected_run_id.to_string();
        if row
            .try_get::<Option<&str>, _>("selected_run_id")
            .map_err(run_storage_error)?
            != Some(&selected)
        {
            sqlx::query("UPDATE turns SET selected_run_id = ? WHERE id = ?")
                .bind(&selected)
                .bind(turn_id.to_string())
                .execute(write.connection())
                .await
                .map_err(run_storage_error)?;
            let conversation_id: String =
                row.try_get("conversation_id").map_err(run_storage_error)?;
            let now = unix_time_millis().map_err(run_storage_error)?;
            sqlx::query(
                "UPDATE conversations SET version = version + 1, updated_at = ? WHERE id = ?",
            )
            .bind(now)
            .bind(conversation_id)
            .execute(write.connection())
            .await
            .map_err(run_storage_error)?;
            bump_data_version(write.connection()).await?;
            version += 1;
        }
        write.commit().await.map_err(run_storage_error)?;
        Ok(SelectedAnswer {
            turn_id,
            selected_run_id: request.selected_run_id,
            conversation_version: version,
        })
    }

    async fn get_run_context(&self, run_id: Uuid) -> Result<RunContext, RunError> {
        let mut read = self.pool.begin().await.map_err(run_storage_error)?;
        let row = sqlx::query("SELECT r.turn_id, r.system_prompt, r.input_plan_json, r.dispatch_state, r.usage_json FROM runs r JOIN conversations c ON c.id = r.conversation_id WHERE r.id = ? AND c.workspace_id = ?")
            .bind(run_id.to_string()).bind(self.workspace_info().id.to_string())
            .fetch_optional(&mut *read).await.map_err(run_storage_error)?.ok_or(RunError::NotFound)?;
        let plan = decode_plan(row.try_get("input_plan_json").map_err(run_storage_error)?)?;
        let rows = sqlx::query_as::<_, (i64, String, String)>("SELECT position, source_turn_id, source_run_id FROM run_context_items WHERE run_id = ? ORDER BY position")
            .bind(run_id.to_string()).fetch_all(&mut *read).await.map_err(run_storage_error)?;
        let items = rows
            .into_iter()
            .map(|(position, turn, answer)| {
                Ok(ContextItem {
                    position: position as usize,
                    source_turn_id: Uuid::parse_str(&turn).map_err(run_storage_error)?,
                    source_run_id: Uuid::parse_str(&answer).map_err(run_storage_error)?,
                })
            })
            .collect::<Result<Vec<_>, RunError>>()?;
        read.commit().await.map_err(run_storage_error)?;
        Ok(RunContext {
            run_id,
            current_turn_id: Uuid::parse_str(row.try_get("turn_id").map_err(run_storage_error)?)
                .map_err(run_storage_error)?,
            system_prompt: row.try_get("system_prompt").map_err(run_storage_error)?,
            dispatch_state: row.try_get("dispatch_state").map_err(run_storage_error)?,
            usage: read_run_usage(&row).map_err(run_storage_error)?,
            legacy: plan.is_none(),
            items,
            plan,
        })
    }

    async fn get_conversation_context(&self, id: Uuid) -> Result<ConversationContext, RunError> {
        let mut read = self.pool.acquire().await.map_err(run_storage_error)?;
        Ok(
            conversation_context(&mut read, self.workspace_info().id, id)
                .await?
                .context,
        )
    }

    async fn update_conversation_context(
        &self,
        id: Uuid,
        update: ConversationContextUpdate,
    ) -> Result<ConversationContext, RunError> {
        if update.expected_version < 1
            || update.history_turn_limit.is_some_and(|limit| limit > 256)
            || update
                .system_prompt
                .as_ref()
                .is_some_and(|prompt| prompt.len() > MAX_RUN_TEXT_BYTES || prompt.contains('\0'))
            || update.params.is_some_and(|params| !params.is_valid())
        {
            return Err(RunError::InvalidRequest);
        }
        let mut write = self.begin_write().await.map_err(run_storage_error)?;
        let mut context = conversation_context(write.connection(), self.workspace_info().id, id)
            .await?
            .context;
        if context.version != update.expected_version {
            return Err(RunError::VersionConflict);
        }
        let system_prompt = update
            .system_prompt
            .unwrap_or_else(|| context.system_prompt.clone());
        let history_turn_limit = update
            .history_turn_limit
            .unwrap_or(context.history_turn_limit);
        let params = update.params.unwrap_or(context.params);
        if system_prompt != context.system_prompt
            || history_turn_limit != context.history_turn_limit
            || params != context.params
        {
            sqlx::query("UPDATE conversations SET system_prompt = ?, history_turn_limit = ?, params_json = ?, version = version + 1, updated_at = ? WHERE id = ?")
                .bind(&system_prompt).bind(history_turn_limit).bind(serde_json::to_string(&params).map_err(run_storage_error)?)
                .bind(unix_time_millis().map_err(run_storage_error)?).bind(id.to_string())
                .execute(write.connection()).await.map_err(run_storage_error)?;
            bump_data_version(write.connection()).await?;
            context.version += 1;
            context.system_prompt = system_prompt;
            context.history_turn_limit = history_turn_limit;
            context.params = params;
        }
        write.commit().await.map_err(run_storage_error)?;
        Ok(context)
    }

    async fn accept_run(
        &self,
        conversation_id: Uuid,
        request: RunRequest,
    ) -> Result<RunSnapshot, RunError> {
        if request.expected_conversation_version < 1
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
        let is_send = match (
            request.kind.as_str(),
            request.turn_id,
            request.text.as_deref(),
        ) {
            ("send", None, Some(text))
                if !text.trim().is_empty()
                    && text.len() <= MAX_RUN_TEXT_BYTES
                    && !text.contains('\0') =>
            {
                true
            }
            ("regenerate", Some(_), None) if request.draft_version.is_none() => false,
            _ => return Err(RunError::InvalidRequest),
        };
        let request_digest = request_digest(&request);
        let mut read = self.pool.begin().await.map_err(run_storage_error)?;
        if let Some(run_id) =
            prior_run(&mut read, conversation_id, &request, &request_digest).await?
        {
            read.commit().await.map_err(run_storage_error)?;
            return self.get_run(run_id).await;
        }
        if (!cfg!(test) && request.expected_assistant_id.is_none())
            || request.expected_assistant_id.is_some()
                != request.expected_assistant_model_revision.is_some()
            || request
                .expected_assistant_model_revision
                .is_some_and(|revision| revision < 1)
        {
            return Err(RunError::InvalidRequest);
        }
        let workspace = self.workspace_info().id;
        let conversation = conversation_context(&mut read, workspace, conversation_id).await?;
        let version = request.expected_conversation_version;
        conversation.check_route(&request)?;
        if conversation.context.version != version {
            return Err(RunError::VersionConflict);
        }
        let (turn_id, turn_no, input, attempt_no) = if let Some(text) = &request.text {
            (Uuid::new_v4(), conversation.next_turn_no, text.clone(), 1)
        } else {
            let turn_id = request.turn_id.ok_or(RunError::InvalidRequest)?;
            let (turn_no, input, last_attempt) = sqlx::query_as::<_, (i64, String, i64)>("SELECT t.turn_no, t.user_text, COALESCE((SELECT MAX(r.attempt_no) FROM runs r WHERE r.turn_id = t.id), 0) FROM turns t WHERE t.id = ? AND t.conversation_id = ?")
                .bind(turn_id.to_string()).bind(conversation_id.to_string())
                .fetch_optional(&mut *read).await.map_err(run_storage_error)?.ok_or(RunError::NotFound)?;
            if turn_no != conversation.next_turn_no - 1 {
                return Err(RunError::TurnFrozen);
            }
            (turn_id, turn_no, input, last_attempt + 1)
        };
        if conversation.model_id.is_none() && request.expected_assistant_id.is_some() {
            return Err(RunError::ModelUnavailable);
        }
        let prepared_call = prepare_run_call(
            &mut read,
            workspace,
            conversation.model_id,
            request.expected_provider_revision,
            request.expected_model_route_revision,
        )
        .await
        .map_err(map_provider_run_error)?;
        let history = load_context_history(
            &mut read,
            conversation_id,
            turn_no,
            conversation.context.history_turn_limit,
        )
        .await?;
        read.commit().await.map_err(run_storage_error)?;
        let limits = prepared_call
            .as_ref()
            .map(|call| call.token_limits)
            .unwrap_or_default();
        let system_prompt = &conversation.context.system_prompt;
        let mut params = conversation.context.params;
        let protocol = prepared_call.as_ref().map(|call| call.protocol.as_str());
        if !prepared_call.as_ref().is_some_and(|call| {
            matches!(
                call.protocol.as_str(),
                "ollama_chat" | "gemini_generate_content"
            )
        }) {
            params.temperature = None;
        }
        if let Some(call) = &prepared_call {
            let settings = ReasoningOptions::parse(&call.protocol, &call.compat_options)
                .ok_or(RunError::ProviderChanged)?;
            params.max_output_tokens = settings.output_limit(params.max_output_tokens, limits)?;
        }
        let (mut plan, items) = plan_context(system_prompt, &input, &history, limits, params)?;
        if protocol == Some("anthropic_messages") && plan.params.max_output_tokens.is_none() {
            plan.params.max_output_tokens = Some(plan.budget.reserved_output_tokens);
        }
        let plan_json = serde_json::to_string(&plan).map_err(run_storage_error)?;

        let mut transaction = self.begin_write().await.map_err(run_storage_error)?;
        if let Some(run_id) = prior_run(
            transaction.connection(),
            conversation_id,
            &request,
            &request_digest,
        )
        .await?
        {
            transaction.commit().await.map_err(run_storage_error)?;
            return self.get_run(run_id).await;
        }
        let current =
            conversation_context(transaction.connection(), workspace, conversation_id).await?;
        current.check_route(&request)?;
        if current.context.version != version {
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

        if let Some(call) = &prepared_call {
            revalidate_run_call(transaction.connection(), call)
                .await
                .map_err(|error| match error {
                    anychat_core::ProviderError::NotFound => RunError::ProviderChanged,
                    other => map_provider_run_error(other),
                })?;
        }
        let prepared_call_json = match &prepared_call {
            Some(call) => serde_json::to_string(call)
                .map_err(|error| RunError::Storage(error.to_string()))?,
            None => "{\"schemaVersion\":1,\"providerName\":\"AnyChat 模拟 Provider\",\"modelName\":\"模拟助手\",\"upstreamModelId\":\"anychat-mock\",\"protocol\":\"mock\",\"safeTarget\":\"local://mock\",\"providerRevision\":1,\"modelRouteRevision\":1,\"adapterVersion\":1}".into(),
        };
        let model_id = prepared_call.as_ref().map(|call| call.model_id.clone());
        let provider_id = prepared_call.as_ref().map(|call| call.provider_id.clone());

        let run_id = Uuid::new_v4();
        let now = unix_time_millis().map_err(|error| RunError::Storage(error.to_string()))?;
        if is_send {
            sqlx::query("INSERT INTO turns (id, conversation_id, turn_no, user_text, created_at) VALUES (?, ?, ?, ?, ?)")
                .bind(turn_id.to_string()).bind(conversation_id.to_string()).bind(turn_no).bind(&input).bind(now)
                .execute(transaction.connection()).await.map_err(run_storage_error)?;
            sqlx::query("INSERT INTO search_documents (conversation_id, turn_id, kind, normalized_text, activity_at) VALUES (?, ?, 'user', ?, ?)")
                .bind(conversation_id.to_string()).bind(turn_id.to_string()).bind(crate::search::normalize_search(&input)).bind(now)
                .execute(transaction.connection()).await.map_err(run_storage_error)?;
        }
        sqlx::query("INSERT INTO runs (id, conversation_id, turn_id, attempt_no, client_request_id, request_kind, request_digest, model_id, provider_id, prepared_call_json, system_prompt, input_plan_json, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(run_id.to_string())
            .bind(conversation_id.to_string())
            .bind(turn_id.to_string())
            .bind(attempt_no)
            .bind(request.client_request_id.to_string())
            .bind(&request.kind)
            .bind(request_digest)
            .bind(model_id)
            .bind(provider_id)
            .bind(prepared_call_json)
            .bind(system_prompt)
            .bind(plan_json)
            .bind(now)
            .bind(now)
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        for item in items {
            sqlx::query("INSERT INTO run_context_items (conversation_id, run_id, position, source_turn_id, source_run_id) VALUES (?, ?, ?, ?, ?)")
                .bind(conversation_id.to_string()).bind(run_id.to_string()).bind(item.position as i64)
                .bind(item.source_turn_id.to_string()).bind(item.source_run_id.to_string())
                .execute(transaction.connection()).await.map_err(run_storage_error)?;
        }
        sqlx::query("UPDATE conversations SET next_turn_no = next_turn_no + ?, version = version + 1, updated_at = ?, last_activity_at = ? WHERE id = ? AND version = ?")
            .bind(i64::from(is_send))
            .bind(now)
            .bind(now)
            .bind(conversation_id.to_string())
            .bind(request.expected_conversation_version)
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        if is_send && current.title_source == "placeholder" {
            let title = input.trim().chars().take(72).collect::<String>();
            sqlx::query("UPDATE conversations SET title = ?, title_source = 'first_message' WHERE id = ? AND title_source = 'placeholder'")
                .bind(&title)
                .bind(conversation_id.to_string())
                .execute(transaction.connection())
                .await
                .map_err(run_storage_error)?;
            sqlx::query("UPDATE search_documents SET normalized_text = ?, activity_at = ? WHERE conversation_id = ? AND kind = 'title'")
                .bind(crate::search::normalize_search(&title))
                .bind(now)
                .bind(conversation_id.to_string())
                .execute(transaction.connection())
                .await
                .map_err(run_storage_error)?;
        }
        if let Some(draft_version) = request.draft_version {
            crate::chat::clear_sent_draft(
                transaction.connection(),
                conversation_id,
                draft_version,
                &input,
                now,
            )
            .await?;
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
                    provider_changed: std::sync::Arc::new(AtomicBool::new(false)),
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
        let run_ids = sqlx::query_as::<_, (String, String, String)>(
            "SELECT id, conversation_id, turn_id FROM runs WHERE state IN ('queued', 'running') ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        for (run_id, conversation_id, turn_id) in run_ids {
            let mut transaction = self.begin_write().await?;
            let chunks = sqlx::query_scalar::<_, String>(
                "SELECT text_delta FROM run_chunks WHERE run_id = ? ORDER BY revision",
            )
            .bind(&run_id)
            .fetch_all(transaction.connection())
            .await?;
            let body = chunks.concat();
            let now = unix_time_millis()?;
            let result = sqlx::query("UPDATE runs SET state = 'interrupted', body = ?, revision = revision + 1, updated_at = ?, finished_at = ? WHERE id = ? AND state IN ('queued', 'running')")
                .bind(&body)
                .bind(now)
                .bind(now)
                .bind(&run_id)
                .execute(transaction.connection())
                .await?;
            if result.rows_affected() == 0 {
                continue;
            }
            crate::search::index_answer(
                transaction.connection(),
                &conversation_id,
                &turn_id,
                &run_id,
                &body,
                now,
            )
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
        let (provider_call, input) = match self.run_execution_input(run_id).await {
            Ok(Some(input)) => input,
            Ok(None) => return,
            Err(_) => {
                let _ = self
                    .finish_run(run_id, "failed", None, Some("PREPARED_CONTEXT_INVALID"))
                    .await;
                return;
            }
        };
        let request = if let Some(call) = &provider_call {
            match prepare_provider_request(self, call, &input, &control.token).await {
                Ok(request) => Some(request),
                Err("CANCELLED") => {
                    self.finish_cancelled_run(run_id, &control).await;
                    return;
                }
                Err(code) => {
                    let _ = self.finish_run(run_id, "failed", None, Some(code)).await;
                    return;
                }
            }
        } else {
            None
        };
        let revision = match self
            .start_run(run_id, provider_call.as_ref(), &control.token)
            .await
        {
            Ok(Some(revision)) => revision,
            Ok(None) if control.token.is_cancelled() => {
                self.finish_cancelled_run(run_id, &control).await;
                return;
            }
            Ok(None) => return,
            Err(error) => {
                let code = if matches!(error, RunError::ProviderChanged) {
                    "PROVIDER_CONFIGURATION_CHANGED"
                } else {
                    "RUN_START_FAILED"
                };
                let _ = self.finish_run(run_id, "failed", None, Some(code)).await;
                return;
            }
        };
        if let Some((call, request)) = provider_call.zip(request) {
            match invoke_provider_for_run(self, &call, request, &control.token, revision, run_id)
                .await
            {
                Ok(completion) => {
                    let _ = self
                        .finish_run(run_id, "succeeded", Some(completion), None)
                        .await;
                }
                Err("CANCELLED") => {
                    self.finish_cancelled_run(run_id, &control).await;
                }
                Err(code) => {
                    let _ = self.finish_run(run_id, "failed", None, Some(code)).await;
                }
            }
            return;
        }
        let response = format!(
            "这是 AnyChat 模拟助手的回复。我收到了你的问题：\n\n{}\n\n这是本地模拟生成结果，用于验证任务持久化、停止和实时观察流程。",
            input.current_user
        );
        let mut current_revision = match self.append_reasoning_chunk(
            run_id,
            revision,
            ReasoningKind::Thinking,
            "本地模拟思考。",
        ) {
            Ok(revision) => revision,
            Err(_) => {
                let _ = self
                    .finish_run(run_id, "failed", None, Some("RUN_STATE_CHANGED"))
                    .await;
                return;
            }
        };
        for chunk in response.chars().collect::<Vec<_>>().chunks(12) {
            if control.token.is_cancelled() {
                self.finish_cancelled_run(run_id, &control).await;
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
            self.finish_cancelled_run(run_id, &control).await;
        } else {
            let _ = self
                .finish_run(run_id, "succeeded", Some(("stop", None)), None)
                .await;
        }
    }

    async fn finish_cancelled_run(&self, run_id: Uuid, control: &RunCancellation) {
        let (state, code) = if control.stopped_by_user.load(Ordering::Acquire) {
            ("stopped", None)
        } else if control.provider_changed.load(Ordering::Acquire) {
            ("failed", Some("PROVIDER_CONFIGURATION_CHANGED"))
        } else {
            ("interrupted", None)
        };
        let _ = self.finish_run(run_id, state, None, code).await;
    }

    async fn start_run(
        &self,
        run_id: Uuid,
        call: Option<&ProviderCall>,
        cancellation: &CancellationToken,
    ) -> Result<Option<i64>, RunError> {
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
        if state != "queued" || cancellation.is_cancelled() {
            return Ok(None);
        }
        if let Some(call) = call {
            revalidate_run_call(transaction.connection(), call)
                .await
                .map_err(|_| RunError::ProviderChanged)?;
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
        self.run_output
            .lock()
            .expect("active output registry")
            .insert(
                run_id,
                ActiveOutput {
                    revision: next_revision,
                    saved_revision: next_revision,
                    ..Default::default()
                },
            );
        self.publish_run_event(RunEvent {
            epoch: self.workspace_info().epoch,
            run_id,
            base_revision: revision,
            revision: next_revision,
            kind: RunEventKind::State {
                state: "running".into(),
                dispatch_state: "attempted".into(),
                output: RunOutputMeta::default(),
            },
        });
        Ok(Some(next_revision))
    }

    pub(crate) async fn observe_provider_response(
        &self,
        run_id: Uuid,
        revision: i64,
    ) -> Result<Option<i64>, RunError> {
        let mut transaction = self.begin_write().await.map_err(run_storage_error)?;
        let now = unix_time_millis().map_err(run_storage_error)?;
        let result = sqlx::query("UPDATE runs SET dispatch_state = 'response_observed', revision = revision + 1, updated_at = ? WHERE id = ? AND state = 'running' AND dispatch_state = 'attempted' AND revision = ?")
            .bind(now).bind(run_id.to_string()).bind(revision)
            .execute(transaction.connection()).await.map_err(run_storage_error)?;
        transaction.commit().await.map_err(run_storage_error)?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        if let Some(active) = self
            .run_output
            .lock()
            .expect("active output registry")
            .get_mut(&run_id)
        {
            active.revision = revision + 1;
            active.saved_revision = active.revision;
            active.response_observed = true;
        }
        self.publish_run_event(RunEvent {
            epoch: self.workspace_info().epoch,
            run_id,
            base_revision: revision,
            revision: revision + 1,
            kind: RunEventKind::State {
                state: "running".into(),
                dispatch_state: "response_observed".into(),
                output: RunOutputMeta::default(),
            },
        });
        Ok(Some(revision + 1))
    }

    async fn run_execution_input(
        &self,
        run_id: Uuid,
    ) -> Result<Option<(Option<ProviderCall>, ChatInput)>, RunError> {
        let mut read = self.pool.begin().await.map_err(run_storage_error)?;
        let Some(row) = sqlx::query("SELECT r.system_prompt, r.input_plan_json, r.prepared_call_json, r.provider_id, t.user_text FROM runs r JOIN turns t ON t.id = r.turn_id WHERE r.id = ? AND r.state = 'queued'")
            .bind(run_id.to_string()).fetch_optional(&mut *read).await.map_err(run_storage_error)?
        else { return Ok(None); };
        let plan = decode_plan(row.try_get("input_plan_json").map_err(run_storage_error)?)?;
        let call = row
            .try_get::<Option<&str>, _>("provider_id")
            .map_err(run_storage_error)?
            .map(|_| row.try_get::<&str, _>("prepared_call_json"))
            .transpose()
            .map_err(run_storage_error)?
            .map(serde_json::from_str)
            .transpose()
            .map_err(run_storage_error)?;
        let history = sqlx::query_as::<_, (String, String)>("SELECT t.user_text, r.body FROM run_context_items i JOIN turns t ON t.id = i.source_turn_id AND t.conversation_id = i.conversation_id JOIN runs r ON r.id = i.source_run_id AND r.turn_id = t.id WHERE i.run_id = ? ORDER BY i.position")
            .bind(run_id.to_string()).fetch_all(&mut *read).await.map_err(run_storage_error)?;
        read.commit().await.map_err(run_storage_error)?;
        Ok(Some((
            call,
            ChatInput {
                system_prompt: row.try_get("system_prompt").map_err(run_storage_error)?,
                current_user: row.try_get("user_text").map_err(run_storage_error)?,
                history,
                temperature: plan.as_ref().and_then(|plan| plan.params.temperature),
                max_output_tokens: plan.and_then(|plan| plan.params.max_output_tokens),
            },
        )))
    }

    pub(crate) async fn append_run_chunk(
        &self,
        run_id: Uuid,
        expected_revision: i64,
        text_delta: &str,
    ) -> Result<Option<i64>, RunError> {
        let now = unix_time_millis().map_err(run_storage_error)?;
        let checkpoint = {
            let mut outputs = self.run_output.lock().expect("active output registry");
            let Some(active) = outputs
                .get_mut(&run_id)
                .filter(|active| active.revision == expected_revision)
            else {
                return Ok(None);
            };
            if active.answer_started_at.is_none() && !text_delta.trim().is_empty() {
                active
                    .reasoning
                    .as_ref()
                    .filter(|_| !active.reasoning_saved)
                    .map(|reasoning| {
                        let mut reasoning = reasoning.clone();
                        reasoning
                            .ended_at
                            .get_or_insert(now.max(reasoning.started_at));
                        reasoning.answer_started_at = Some(now);
                        (
                            active.saved_revision,
                            active.first_fragment_at.unwrap_or(now),
                            reasoning,
                        )
                    })
            } else {
                None
            }
        };
        if let Some((saved_revision, first_fragment_at, reasoning)) = &checkpoint {
            self.persist_reasoning(
                run_id,
                *saved_revision,
                expected_revision,
                Some(*first_fragment_at),
                reasoning,
            )
            .await?;
        }
        let next_revision = expected_revision + 1;
        let output = {
            let mut outputs = self.run_output.lock().expect("active output registry");
            let Some(active) = outputs
                .get_mut(&run_id)
                .filter(|active| active.revision == expected_revision)
            else {
                return Ok(None);
            };
            active.first_fragment_at.get_or_insert(now);
            if !text_delta.trim().is_empty() && active.answer_started_at.is_none() {
                active.answer_started_at = Some(now);
                if let Some(reasoning) = &mut active.reasoning {
                    reasoning
                        .ended_at
                        .get_or_insert(now.max(reasoning.started_at));
                    reasoning.answer_started_at = Some(now);
                }
            }
            if checkpoint.is_some() {
                active.reasoning_saved = true;
                active.saved_revision = expected_revision;
            }
            active.text.push_str(text_delta);
            active.revision = next_revision;
            active.metadata(false)
        };
        self.publish_run_event(RunEvent {
            epoch: self.workspace_info().epoch,
            run_id,
            base_revision: expected_revision,
            revision: next_revision,
            kind: RunEventKind::Delta {
                text_delta: text_delta.to_owned(),
                reasoning_delta: None,
                output,
            },
        });
        Ok(Some(next_revision))
    }

    pub(crate) fn append_reasoning_chunk(
        &self,
        run_id: Uuid,
        expected_revision: i64,
        kind: ReasoningKind,
        text: &str,
    ) -> Result<i64, RunError> {
        let now = unix_time_millis().map_err(run_storage_error)?;
        let (revision, delta, output) = {
            let mut outputs = self.run_output.lock().expect("active output registry");
            let active = outputs
                .get_mut(&run_id)
                .filter(|active| active.revision == expected_revision)
                .ok_or(RunError::NotFound)?;
            let was_truncated = active
                .reasoning
                .as_ref()
                .is_some_and(|reasoning| reasoning.truncated);
            let delta = active.append_reasoning(kind, text, now);
            let truncated = active
                .reasoning
                .as_ref()
                .is_some_and(|reasoning| reasoning.truncated);
            if delta.is_empty() && was_truncated == truncated {
                return Ok(active.revision);
            }
            active.revision += 1;
            (active.revision, delta, active.metadata(false))
        };
        self.publish_run_event(RunEvent {
            epoch: self.workspace_info().epoch,
            run_id,
            base_revision: expected_revision,
            revision,
            kind: RunEventKind::Delta {
                text_delta: String::new(),
                reasoning_delta: Some(delta),
                output,
            },
        });
        Ok(revision)
    }

    pub(crate) async fn end_reasoning(&self, run_id: Uuid, revision: i64) -> Result<i64, RunError> {
        let now = unix_time_millis().map_err(run_storage_error)?;
        let (mut reasoning, saved_revision, first_fragment_at, dispatch_state) = {
            let outputs = self.run_output.lock().expect("active output registry");
            let active = outputs
                .get(&run_id)
                .filter(|active| active.revision == revision)
                .ok_or(RunError::NotFound)?;
            let Some(reasoning) = active
                .reasoning
                .as_ref()
                .filter(|_| !active.reasoning_saved)
            else {
                return Ok(revision);
            };
            (
                reasoning.clone(),
                active.saved_revision,
                active.first_fragment_at,
                if active.response_observed {
                    "response_observed"
                } else {
                    "attempted"
                },
            )
        };
        reasoning.ended_at = Some(now.max(reasoning.started_at));
        self.persist_reasoning(
            run_id,
            saved_revision,
            revision,
            first_fragment_at,
            &reasoning,
        )
        .await?;
        let output = {
            let mut outputs = self.run_output.lock().expect("active output registry");
            let active = outputs
                .get_mut(&run_id)
                .filter(|active| active.revision == revision)
                .ok_or(RunError::NotFound)?;
            active.reasoning = Some(reasoning);
            active.reasoning_saved = true;
            active.saved_revision = revision;
            active.revision += 1;
            active.metadata(false)
        };
        self.publish_run_event(RunEvent {
            epoch: self.workspace_info().epoch,
            run_id,
            base_revision: revision,
            revision: revision + 1,
            kind: RunEventKind::State {
                state: "running".into(),
                dispatch_state: dispatch_state.into(),
                output,
            },
        });
        Ok(revision + 1)
    }

    async fn persist_reasoning(
        &self,
        run_id: Uuid,
        saved_revision: i64,
        revision: i64,
        first_fragment_at: Option<i64>,
        reasoning: &StoredReasoning,
    ) -> Result<(), RunError> {
        let json = serde_json::to_string(reasoning).map_err(run_storage_error)?;
        let mut transaction = self.begin_write().await.map_err(run_storage_error)?;
        let result = sqlx::query("UPDATE runs SET reasoning = ?, first_fragment_at = COALESCE(first_fragment_at, ?), revision = ?, updated_at = ? WHERE id = ? AND state = 'running' AND revision = ?")
            .bind(json).bind(first_fragment_at).bind(revision)
            .bind(unix_time_millis().map_err(run_storage_error)?).bind(run_id.to_string())
            .bind(saved_revision).execute(transaction.connection()).await.map_err(run_storage_error)?;
        if result.rows_affected() != 1 {
            return Err(RunError::NotFound);
        }
        transaction.commit().await.map_err(run_storage_error)
    }

    async fn finish_run(
        &self,
        run_id: Uuid,
        terminal_state: &str,
        completion: Option<(&str, Option<RunUsage>)>,
        error_code: Option<&str>,
    ) -> Result<RunSnapshot, RunError> {
        let mut transaction = self.begin_write().await.map_err(run_storage_error)?;
        let current = load_run_snapshot(transaction.connection(), run_id, false)
            .await
            .map_err(run_storage_error)?
            .ok_or(RunError::NotFound)?;
        if is_terminal(&current.state) {
            transaction.commit().await.map_err(run_storage_error)?;
            return self.read_persisted_snapshot(run_id).await;
        }
        let active = self
            .run_output
            .lock()
            .expect("active output registry")
            .get(&run_id)
            .cloned();
        let body = active
            .as_ref()
            .map_or(current.text, |output| output.text.clone());
        let base_revision = active
            .as_ref()
            .map_or(current.revision, |output| output.revision);
        let first_fragment_at = active.as_ref().and_then(|output| output.first_fragment_at);
        let reasoning = active
            .as_ref()
            .and_then(|output| output.reasoning.as_ref())
            .map(serde_json::to_string)
            .transpose()
            .map_err(run_storage_error)?;
        let next_revision = base_revision + 1;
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
        let result = sqlx::query("UPDATE runs SET state = ?, dispatch_state = ?, revision = ?, body = ?, reasoning = COALESCE(?, reasoning), first_fragment_at = COALESCE(first_fragment_at, ?), finish_reason = ?, usage_json = ?, error_code = ?, updated_at = ?, finished_at = ? WHERE id = ? AND state IN ('queued', 'running') AND revision = ?")
            .bind(terminal_state)
            .bind(dispatch_state)
            .bind(next_revision)
            .bind(&body)
            .bind(reasoning)
            .bind(first_fragment_at)
            .bind(finish_reason)
            .bind(usage_json)
            .bind(error_code)
            .bind(now)
            .bind(now)
            .bind(run_id.to_string())
            .bind(active.as_ref().map_or(current.revision, |output| output.saved_revision))
            .execute(transaction.connection())
            .await
            .map_err(run_storage_error)?;
        if result.rows_affected() != 1 {
            return Err(RunError::NotFound);
        }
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
        }
        crate::search::index_answer(
            transaction.connection(),
            &current.conversation_id.to_string(),
            &current.turn_id.to_string(),
            &run_id.to_string(),
            &body,
            now,
        )
        .await
        .map_err(run_storage_error)?;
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
        let snapshot = self.read_persisted_snapshot(run_id).await?;
        self.publish_run_event(RunEvent {
            epoch: self.workspace_info().epoch,
            run_id,
            base_revision,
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
        self.run_output
            .lock()
            .expect("active output registry")
            .remove(&run_id);
        Ok(snapshot)
    }

    async fn get_run_snapshot(&self, run_id: Uuid) -> Result<RunSnapshot, RunError> {
        let mut snapshot = self.read_persisted_snapshot(run_id).await?;
        if snapshot.state == "running" {
            let active = self
                .run_output
                .lock()
                .expect("active output registry")
                .get(&run_id)
                .cloned();
            if let Some(active) = active.filter(|output| output.revision >= snapshot.revision) {
                snapshot.output = active.metadata(true);
                snapshot.revision = active.revision;
                snapshot.text = active.text;
            } else {
                // A checkpoint or terminal commit can finish while the first read is open.
                snapshot = self.read_persisted_snapshot(run_id).await?;
                if snapshot.state == "running" {
                    if let Some(active) = self
                        .run_output
                        .lock()
                        .expect("active output registry")
                        .get(&run_id)
                        .filter(|output| output.revision >= snapshot.revision)
                        .cloned()
                    {
                        snapshot.output = active.metadata(true);
                        snapshot.revision = active.revision;
                        snapshot.text = active.text;
                    }
                }
            }
        }
        Ok(snapshot)
    }

    async fn read_persisted_snapshot(&self, run_id: Uuid) -> Result<RunSnapshot, RunError> {
        let mut transaction = self.pool.begin().await.map_err(run_storage_error)?;
        let snapshot = load_run_snapshot(&mut transaction, run_id, true)
            .await
            .map_err(run_storage_error)?
            .ok_or(RunError::NotFound)?;
        transaction.commit().await.map_err(run_storage_error)?;
        Ok(snapshot)
    }
}

pub(crate) async fn load_run_snapshot(
    connection: &mut SqliteConnection,
    run_id: Uuid,
    full: bool,
) -> Result<Option<RunSnapshot>, sqlx::Error> {
    let row = sqlx::query("SELECT id, turn_id, conversation_id, attempt_no, state, dispatch_state, revision, body, error_code, created_at, started_at, finished_at, finish_reason, usage_json, json_extract(prepared_call_json, '$.modelName') AS model_name, json_extract(prepared_call_json, '$.providerName') AS provider_name, CASE WHEN ? THEN reasoning ELSE json_remove(reasoning, '$.text') END AS display_reasoning FROM runs WHERE id = ?")
        .bind(full)
        .bind(run_id.to_string())
        .fetch_optional(&mut *connection)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let body: Option<String> = row.try_get(7)?;
    let text = match body {
        Some(body) => body,
        None => sqlx::query_scalar::<_, String>(
            "SELECT text_delta FROM run_chunks WHERE run_id = ? ORDER BY revision",
        )
        .bind(run_id.to_string())
        .fetch_all(&mut *connection)
        .await?
        .concat(),
    };
    let output = row
        .try_get::<Option<&str>, _>("display_reasoning")?
        .map(serde_json::from_str::<ReasoningProjection>)
        .transpose()
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))?
        .map_or_else(RunOutputMeta::default, |projection| RunOutputMeta {
            answer_started_at: projection.answer_started_at,
            reasoning: Some(projection.reasoning),
        });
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
        text,
        output,
        error_code: row.try_get(8)?,
        finish_reason: row.try_get(12)?,
        usage: read_run_usage(&row)?,
        model_name: row.try_get("model_name")?,
        provider_name: row.try_get("provider_name")?,
        created_at: row.try_get(9)?,
        started_at: row.try_get(10)?,
        finished_at: row.try_get(11)?,
    }))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReasoningProjection {
    answer_started_at: Option<i64>,
    #[serde(flatten)]
    reasoning: anychat_core::RunReasoning,
}

fn read_run_usage(row: &sqlx::sqlite::SqliteRow) -> Result<Option<RunUsage>, sqlx::Error> {
    row.try_get::<Option<String>, _>("usage_json")?
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

struct StoredConversationContext {
    context: ConversationContext,
    next_turn_no: i64,
    title_source: String,
    model_id: Option<Uuid>,
    assistant_id: Uuid,
    assistant_model_revision: i64,
}

impl StoredConversationContext {
    fn check_route(&self, request: &RunRequest) -> Result<(), RunError> {
        if request
            .expected_assistant_id
            .is_some_and(|id| id != self.assistant_id)
        {
            return Err(RunError::ConversationMoved);
        }
        if request
            .expected_assistant_model_revision
            .is_some_and(|revision| revision != self.assistant_model_revision)
            || request.model_id.is_some_and(|id| Some(id) != self.model_id)
        {
            return Err(RunError::AssistantModelChanged);
        }
        Ok(())
    }
}

async fn conversation_context(
    connection: &mut SqliteConnection,
    workspace: Uuid,
    id: Uuid,
) -> Result<StoredConversationContext, RunError> {
    let row = sqlx::query("SELECT c.version, c.next_turn_no, c.title_source, c.system_prompt, c.params_json, c.history_turn_limit, c.assistant_id, a.model_id, a.model_revision FROM conversations c JOIN assistants a ON a.workspace_id = c.workspace_id AND a.id = c.assistant_id WHERE c.id = ? AND c.workspace_id = ? AND c.archived_at IS NULL")
        .bind(id.to_string()).bind(workspace.to_string()).fetch_optional(connection)
        .await.map_err(run_storage_error)?.ok_or(RunError::NotFound)?;
    Ok(StoredConversationContext {
        next_turn_no: row.try_get("next_turn_no").map_err(run_storage_error)?,
        title_source: row.try_get("title_source").map_err(run_storage_error)?,
        model_id: read_optional_id(&row, "model_id")?,
        assistant_id: Uuid::parse_str(row.try_get("assistant_id").map_err(run_storage_error)?)
            .map_err(run_storage_error)?,
        assistant_model_revision: row.try_get("model_revision").map_err(run_storage_error)?,
        context: ConversationContext {
            id,
            version: row.try_get("version").map_err(run_storage_error)?,
            system_prompt: row.try_get("system_prompt").map_err(run_storage_error)?,
            history_turn_limit: row
                .try_get("history_turn_limit")
                .map_err(run_storage_error)?,
            params: serde_json::from_str::<GenerationParams>(
                row.try_get("params_json").map_err(run_storage_error)?,
            )
            .map_err(run_storage_error)?,
        },
    })
}

async fn load_context_history(
    connection: &mut SqliteConnection,
    conversation: Uuid,
    turn_no: i64,
    limit: u32,
) -> Result<ContextHistory, RunError> {
    let (preceding_turns, eligible_count) = sqlx::query_as::<_, (i64, i64)>("SELECT COUNT(*), COUNT(r.id) FROM turns t LEFT JOIN runs r ON r.id = t.selected_run_id AND r.turn_id = t.id AND r.state = 'succeeded' WHERE t.conversation_id = ? AND t.turn_no < ?")
        .bind(conversation.to_string()).bind(turn_no).fetch_one(&mut *connection)
        .await.map_err(run_storage_error)?;
    let rows = sqlx::query_as::<_, (String, String, u32, u32)>("SELECT t.id, r.id, length(CAST(t.user_text AS BLOB)), length(CAST(r.body AS BLOB)) FROM turns t JOIN runs r ON r.id = t.selected_run_id AND r.turn_id = t.id AND r.state = 'succeeded' WHERE t.conversation_id = ? AND t.turn_no < ? ORDER BY t.turn_no DESC LIMIT ?")
        .bind(conversation.to_string()).bind(turn_no).bind(limit)
        .fetch_all(connection).await.map_err(run_storage_error)?;
    let newest_first = rows
        .into_iter()
        .map(|(turn, answer, user_bytes, answer_bytes)| {
            Ok(ContextCandidate {
                turn_id: Uuid::parse_str(&turn).map_err(run_storage_error)?,
                answer_id: Uuid::parse_str(&answer).map_err(run_storage_error)?,
                user_bytes,
                answer_bytes,
            })
        })
        .collect::<Result<_, RunError>>()?;
    Ok(ContextHistory {
        newest_first,
        eligible_count: eligible_count as usize,
        preceding_turns: preceding_turns as usize,
        turn_limit: limit as usize,
    })
}

async fn prior_run(
    connection: &mut SqliteConnection,
    conversation: Uuid,
    request: &RunRequest,
    digest: &str,
) -> Result<Option<Uuid>, RunError> {
    let prior = sqlx::query_as::<_, (String, String)>(
        "SELECT id, request_digest FROM runs WHERE conversation_id = ? AND client_request_id = ?",
    )
    .bind(conversation.to_string())
    .bind(request.client_request_id.to_string())
    .fetch_optional(connection)
    .await
    .map_err(run_storage_error)?;
    match prior {
        Some((id, previous_digest)) if previous_digest == digest => {
            Ok(Some(Uuid::parse_str(&id).map_err(run_storage_error)?))
        }
        Some(_) => Err(RunError::IdempotencyConflict),
        None => Ok(None),
    }
}

pub(crate) async fn bump_data_version(connection: &mut SqliteConnection) -> Result<(), RunError> {
    sqlx::query("UPDATE workspaces SET data_version = data_version + 1 WHERE singleton = 1")
        .execute(connection)
        .await
        .map_err(run_storage_error)?;
    Ok(())
}

fn decode_plan(json: &str) -> Result<Option<ContextPlan>, RunError> {
    let plan: serde_json::Value = serde_json::from_str(json).map_err(run_storage_error)?;
    if !plan
        .get("schemaVersion")
        .is_some_and(|version| version == 2)
    {
        return Ok(None);
    }
    serde_json::from_value(plan)
        .map(Some)
        .map_err(run_storage_error)
}

fn request_digest(request: &RunRequest) -> String {
    let mut input = format!(
        "{}\0{}\0{}\0{}\0mock-v1:{}:{}",
        request.kind,
        request.text.as_deref().unwrap_or_default(),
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
    if let Some(turn_id) = request.turn_id {
        input.push('\0');
        input.push_str(&turn_id.to_string());
    }
    if let (Some(assistant), Some(revision)) = (
        request.expected_assistant_id,
        request.expected_assistant_model_revision,
    ) {
        use std::fmt::Write;
        write!(input, "\0assistant-v1:{assistant}:{revision}").expect("write to string");
    }
    let digest = Sha256::digest(input);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn run_storage_error(error: impl std::fmt::Display) -> RunError {
    RunError::Storage(error.to_string())
}

pub(crate) fn read_optional_id(
    row: &sqlx::sqlite::SqliteRow,
    column: &str,
) -> Result<Option<Uuid>, RunError> {
    row.try_get::<Option<&str>, _>(column)
        .map_err(run_storage_error)?
        .map(Uuid::parse_str)
        .transpose()
        .map_err(run_storage_error)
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
    use anychat_core::WorkspaceService;

    fn request(client_request_id: Uuid, text: &str) -> RunRequest {
        RunRequest {
            kind: "send".into(),
            client_request_id,
            expected_conversation_version: 1,
            expected_assistant_id: None,
            expected_assistant_model_revision: None,
            expected_provider_revision: None,
            expected_model_route_revision: None,
            model_id: None,
            draft_version: None,
            text: Some(text.into()),
            turn_id: None,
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
    async fn rejected_output_writes_leave_the_live_snapshot_retryable() {
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(temporary.path()).await.unwrap();
        let conversation = service
            .create_conversation_in(service.workspace_info().id, Default::default())
            .await
            .unwrap();
        let turn_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let mut write = service.begin_write().await.unwrap();
        sqlx::query("INSERT INTO turns (id, conversation_id, turn_no, user_text, created_at) VALUES (?, ?, 1, 'fixture', 1)")
            .bind(turn_id.to_string())
            .bind(conversation.id.to_string())
            .execute(write.connection())
            .await
            .unwrap();
        sqlx::query("INSERT INTO runs (id, conversation_id, turn_id, attempt_no, client_request_id, request_kind, request_digest, prepared_call_json, system_prompt, input_plan_json, created_at, updated_at) VALUES (?, ?, ?, 1, ?, 'send', ?, '{}', '', '{}', 1, 1)")
            .bind(run_id.to_string())
            .bind(conversation.id.to_string())
            .bind(turn_id.to_string())
            .bind(Uuid::new_v4().to_string())
            .bind("a".repeat(64))
            .execute(write.connection())
            .await
            .unwrap();
        write.commit().await.unwrap();
        let mut events = service.run_sender(run_id).subscribe();
        let started = service
            .start_run(run_id, None, &CancellationToken::new())
            .await
            .unwrap()
            .unwrap();
        let thought = service
            .append_reasoning_chunk(
                run_id,
                started,
                anychat_core::ReasoningKind::Thinking,
                "思考原文",
            )
            .unwrap();
        assert_eq!(events.try_recv().unwrap().revision, started);
        assert_eq!(events.try_recv().unwrap().revision, thought);

        sqlx::query("CREATE TRIGGER reject_checkpoint BEFORE UPDATE OF reasoning ON runs WHEN new.state = 'running' BEGIN SELECT RAISE(ABORT, 'checkpoint rejected'); END")
            .execute(service.pool()).await.unwrap();
        assert!(matches!(
            service.append_run_chunk(run_id, thought, "正式回答").await,
            Err(RunError::Storage(_))
        ));
        let persisted = service.read_persisted_snapshot(run_id).await.unwrap();
        assert_eq!(persisted.revision, started);
        assert!(persisted.output.reasoning.is_none());
        let live = service.get_run(run_id).await.unwrap();
        assert_eq!(live.revision, thought);
        assert!(live.text.is_empty());
        assert!(live.output.answer_started_at.is_none());
        assert_eq!(
            live.output.reasoning.unwrap().text.as_deref(),
            Some("思考原文")
        );
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        sqlx::query("DROP TRIGGER reject_checkpoint")
            .execute(service.pool())
            .await
            .unwrap();

        let answer = service
            .append_run_chunk(run_id, thought, "正式回答")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(events.try_recv().unwrap().revision, answer);
        sqlx::query("CREATE TRIGGER reject_index BEFORE INSERT ON search_documents WHEN new.kind = 'assistant' BEGIN SELECT RAISE(ABORT, 'terminal index rejected'); END")
            .execute(service.pool()).await.unwrap();
        assert!(matches!(
            service
                .finish_run(run_id, "succeeded", Some(("stop", None)), None)
                .await,
            Err(RunError::Storage(_))
        ));
        let persisted = service.read_persisted_snapshot(run_id).await.unwrap();
        assert_eq!(persisted.state, "running");
        assert_eq!(persisted.revision, thought);
        assert!(persisted.text.is_empty());
        assert_eq!(
            persisted.output.reasoning.unwrap().text.as_deref(),
            Some("思考原文")
        );
        let history = service
            .page_turns(conversation.id, Default::default())
            .await
            .unwrap();
        assert!(history.page.items[0].selected_run_id.is_none());
        let live = service.get_run(run_id).await.unwrap();
        assert_eq!(live.revision, answer);
        assert_eq!(live.text, "正式回答");
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        sqlx::query("DROP TRIGGER reject_index")
            .execute(service.pool())
            .await
            .unwrap();

        let terminal = service
            .finish_run(run_id, "succeeded", Some(("stop", None)), None)
            .await
            .unwrap();
        assert_eq!(terminal.revision, answer + 1);
        let event = events.try_recv().unwrap();
        assert_eq!(event.revision, terminal.revision);
        assert!(matches!(event.kind, RunEventKind::Terminal { .. }));
        let history = service
            .page_turns(conversation.id, Default::default())
            .await
            .unwrap();
        assert_eq!(history.page.items[0].selected_run_id, Some(run_id));
        let summary = &history.page.items[0].runs[0];
        assert_eq!(summary.text, terminal.text);
        assert_eq!(summary.revision, terminal.revision);
        assert!(summary.output.reasoning.as_ref().unwrap().text.is_none());
        assert_eq!(
            terminal.output.reasoning.unwrap().text.as_deref(),
            Some("思考原文")
        );
    }

    #[tokio::test]
    async fn accepted_run_is_idempotent_and_persists_a_single_successful_answer() {
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let conversation = service
            .create_conversation_in(service.workspace_info().id, Default::default())
            .await
            .unwrap();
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
        let reasoning = terminal.output.reasoning.as_ref().unwrap();
        assert_eq!(reasoning.text.as_deref(), Some("本地模拟思考。"));
        assert!(reasoning
            .ended_at
            .is_some_and(|ended_at| ended_at >= reasoning.started_at));
        assert!(!terminal.text.contains("本地模拟思考。"));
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
                    text: Some("different payload".into()),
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
        let conversation = service
            .create_conversation_in(service.workspace_info().id, Default::default())
            .await
            .unwrap();
        let accepted = service
            .accept_run(
                conversation.id,
                request(Uuid::new_v4(), &"停止测试".repeat(200)),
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
        let context = service
            .get_conversation_context(conversation.id)
            .await
            .unwrap();
        let selection = AnswerSelection {
            expected_conversation_version: context.version,
            selected_run_id: stopped.run_id,
        };
        assert!(matches!(
            service.select_answer(stopped.turn_id, selection).await,
            Err(RunError::AnswerNotSuccessful)
        ));
        let next = service
            .accept_run(
                conversation.id,
                RunRequest {
                    expected_conversation_version: context.version,
                    ..request(Uuid::new_v4(), "继续")
                },
            )
            .await
            .unwrap();
        let plan = service.get_run_context(next.run_id).await.unwrap();
        assert!(plan.items.is_empty());
        assert_eq!(plan.plan.unwrap().omitted.without_successful_answer, 1);
        let _ = service.stop_run(next.run_id).await.unwrap();
    }

    #[tokio::test]
    async fn a_late_model_revision_change_leaves_the_run_unattempted() {
        use anychat_core::{ProviderService, ProviderWrite};
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(&temporary.path().join("workspace"))
            .await
            .unwrap();
        let conversation = service
            .create_conversation_in(service.workspace_info().id, Default::default())
            .await
            .unwrap();
        let provider = service
            .create_provider(ProviderWrite {
                preset_id: None,
                preset_version: None,
                name: "Ollama".into(),
                protocol: "ollama_chat".into(),
                base_url: "http://127.0.0.1:11434/api".into(),
                connection_kind: "local".into(),
                auth_kind: "none".into(),
                compat_options: serde_json::json!({}),
                enabled: true,
            })
            .await
            .unwrap();
        let model = service
            .add_model(
                provider.id,
                provider.version,
                "model".into(),
                "model".into(),
            )
            .await
            .unwrap();
        let mut write = service.begin_write().await.unwrap();
        let call = prepare_run_call(
            write.connection(),
            service.workspace_info().id,
            Some(model.id),
            Some(provider.execution_revision),
            Some(model.route_revision),
        )
        .await
        .unwrap()
        .unwrap();
        let run_id = Uuid::new_v4();
        let turn_id = Uuid::new_v4();
        sqlx::query("INSERT INTO turns (id, conversation_id, turn_no, user_text, created_at) VALUES (?, ?, 1, 'question', 0)")
            .bind(turn_id.to_string()).bind(conversation.id.to_string()).execute(write.connection()).await.unwrap();
        sqlx::query("INSERT INTO runs (id, conversation_id, turn_id, attempt_no, client_request_id, request_kind, request_digest, model_id, provider_id, prepared_call_json, system_prompt, input_plan_json, created_at, updated_at) VALUES (?, ?, ?, 1, ?, 'send', ?, ?, ?, ?, '', '{}', 0, 0)")
            .bind(run_id.to_string()).bind(conversation.id.to_string()).bind(turn_id.to_string())
            .bind(Uuid::new_v4().to_string()).bind("a".repeat(64)).bind(model.id.to_string()).bind(provider.id.to_string())
            .bind(serde_json::to_string(&call).unwrap()).execute(write.connection()).await.unwrap();
        write.commit().await.unwrap();

        service
            .update_model(model.id, model.version, None, false, model.chat_mode)
            .await
            .unwrap();
        let claim = service
            .start_run(run_id, Some(&call), &CancellationToken::new())
            .await;
        assert!(matches!(claim, Err(RunError::ProviderChanged)));
        assert_eq!(
            service.get_run(run_id).await.unwrap().dispatch_state,
            "not_attempted"
        );
    }

    #[tokio::test]
    async fn startup_recovers_partial_runs_as_interrupted_without_replaying_them() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("workspace");
        let service = Infrastructure::open(&workspace).await.unwrap();
        let conversation = service
            .create_conversation_in(service.workspace_info().id, Default::default())
            .await
            .unwrap();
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
