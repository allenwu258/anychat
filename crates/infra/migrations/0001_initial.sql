-- AnyChat P0 SQLite reference migration.
-- Enable foreign_keys on every connection before running migrations or queries.

CREATE TABLE workspaces (
    id TEXT PRIMARY KEY,
    singleton INTEGER NOT NULL DEFAULT 1 UNIQUE CHECK (singleton = 1),
    epoch TEXT NOT NULL UNIQUE,
    data_version INTEGER NOT NULL DEFAULT 1 CHECK (data_version >= 1),
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE providers (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    preset_id TEXT,
    preset_version INTEGER CHECK (preset_version >= 1),
    name TEXT NOT NULL CHECK (length(trim(name)) > 0),
    protocol TEXT NOT NULL CHECK (protocol IN (
        'openai_chat_completions', 'openai_responses', 'anthropic_messages',
        'gemini_generate_content', 'ollama_chat'
    )),
    base_url TEXT NOT NULL,
    connection_kind TEXT NOT NULL CHECK (connection_kind IN ('local', 'remote')),
    auth_kind TEXT NOT NULL CHECK (auth_kind IN ('none', 'bearer', 'anthropic_api_key', 'gemini_api_key')),
    credential_slot_id TEXT,
    remote_consent_fingerprint TEXT,
    compat_options_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(compat_options_json) AND json_type(compat_options_json) = 'object'),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    execution_revision INTEGER NOT NULL DEFAULT 1 CHECK (execution_revision >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    archived_at INTEGER,
    UNIQUE (workspace_id, id),
    FOREIGN KEY (id, credential_slot_id) REFERENCES credential_slots(provider_id, id)
        DEFERRABLE INITIALLY DEFERRED,
    CHECK ((preset_id IS NULL) = (preset_version IS NULL)),
    CHECK (archived_at IS NULL OR enabled = 0),
    CHECK (auth_kind <> 'none' OR credential_slot_id IS NULL),
    CHECK (connection_kind = 'remote' OR remote_consent_fingerprint IS NULL)
) STRICT;

CREATE TABLE credential_slots (
    id TEXT PRIMARY KEY,
    provider_id TEXT NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    binding_fingerprint TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'active', 'delete_pending')),
    created_at INTEGER NOT NULL,
    changed_at INTEGER NOT NULL,
    UNIQUE (provider_id, id)
) STRICT;

CREATE INDEX credential_slots_cleanup_idx ON credential_slots(status, changed_at);
CREATE UNIQUE INDEX credential_slots_active_idx ON credential_slots(provider_id) WHERE status = 'active';

CREATE TABLE credential_cleanup (
    slot_id TEXT PRIMARY KEY,
    queued_at INTEGER NOT NULL
) STRICT;

CREATE TABLE models (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    upstream_id TEXT NOT NULL CHECK (length(upstream_id) > 0),
    display_name TEXT NOT NULL,
    alias TEXT,
    source TEXT NOT NULL CHECK (source IN ('manual', 'discovered', 'both', 'preset')),
    catalog_presence TEXT NOT NULL DEFAULT 'unknown' CHECK (catalog_presence IN ('unknown', 'listed', 'missing')),
    routing_state TEXT NOT NULL DEFAULT 'ready' CHECK (routing_state IN ('ready', 'needs_review')),
    chat_mode TEXT NOT NULL DEFAULT 'unknown' CHECK (chat_mode IN ('supported', 'manual_unverified', 'unsupported', 'unknown')),
    capabilities_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(capabilities_json) AND json_type(capabilities_json) = 'object'),
    overrides_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(overrides_json) AND json_type(overrides_json) = 'object'),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    route_revision INTEGER NOT NULL DEFAULT 1 CHECK (route_revision >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    archived_at INTEGER,
    UNIQUE (workspace_id, id),
    UNIQUE (provider_id, id),
    UNIQUE (provider_id, upstream_id),
    FOREIGN KEY (workspace_id, provider_id) REFERENCES providers(workspace_id, id) ON DELETE CASCADE,
    CHECK (archived_at IS NULL OR enabled = 0)
) STRICT;

CREATE INDEX models_provider_list_idx ON models(provider_id, archived_at, enabled, id);

CREATE TABLE provider_catalog_snapshots (
    provider_id TEXT PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    execution_revision INTEGER NOT NULL CHECK (execution_revision >= 1),
    fetched_at INTEGER NOT NULL,
    items_json TEXT NOT NULL CHECK (json_valid(items_json) AND json_type(items_json) = 'array')
) STRICT;

CREATE TABLE provider_checks (
    id TEXT PRIMARY KEY,
    provider_id TEXT NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    model_id TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('connection', 'generation')),
    execution_revision INTEGER NOT NULL CHECK (execution_revision >= 1),
    model_route_revision INTEGER CHECK (model_route_revision >= 1),
    probe_version INTEGER NOT NULL CHECK (probe_version >= 1),
    config_signature TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('passed', 'failed', 'unavailable')),
    result_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(result_json) AND json_type(result_json) = 'object'),
    checked_at INTEGER NOT NULL,
    FOREIGN KEY (provider_id, model_id) REFERENCES models(provider_id, id) ON DELETE CASCADE,
    CHECK (
        (kind = 'connection' AND model_id IS NULL AND model_route_revision IS NULL)
        OR (kind = 'generation' AND model_id IS NOT NULL AND model_route_revision IS NOT NULL)
    )
) STRICT;

CREATE INDEX provider_checks_lookup_idx
    ON provider_checks(provider_id, kind, model_id, config_signature, checked_at DESC, id DESC);

CREATE TABLE settings (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    remote_enabled INTEGER NOT NULL DEFAULT 0 CHECK (remote_enabled IN (0, 1)),
    default_model_id TEXT,
    theme TEXT NOT NULL DEFAULT 'system' CHECK (theme IN ('system', 'light', 'dark')),
    send_shortcut TEXT NOT NULL DEFAULT 'enter' CHECK (send_shortcut IN ('enter', 'ctrl_enter')),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (workspace_id, default_model_id) REFERENCES models(workspace_id, id)
        DEFERRABLE INITIALLY DEFERRED
) STRICT;

CREATE TABLE assistant_presets (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK (length(trim(name)) > 0),
    system_prompt TEXT NOT NULL DEFAULT '',
    default_model_id TEXT,
    params_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(params_json) AND json_type(params_json) = 'object'),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (workspace_id, id),
    FOREIGN KEY (workspace_id, default_model_id) REFERENCES models(workspace_id, id)
        DEFERRABLE INITIALLY DEFERRED
) STRICT;

CREATE TABLE folders (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    parent_id TEXT,
    name TEXT NOT NULL CHECK (length(trim(name)) > 0),
    name_key TEXT NOT NULL CHECK (length(name_key) > 0),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (workspace_id, id),
    FOREIGN KEY (workspace_id, parent_id) REFERENCES folders(workspace_id, id) ON DELETE RESTRICT,
    CHECK (parent_id IS NULL OR parent_id <> id)
) STRICT;

CREATE UNIQUE INDEX folders_root_name_idx ON folders(workspace_id, name_key) WHERE parent_id IS NULL;
CREATE UNIQUE INDEX folders_child_name_idx ON folders(workspace_id, parent_id, name_key) WHERE parent_id IS NOT NULL;
CREATE INDEX folders_list_idx ON folders(workspace_id, parent_id, name_key, id);

CREATE TABLE conversations (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    folder_id TEXT,
    title TEXT NOT NULL,
    title_source TEXT NOT NULL DEFAULT 'placeholder' CHECK (title_source IN ('placeholder', 'first_message', 'manual')),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    archived_at INTEGER,
    model_id TEXT,
    preset_id TEXT REFERENCES assistant_presets(id) ON DELETE SET NULL,
    system_prompt TEXT NOT NULL DEFAULT '',
    params_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(params_json) AND json_type(params_json) = 'object'),
    history_turn_limit INTEGER NOT NULL DEFAULT 32 CHECK (history_turn_limit BETWEEN 0 AND 256),
    next_turn_no INTEGER NOT NULL DEFAULT 1 CHECK (next_turn_no >= 1),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    last_activity_at INTEGER NOT NULL,
    FOREIGN KEY (workspace_id, folder_id) REFERENCES folders(workspace_id, id) ON DELETE RESTRICT,
    FOREIGN KEY (workspace_id, model_id) REFERENCES models(workspace_id, id)
        DEFERRABLE INITIALLY DEFERRED
) STRICT;

CREATE INDEX conversations_folder_page_idx ON conversations(
    workspace_id, folder_id, (archived_at IS NOT NULL), pinned DESC, last_activity_at DESC, id DESC
);
CREATE INDEX conversations_global_page_idx ON conversations(
    workspace_id, (archived_at IS NOT NULL), pinned DESC, last_activity_at DESC, id DESC
);
CREATE INDEX conversations_preset_idx ON conversations(preset_id);

CREATE TABLE drafts (
    conversation_id TEXT PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
    body TEXT NOT NULL DEFAULT '',
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE turns (
    id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    turn_no INTEGER NOT NULL CHECK (turn_no >= 1),
    user_text TEXT NOT NULL CHECK (length(user_text) > 0),
    selected_run_id TEXT,
    created_at INTEGER NOT NULL,
    UNIQUE (conversation_id, id),
    UNIQUE (conversation_id, turn_no),
    FOREIGN KEY (conversation_id, id, selected_run_id)
        REFERENCES runs(conversation_id, turn_id, id) DEFERRABLE INITIALLY DEFERRED
) STRICT;

CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    attempt_no INTEGER NOT NULL CHECK (attempt_no >= 1),
    client_request_id TEXT NOT NULL,
    request_kind TEXT NOT NULL CHECK (request_kind IN ('send', 'regenerate')),
    request_digest TEXT NOT NULL CHECK (length(request_digest) = 64),
    state TEXT NOT NULL DEFAULT 'queued' CHECK (state IN (
        'queued', 'running', 'succeeded', 'stopped', 'failed', 'interrupted'
    )),
    dispatch_state TEXT NOT NULL DEFAULT 'not_attempted' CHECK (dispatch_state IN (
        'not_attempted', 'attempted', 'response_observed'
    )),
    revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
    body TEXT,
    model_id TEXT REFERENCES models(id) ON DELETE SET NULL,
    provider_id TEXT REFERENCES providers(id) ON DELETE SET NULL,
    prepared_call_json TEXT NOT NULL CHECK (json_valid(prepared_call_json) AND json_type(prepared_call_json) = 'object'),
    system_prompt TEXT NOT NULL,
    input_plan_json TEXT NOT NULL CHECK (json_valid(input_plan_json) AND json_type(input_plan_json) = 'object'),
    finish_reason TEXT,
    error_code TEXT,
    usage_json TEXT CHECK (
        usage_json IS NULL OR (json_valid(usage_json) AND json_type(usage_json) = 'object')
    ),
    upstream_request_id TEXT,
    first_fragment_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    started_at INTEGER,
    finished_at INTEGER,
    UNIQUE (conversation_id, id),
    UNIQUE (conversation_id, turn_id, id),
    UNIQUE (conversation_id, client_request_id),
    UNIQUE (turn_id, attempt_no),
    FOREIGN KEY (conversation_id, turn_id) REFERENCES turns(conversation_id, id) ON DELETE CASCADE,
    CHECK (
        (state IN ('queued', 'running') AND body IS NULL AND finished_at IS NULL)
        OR (state IN ('succeeded', 'stopped', 'failed', 'interrupted') AND body IS NOT NULL AND finished_at IS NOT NULL)
    )
) STRICT;

CREATE UNIQUE INDEX runs_active_conversation_idx ON runs(conversation_id)
    WHERE state IN ('queued', 'running');
CREATE INDEX runs_state_queue_idx ON runs(state, created_at, id);
CREATE INDEX runs_provider_idx ON runs(provider_id);
CREATE INDEX runs_model_idx ON runs(model_id);

CREATE TABLE run_chunks (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    text_delta TEXT NOT NULL CHECK (length(text_delta) > 0),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (run_id, revision)
) STRICT;

CREATE TABLE run_context_items (
    conversation_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    position INTEGER NOT NULL CHECK (position >= 0),
    source_turn_id TEXT NOT NULL,
    source_run_id TEXT NOT NULL,
    PRIMARY KEY (run_id, position),
    UNIQUE (run_id, source_turn_id),
    FOREIGN KEY (conversation_id, run_id) REFERENCES runs(conversation_id, id) ON DELETE CASCADE,
    FOREIGN KEY (conversation_id, source_turn_id, source_run_id)
        REFERENCES runs(conversation_id, turn_id, id) DEFERRABLE INITIALLY DEFERRED
) STRICT;

CREATE INDEX run_context_source_idx ON run_context_items(conversation_id, source_turn_id, source_run_id);

CREATE TABLE search_documents (
    id INTEGER PRIMARY KEY,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    turn_id TEXT,
    run_id TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('title', 'user', 'assistant')),
    normalized_text TEXT NOT NULL,
    activity_at INTEGER NOT NULL,
    FOREIGN KEY (conversation_id, turn_id) REFERENCES turns(conversation_id, id) ON DELETE CASCADE,
    FOREIGN KEY (conversation_id, turn_id, run_id) REFERENCES runs(conversation_id, turn_id, id) ON DELETE CASCADE,
    CHECK (
        (kind = 'title' AND turn_id IS NULL AND run_id IS NULL)
        OR (kind = 'user' AND turn_id IS NOT NULL AND run_id IS NULL)
        OR (kind = 'assistant' AND turn_id IS NOT NULL AND run_id IS NOT NULL)
    )
) STRICT;

CREATE UNIQUE INDEX search_title_idx ON search_documents(conversation_id) WHERE kind = 'title';
CREATE UNIQUE INDEX search_user_idx ON search_documents(turn_id) WHERE kind = 'user';
CREATE UNIQUE INDEX search_assistant_idx ON search_documents(run_id) WHERE kind = 'assistant';
CREATE INDEX search_conversation_idx ON search_documents(conversation_id, turn_id, run_id);
CREATE INDEX search_activity_idx ON search_documents(activity_at DESC, id DESC);

CREATE VIRTUAL TABLE search_fts USING fts5(
    normalized_text, content='search_documents', content_rowid='id',
    tokenize='trigram case_sensitive 1'
);

CREATE TRIGGER search_documents_insert AFTER INSERT ON search_documents BEGIN
    INSERT INTO search_fts(rowid, normalized_text) VALUES (new.id, new.normalized_text);
END;

CREATE TRIGGER search_documents_delete AFTER DELETE ON search_documents BEGIN
    INSERT INTO search_fts(search_fts, rowid, normalized_text)
    VALUES ('delete', old.id, old.normalized_text);
END;

CREATE TRIGGER search_documents_update AFTER UPDATE OF normalized_text ON search_documents BEGIN
    INSERT INTO search_fts(search_fts, rowid, normalized_text)
    VALUES ('delete', old.id, old.normalized_text);
    INSERT INTO search_fts(rowid, normalized_text) VALUES (new.id, new.normalized_text);
END;
