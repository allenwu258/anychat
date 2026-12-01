use anychat_core::{ProviderService, RunService, SearchQuery, SearchService};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use super::*;

fn owner(workspace: &Infrastructure) -> RestoreSession {
    RestoreSession {
        id: Uuid::new_v4(),
        epoch: workspace.workspace_info().epoch,
    }
}

fn upload(value: &Value) -> BackupUpload {
    let bytes = serde_json::to_vec(value).unwrap();
    Box::pin(futures_util::stream::iter(
        bytes
            .chunks(137)
            .map(|chunk| Ok(chunk.to_vec()))
            .collect::<Vec<_>>(),
    ))
}

async fn export(workspace: &Infrastructure) -> Value {
    let mut download = workspace.export_backup().await.unwrap();
    let mut bytes = Vec::new();
    download.reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes.len() as u64, download.length);
    serde_json::from_slice(&bytes).unwrap()
}

fn command(preview: &RestorePreview) -> RestoreCommit {
    RestoreCommit {
        restore_id: preview.restore_id,
        expected_workspace_data_version: preview.workspace_data_version,
    }
}

fn downgrade_empty_owners(backup: &mut Value) {
    backup["formatVersion"] = json!(2);
    backup["workspace"]
        .as_object_mut()
        .unwrap()
        .remove("assistants");
    backup["workspace"]["folders"] = json!([]);
    backup["workspace"]["settings"]["defaultModelId"] = Value::Null;
}

#[tokio::test]
async fn backup_round_trips_records_across_workspaces_and_sanitizes_active_calls() {
    let root = tempfile::tempdir().unwrap();
    let source = Infrastructure::open(&root.path().join("source"))
        .await
        .unwrap();
    let target = Infrastructure::open(&root.path().join("target"))
        .await
        .unwrap();
    let workspace = source.workspace_info().id.to_string();
    let provider = source.create_provider(serde_json::from_value(json!({
        "name": "Example", "protocol": "openai_chat_completions",
        "baseUrl": "https://example.com/v1", "connectionKind": "remote", "authKind": "bearer", "compatOptions": {}
    })).unwrap()).await.unwrap();
    let provider = provider.id.to_string();
    let slot = Uuid::new_v4().to_string();
    let folder = Uuid::new_v4().to_string();
    let child = Uuid::new_v4().to_string();
    let conversation = Uuid::new_v4().to_string();
    let turn = Uuid::new_v4().to_string();
    let next = Uuid::new_v4().to_string();
    let selected = Uuid::new_v4().to_string();
    let alternate = Uuid::new_v4().to_string();
    let active = Uuid::new_v4().to_string();
    let model = Uuid::new_v4().to_string();
    let mut write = source.begin_write().await.unwrap();
    sqlx::query("INSERT INTO credential_slots VALUES (?, ?, 'fingerprint', 'active', 1, 1)")
        .bind(&slot)
        .bind(&provider)
        .execute(write.connection())
        .await
        .unwrap();
    sqlx::query("UPDATE providers SET credential_slot_id = ?, remote_consent_fingerprint = 'private-consent' WHERE id = ?")
        .bind(&slot).bind(&provider).execute(write.connection()).await.unwrap();
    sqlx::query("INSERT INTO models(id, workspace_id, provider_id, upstream_id, display_name, source, created_at, updated_at) VALUES (?, ?, ?, 'gpt', 'GPT', 'manual', 1, 1)")
        .bind(&model).bind(&workspace).bind(&provider).execute(write.connection()).await.unwrap();
    sqlx::query("UPDATE settings SET remote_enabled = 1")
        .execute(write.connection())
        .await
        .unwrap();
    sqlx::query("UPDATE assistants SET model_id = ? WHERE is_default = 1")
        .bind(&model)
        .execute(write.connection())
        .await
        .unwrap();
    for (id, name, path) in [
        (&folder, "资料", json!(["资料"])),
        (&child, "项目", json!(["资料", "项目"])),
    ] {
        sqlx::query("INSERT INTO assistants(id, workspace_id, name, name_key, model_id, legacy_path_json, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 1, 1)")
            .bind(id).bind(&workspace).bind(name).bind(name).bind(&model).bind(path.to_string())
            .execute(write.connection()).await.unwrap();
    }
    let built_in = crate::chat::builtin_preset_id(source.workspace_info().id);
    sqlx::query("INSERT INTO conversations(id, workspace_id, assistant_id, title, preset_id, next_turn_no, created_at, updated_at, last_activity_at) VALUES (?, ?, ?, '备份对话', ?, 3, 1, 1, 1)")
        .bind(&conversation).bind(&workspace).bind(&child).bind(built_in.to_string())
        .execute(write.connection()).await.unwrap();
    sqlx::query("INSERT INTO drafts(conversation_id, body, version, updated_at) VALUES (?, '保留的草稿', 3, 1)")
        .bind(&conversation).execute(write.connection()).await.unwrap();
    sqlx::query("INSERT INTO turns VALUES (?, ?, 1, '旧问题', ?, 1), (?, ?, 2, '新问题', NULL, 1)")
        .bind(&turn)
        .bind(&conversation)
        .bind(&selected)
        .bind(&next)
        .bind(&conversation)
        .execute(write.connection())
        .await
        .unwrap();
    let legacy_plan = json!({
        "schemaVersion": 2, "policyVersion": 1, "projectionVersion": 1, "estimator": "test",
        "selectedTurns": 1, "params": {},
        "budget": {"inputLimitTokens": 4096, "reservedOutputTokens": 1024, "estimatedInputTokens": 20,
            "historyTurnLimit": 32, "inputLimitSource": "test"},
        "omitted": {"withoutSuccessfulAnswer": 0, "historyLimit": 0, "inputBudget": 0}
    });
    let mut plan = legacy_plan.clone();
    plan["policyVersion"] = json!(2);
    plan["budget"]["inputLimitTokens"] = Value::Null;
    plan["budget"]["inputLimitSource"] = json!("unbounded");
    let mut early_plan = legacy_plan;
    early_plan["selectedTurns"] = json!(0);
    for (id, turn_id, attempt, body, input_plan) in [
        (
            &selected,
            &turn,
            1,
            Some("重点搜索内容"),
            early_plan.to_string(),
        ),
        (&alternate, &turn, 2, Some("另一个版本"), "{}".to_owned()),
        (&active, &next, 1, None, plan.to_string()),
    ] {
        sqlx::query("INSERT INTO runs(id, conversation_id, turn_id, attempt_no, client_request_id, request_kind, request_digest, state, revision, body, model_id, provider_id, prepared_call_json, system_prompt, input_plan_json, created_at, updated_at, finished_at)
            VALUES (?, ?, ?, ?, ?, 'send', ?, ?, 2, ?, ?, ?, ?, '', ?, 1, 2, ?)")
            .bind(id).bind(&conversation).bind(turn_id).bind(attempt).bind(Uuid::new_v4().to_string()).bind("0".repeat(64))
            .bind(if body.is_some() { "succeeded" } else { "running" }).bind(body).bind(&model).bind(&provider)
            .bind(json!({"modelName": "GPT", "credentialSlotId": slot, "remoteConfirmed": true}).to_string())
            .bind(input_plan).bind(body.map(|_| 2)).execute(write.connection()).await.unwrap();
    }
    sqlx::query("INSERT INTO run_context_items VALUES (?, ?, 0, ?, ?)")
        .bind(&conversation)
        .bind(&active)
        .bind(&turn)
        .bind(&selected)
        .execute(write.connection())
        .await
        .unwrap();
    sqlx::query("INSERT INTO run_chunks VALUES (?, 2, '段落', 1), (?, 1, '中断', 1)")
        .bind(&active)
        .bind(&active)
        .execute(write.connection())
        .await
        .unwrap();
    write.commit().await.unwrap();

    sqlx::query("UPDATE runs SET reasoning = ? WHERE id = ?")
        .bind(json!({"text": "思考内容", "kind": "summary", "startedAt": 1, "endedAt": 2, "answerStartedAt": 2, "truncated": false}).to_string())
        .bind(&selected)
        .execute(source.pool())
        .await
        .unwrap();
    let backup = export(&source).await;
    let encoded = backup.to_string();
    for forbidden in [
        &slot,
        "credentialSlotId",
        "remoteConfirmed",
        "private-consent",
        "remoteEnabled",
        "searchDocuments",
    ] {
        assert!(!encoded.contains(forbidden));
    }
    let runs = backup["workspace"]["runs"].as_array().unwrap();
    let interrupted = runs.iter().find(|run| run["id"] == active).unwrap();
    assert_eq!(interrupted["state"], "interrupted");
    assert_eq!(interrupted["body"], "中断段落");
    assert_eq!(interrupted["preparedCall"]["modelName"], "GPT");
    assert_eq!(
        runs.iter().find(|run| run["id"] == selected).unwrap()["reasoning"]["text"],
        "思考内容"
    );
    let mut legacy = backup.clone();
    downgrade_empty_owners(&mut legacy);
    legacy["formatVersion"] = json!(1);
    legacy["workspace"]["settings"]["defaultModelId"] = json!(model);
    legacy["workspace"]["folders"] = json!([
        {"id": folder, "parentId": null, "name": "资料", "nameKey": "资料", "version": 1, "createdAt": 1, "updatedAt": 1},
        {"id": child, "parentId": folder, "name": "项目", "nameKey": "项目", "version": 1, "createdAt": 1, "updatedAt": 1}
    ]);
    let legacy_conversation = legacy["workspace"]["conversations"][0]
        .as_object_mut()
        .unwrap();
    legacy_conversation.remove("assistantId");
    legacy_conversation.insert("folderId".into(), json!(child));
    legacy_conversation.insert("modelId".into(), Value::Null);
    for run in legacy["workspace"]["runs"].as_array_mut().unwrap() {
        run.as_object_mut().unwrap().remove("reasoning");
    }
    let legacy_target = Infrastructure::open(&root.path().join("legacy-target"))
        .await
        .unwrap();
    let legacy_session = owner(&legacy_target);
    let legacy_preview = legacy_target
        .preview_restore(legacy_session, upload(&legacy))
        .await
        .unwrap();
    assert_eq!(legacy_preview.format_version, 1);
    legacy_target
        .commit_restore(legacy_session, command(&legacy_preview))
        .await
        .unwrap();
    let legacy_export = export(&legacy_target).await;
    let legacy_run = legacy_export["workspace"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["id"] == selected)
        .unwrap();
    let source_run = runs.iter().find(|run| run["id"] == selected).unwrap();
    assert_eq!(legacy_run["body"], source_run["body"]);
    assert_eq!(legacy_run["revision"], source_run["revision"]);
    assert!(legacy_run["reasoning"].is_null());
    let active_session = owner(&source);
    let active_preview = source
        .preview_restore(active_session, upload(&backup))
        .await
        .unwrap();
    assert!(matches!(
        source
            .commit_restore(active_session, command(&active_preview))
            .await,
        Err(BackupError::RunActive)
    ));
    assert_eq!(export(&source).await["workspace"], backup["workspace"]);

    let target_provider = target.create_provider(serde_json::from_value(json!({
        "name": "Previous", "protocol": "openai_chat_completions",
        "baseUrl": "https://example.com/v1", "connectionKind": "remote", "authKind": "bearer", "compatOptions": {}
    })).unwrap()).await.unwrap();
    target
        .put_credential(
            target_provider.id,
            target_provider.version,
            "dev10-test-credential".into(),
        )
        .await
        .unwrap();
    let previous_slot: String = sqlx::query_scalar("SELECT credential_slot_id FROM providers")
        .fetch_one(target.pool())
        .await
        .unwrap();
    let target_info = target.workspace_info();
    let session = owner(&target);
    let preview = target
        .preview_restore(session, upload(&backup))
        .await
        .unwrap();
    assert_eq!(preview.counts.assistants, 3);
    assert_eq!(preview.counts.runs, 3);
    assert_eq!(preview.counts.run_context_items, 1);
    let restored = target
        .commit_restore(session, command(&preview))
        .await
        .unwrap();
    assert_ne!(restored.epoch, target_info.epoch);
    assert_eq!(target.snapshot().await.unwrap().info.id, target_info.id);
    assert!(!target.snapshot().await.unwrap().settings.remote_enabled);
    assert_eq!(
        target
            .snapshot()
            .await
            .unwrap()
            .settings
            .default_model_id
            .unwrap()
            .to_string(),
        model
    );
    let presets = target.list_presets().await.unwrap();
    assert!(presets
        .iter()
        .any(|preset| preset.id == built_in && preset.builtin));
    let context = target
        .get_run_context(Uuid::parse_str(&active).unwrap())
        .await
        .unwrap();
    assert_eq!(context.items[0].source_run_id.to_string(), selected);
    let imported = export(&target).await;
    assert_eq!(backup["workspace"], imported["workspace"]);
    let results = target
        .search(SearchQuery {
            q: "重点搜索".into(),
            archived: None,
            assistant_id: None,
            cursor: None,
            limit: None,
        })
        .await
        .unwrap();
    assert!(results
        .items
        .iter()
        .any(|hit| hit.run_id.is_some_and(|id| id.to_string() == selected)));
    target.clean_orphaned_credentials().await;
    assert!(target
        .credential_for_slot(Uuid::parse_str(&previous_slot).unwrap())
        .is_none());
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM credential_cleanup")
        .fetch_one(target.pool())
        .await
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn invalid_stale_or_failed_restore_preserves_the_workspace() {
    let root = tempfile::tempdir().unwrap();
    let service = Infrastructure::open(root.path()).await.unwrap();
    let session = owner(&service);
    let mut backup = export(&service).await;
    backup["formatVersion"] = json!(4);
    assert!(matches!(
        service.preview_restore(session, upload(&backup)).await,
        Err(BackupError::UnsupportedFormat)
    ));
    let current = export(&service).await;
    downgrade_empty_owners(&mut backup);
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    backup["workspace"]["folders"] = json!([
        {"id": a, "parentId": b, "name": "a", "nameKey": "a", "version": 1, "createdAt": 1, "updatedAt": 1},
        {"id": b, "parentId": a, "name": "b", "nameKey": "b", "version": 1, "createdAt": 1, "updatedAt": 1},
    ]);
    assert!(matches!(
        service.preview_restore(session, upload(&backup)).await,
        Err(BackupError::Invalid(_))
    ));
    let backup = current;
    let preview = service
        .preview_restore(session, upload(&backup))
        .await
        .unwrap();
    assert!(matches!(
        service
            .commit_restore(owner(&service), command(&preview))
            .await,
        Err(BackupError::PreviewChanged)
    ));
    service
        .backups
        .pending
        .lock()
        .await
        .get_mut(&preview.restore_id)
        .unwrap()
        .expires = Instant::now();
    assert!(matches!(
        service.commit_restore(session, command(&preview)).await,
        Err(BackupError::PreviewChanged)
    ));
    let preview = service
        .preview_restore(session, upload(&backup))
        .await
        .unwrap();
    sqlx::query("UPDATE workspaces SET data_version = data_version + 1")
        .execute(service.pool())
        .await
        .unwrap();
    assert!(matches!(
        service.commit_restore(session, command(&preview)).await,
        Err(BackupError::PreviewChanged)
    ));

    let preview = service
        .preview_restore(session, upload(&backup))
        .await
        .unwrap();
    let before = service.snapshot().await.unwrap();
    sqlx::query("CREATE TRIGGER restore_test_failure BEFORE INSERT ON settings BEGIN SELECT RAISE(ABORT, 'injected failure'); END;")
        .execute(service.pool()).await.unwrap();
    assert!(matches!(
        service.commit_restore(session, command(&preview)).await,
        Err(BackupError::Storage(_))
    ));
    assert_eq!(service.snapshot().await.unwrap(), before);
    assert_eq!(export(&service).await["workspace"], backup["workspace"]);
}

#[tokio::test]
async fn sqlite_full_rolls_back_a_restore_after_deletion_started() {
    let root = tempfile::tempdir().unwrap();
    let service = Infrastructure::open(root.path()).await.unwrap();
    let owner = owner(&service);
    let original = service.snapshot().await.unwrap();
    let mut archive = export(&service).await;
    let conversation = Uuid::new_v4();
    archive["workspace"]["conversations"] = json!([{
        "id": conversation, "assistantId": service.workspace_info().id, "title": "Imported", "titleSource": "manual",
        "pinned": false, "archivedAt": null, "presetId": null, "systemPrompt": "",
        "params": {}, "historyTurnLimit": 32, "nextTurnNo": 1, "version": 1,
        "createdAt": 1, "updatedAt": 1, "lastActivityAt": 1
    }]);
    archive["workspace"]["drafts"] = json!([{
        "conversationId": conversation, "body": "a".repeat(crate::MAX_RUN_TEXT_BYTES),
        "version": 1, "updatedAt": 1
    }]);
    let preview = service
        .preview_restore(owner, upload(&archive))
        .await
        .unwrap();
    let pending = service
        .backups
        .pending
        .lock()
        .await
        .remove(&preview.restore_id)
        .unwrap();
    let mut connection = SqliteConnection::connect_with(&service.pool.connect_options())
        .await
        .unwrap();
    sqlx::query("ATTACH DATABASE ? AS incoming")
        .bind(pending.path.to_str().unwrap())
        .execute(&mut connection)
        .await
        .unwrap();
    let pages: i64 = sqlx::query_scalar("PRAGMA main.page_count")
        .fetch_one(&mut connection)
        .await
        .unwrap();
    let limit: i64 = sqlx::query_scalar(&format!("PRAGMA main.max_page_count = {pages}"))
        .fetch_one(&mut connection)
        .await
        .unwrap();
    assert_eq!(limit, pages);
    let result = service.replace_workspace(&mut connection, &pending).await;
    assert!(
        matches!(result, Err(BackupError::Storage(message)) if message.contains("database or disk is full"))
    );
    connection.close().await.unwrap();
    assert_eq!(service.snapshot().await.unwrap(), original);
    assert_eq!(
        export(&service).await["workspace"]["conversations"],
        json!([])
    );
}

#[tokio::test]
async fn backup_upload_accepts_exact_limit_and_rejects_one_byte_over() {
    for excess in [0, 1] {
        let blocks = BACKUP_MAX_BYTES / (1024 * 1024);
        let stream = futures_util::stream::iter(0..blocks)
            .map(|_| Ok(vec![b' '; 1024 * 1024]))
            .chain(futures_util::stream::once(
                async move { Ok(vec![b' '; excess]) },
            ));
        match receive_upload(Box::pin(stream)).await {
            Ok(file) => {
                assert_eq!(excess, 0);
                assert_eq!(file.metadata().unwrap().len(), BACKUP_MAX_BYTES);
            }
            Err(BackupError::TooLarge) => assert_eq!(excess, 1),
            Err(error) => panic!("{error}"),
        }
    }
}
