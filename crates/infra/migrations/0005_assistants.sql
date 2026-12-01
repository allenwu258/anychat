-- Replace the conversation parent table without firing cascades on its history.
-- The migration runner temporarily disables foreign keys on its private connection
-- and checks all relationships before committing the upgrade.
CREATE TABLE assistants (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK (length(trim(name)) > 0),
    name_key TEXT NOT NULL CHECK (length(name_key) > 0),
    system_prompt TEXT NOT NULL DEFAULT '',
    params_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(params_json) AND json_type(params_json) = 'object'),
    model_id TEXT,
    is_default INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0, 1)),
    legacy_path_json TEXT CHECK (json_valid(legacy_path_json) AND json_type(legacy_path_json) = 'array'),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    model_revision INTEGER NOT NULL DEFAULT 1 CHECK (model_revision >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (workspace_id, id),
    FOREIGN KEY (workspace_id, model_id) REFERENCES models(workspace_id, id)
) STRICT;

CREATE UNIQUE INDEX assistants_default_idx ON assistants(workspace_id) WHERE is_default = 1;
CREATE INDEX assistants_list_idx ON assistants(workspace_id, is_default DESC, name_key, id);

WITH RECURSIVE paths(id, path) AS (
    SELECT id, json_array(name) FROM folders WHERE parent_id IS NULL
    UNION ALL
    SELECT f.id, json_insert(p.path, '$[#]', f.name)
    FROM folders f JOIN paths p ON p.id = f.parent_id
)
INSERT INTO assistants (id, workspace_id, name, name_key, legacy_path_json, created_at, updated_at)
SELECT f.id, f.workspace_id, f.name, f.name_key, p.path, f.created_at, f.updated_at
FROM folders f LEFT JOIN paths p ON p.id = f.id;

-- A malformed legacy tree must roll back the complete migration.
CREATE TEMP TABLE assistant_migration_check (valid INTEGER NOT NULL CHECK (valid = 1));
INSERT INTO assistant_migration_check
SELECT NOT EXISTS (SELECT 1 FROM assistants WHERE legacy_path_json IS NULL);
DROP TABLE assistant_migration_check;

INSERT INTO assistants (id, workspace_id, name, name_key, is_default, created_at, updated_at)
SELECT CASE WHEN EXISTS (SELECT 1 FROM folders WHERE folders.id = w.id)
    THEN lower(hex(randomblob(4)) || '-' || hex(randomblob(2)) || '-4' ||
        substr(hex(randomblob(2)), 2) || '-8' || substr(hex(randomblob(2)), 2) || '-' || hex(randomblob(6)))
    ELSE w.id END,
    w.id, '默认助手', '默认助手', 1, w.created_at, w.created_at
FROM workspaces w;

WITH owned AS MATERIALIZED (
    SELECT c.*, COALESCE(c.folder_id, a.id) AS owner_id
    FROM conversations c JOIN assistants a ON a.workspace_id = c.workspace_id AND a.is_default = 1
), ranked AS (
    SELECT id, owner_id, model_id,
        row_number() OVER (PARTITION BY owner_id ORDER BY last_activity_at DESC, id DESC) AS rank
    FROM owned
), prompts AS (
    SELECT owner_id, CASE WHEN min(system_prompt) = max(system_prompt) THEN min(system_prompt) ELSE '' END AS prompt
    FROM owned GROUP BY owner_id
)
UPDATE assistants AS a
SET model_id = COALESCE(
        (SELECT r.model_id FROM ranked c JOIN runs r ON r.conversation_id = c.id
         JOIN models m ON m.id = r.model_id AND m.workspace_id = a.workspace_id
         WHERE c.owner_id = a.id AND c.rank = 1
           AND r.turn_id = (SELECT t.id FROM turns t WHERE t.conversation_id = c.id ORDER BY t.turn_no DESC LIMIT 1)
         ORDER BY r.attempt_no DESC LIMIT 1),
        (SELECT c.model_id FROM ranked c WHERE c.owner_id = a.id AND c.rank = 1),
        (SELECT s.default_model_id FROM settings s WHERE s.workspace_id = a.workspace_id AND a.is_default = 1)
    ),
    system_prompt = COALESCE((SELECT prompt FROM prompts WHERE owner_id = a.id), '');

CREATE TABLE conversations_new (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    assistant_id TEXT NOT NULL,
    title TEXT NOT NULL,
    title_source TEXT NOT NULL DEFAULT 'placeholder' CHECK (title_source IN ('placeholder', 'first_message', 'manual')),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    archived_at INTEGER,
    preset_id TEXT REFERENCES assistant_presets(id) ON DELETE SET NULL,
    system_prompt TEXT NOT NULL DEFAULT '',
    params_json TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(params_json) AND json_type(params_json) = 'object'),
    history_turn_limit INTEGER NOT NULL DEFAULT 32 CHECK (history_turn_limit BETWEEN 0 AND 256),
    next_turn_no INTEGER NOT NULL DEFAULT 1 CHECK (next_turn_no >= 1),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    last_activity_at INTEGER NOT NULL,
    FOREIGN KEY (workspace_id, assistant_id) REFERENCES assistants(workspace_id, id) ON DELETE RESTRICT
) STRICT;

INSERT INTO conversations_new (id, workspace_id, assistant_id, title, title_source, pinned, archived_at,
    preset_id, system_prompt, params_json, history_turn_limit, next_turn_no, version, created_at, updated_at, last_activity_at)
SELECT c.id, c.workspace_id, COALESCE(c.folder_id, a.id), c.title, c.title_source, c.pinned, c.archived_at,
    c.preset_id, c.system_prompt, c.params_json, c.history_turn_limit, c.next_turn_no, c.version, c.created_at, c.updated_at, c.last_activity_at
FROM conversations c LEFT JOIN assistants a ON a.workspace_id = c.workspace_id AND a.is_default = 1;

DROP TABLE conversations;
ALTER TABLE conversations_new RENAME TO conversations;
DROP TABLE folders;

CREATE INDEX conversations_assistant_page_idx ON conversations(
    workspace_id, assistant_id, (archived_at IS NOT NULL), pinned DESC, last_activity_at DESC, id DESC
);
CREATE INDEX conversations_global_page_idx ON conversations(
    workspace_id, (archived_at IS NOT NULL), pinned DESC, last_activity_at DESC, id DESC
);
CREATE INDEX conversations_preset_idx ON conversations(preset_id);

CREATE TABLE conversation_creations (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    request_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    assistant_id TEXT NOT NULL,
    title TEXT,
    PRIMARY KEY (workspace_id, request_id)
) STRICT;

CREATE TABLE settings_new (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    remote_enabled INTEGER NOT NULL DEFAULT 0 CHECK (remote_enabled IN (0, 1)),
    theme TEXT NOT NULL DEFAULT 'system' CHECK (theme IN ('system', 'light', 'dark')),
    send_shortcut TEXT NOT NULL DEFAULT 'enter' CHECK (send_shortcut IN ('enter', 'ctrl_enter')),
    version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    updated_at INTEGER NOT NULL
) STRICT;
INSERT INTO settings_new (workspace_id, remote_enabled, theme, send_shortcut, version, updated_at)
SELECT workspace_id, remote_enabled, theme, send_shortcut, version, updated_at FROM settings;
DROP TABLE settings;
ALTER TABLE settings_new RENAME TO settings;
UPDATE workspaces SET data_version = data_version + 1;
