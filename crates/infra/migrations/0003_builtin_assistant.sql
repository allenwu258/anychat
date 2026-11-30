ALTER TABLE assistant_presets ADD COLUMN builtin INTEGER NOT NULL DEFAULT 0 CHECK (builtin IN (0, 1));

CREATE UNIQUE INDEX assistant_presets_builtin_idx ON assistant_presets(workspace_id) WHERE builtin = 1;
