use std::{
    fmt,
    io::{BufReader, Seek},
};

use anychat_core::{
    BackupError, ContextPlan, GenerationParams, ProviderWrite, RunUsage, BACKUP_FORMAT_VERSION,
};
use serde::{
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::storage;

#[derive(Clone, Copy)]
enum Kind {
    Id,
    Text,
    Number,
    Flag,
    Object,
    StringArray,
}

#[derive(Clone, Copy)]
struct Column {
    field: &'static str,
    sql: &'static str,
    kind: Kind,
    optional: bool,
}

macro_rules! columns {
    ($($field:ident : $kind:ident $(=> $sql:ident)? $([nullable $optional:literal])?),+ $(,)?) => {
        &[$(Column {
            field: stringify!($field), sql: columns!(@sql $field $($sql)?),
            kind: Kind::$kind, optional: false $(|| $optional)?,
        }),+]
    };
    (@sql $field:ident $sql:ident) => { stringify!($sql) };
    (@sql $field:ident) => { stringify!($field) };
}

#[derive(Clone, Copy)]
pub(super) struct Table {
    pub key: &'static str,
    pub name: &'static str,
    pub scoped: bool,
    columns: &'static [Column],
}

pub(super) const TABLES: &[Table] = &[
    Table {
        key: "settings",
        name: "settings",
        scoped: true,
        columns: columns![
            theme: Text,
            sendShortcut: Text => send_shortcut, version: Number, updatedAt: Number => updated_at,
        ],
    },
    Table {
        key: "providers",
        name: "providers",
        scoped: true,
        columns: columns![
            id: Id, presetId: Text => preset_id [nullable true], presetVersion: Number => preset_version [nullable true],
            name: Text, protocol: Text, baseUrl: Text => base_url, connectionKind: Text => connection_kind,
            authKind: Text => auth_kind, compatOptions: Object => compat_options_json,
            enabled: Flag, version: Number, executionRevision: Number => execution_revision,
            createdAt: Number => created_at, updatedAt: Number => updated_at, archivedAt: Number => archived_at [nullable true],
        ],
    },
    Table {
        key: "models",
        name: "models",
        scoped: true,
        columns: columns![
            id: Id, providerId: Id => provider_id, upstreamId: Text => upstream_id, displayName: Text => display_name,
            alias: Text [nullable true], source: Text, catalogPresence: Text => catalog_presence,
            routingState: Text => routing_state, chatMode: Text => chat_mode, capabilities: Object => capabilities_json,
            overrides: Object => overrides_json, enabled: Flag, version: Number, routeRevision: Number => route_revision,
            createdAt: Number => created_at, updatedAt: Number => updated_at, archivedAt: Number => archived_at [nullable true],
        ],
    },
    Table {
        key: "assistantPresets",
        name: "assistant_presets",
        scoped: true,
        columns: columns![
            id: Id, name: Text, systemPrompt: Text => system_prompt, defaultModelId: Id => default_model_id [nullable true],
            params: Object => params_json, version: Number, createdAt: Number => created_at, updatedAt: Number => updated_at,
            builtin: Flag,
        ],
    },
    Table {
        key: "assistants",
        name: "assistants",
        scoped: true,
        columns: columns![
            id: Id, name: Text, nameKey: Text => name_key, systemPrompt: Text => system_prompt,
            params: Object => params_json, modelId: Id => model_id [nullable true], modelRevision: Number => model_revision,
            isDefault: Flag => is_default, legacyPath: StringArray => legacy_path_json [nullable true],
            version: Number, createdAt: Number => created_at, updatedAt: Number => updated_at,
        ],
    },
    Table {
        key: "conversations",
        name: "conversations",
        scoped: true,
        columns: columns![
            id: Id, assistantId: Id => assistant_id, title: Text, titleSource: Text => title_source, pinned: Flag,
            archivedAt: Number => archived_at [nullable true],
            presetId: Id => preset_id [nullable true], systemPrompt: Text => system_prompt, params: Object => params_json,
            historyTurnLimit: Number => history_turn_limit, nextTurnNo: Number => next_turn_no, version: Number,
            createdAt: Number => created_at, updatedAt: Number => updated_at, lastActivityAt: Number => last_activity_at,
        ],
    },
    Table {
        key: "drafts",
        name: "drafts",
        scoped: false,
        columns: columns![
            conversationId: Id => conversation_id, body: Text, version: Number, updatedAt: Number => updated_at,
        ],
    },
    Table {
        key: "turns",
        name: "turns",
        scoped: false,
        columns: columns![
            id: Id, conversationId: Id => conversation_id, turnNo: Number => turn_no, userText: Text => user_text,
            selectedRunId: Id => selected_run_id [nullable true], createdAt: Number => created_at,
        ],
    },
    Table {
        key: "runs",
        name: "runs",
        scoped: false,
        columns: columns![
            id: Id, conversationId: Id => conversation_id, turnId: Id => turn_id, attemptNo: Number => attempt_no,
            clientRequestId: Id => client_request_id, requestKind: Text => request_kind, requestDigest: Text => request_digest,
            state: Text, dispatchState: Text => dispatch_state, revision: Number, body: Text,
            modelId: Id => model_id [nullable true], providerId: Id => provider_id [nullable true],
            preparedCall: Object => prepared_call_json, systemPrompt: Text => system_prompt, inputPlan: Object => input_plan_json,
            finishReason: Text => finish_reason [nullable true], errorCode: Text => error_code [nullable true],
            usage: Object => usage_json [nullable true], firstFragmentAt: Number => first_fragment_at [nullable true],
            createdAt: Number => created_at, updatedAt: Number => updated_at, startedAt: Number => started_at [nullable true],
            finishedAt: Number => finished_at, reasoning: Object [nullable true],
        ],
    },
    Table {
        key: "runContextItems",
        name: "run_context_items",
        scoped: false,
        columns: columns![
            conversationId: Id => conversation_id, runId: Id => run_id, position: Number,
            sourceTurnId: Id => source_turn_id, sourceRunId: Id => source_run_id,
        ],
    },
];

const LEGACY_SETTINGS: Table = Table {
    key: "settings",
    name: "settings",
    scoped: true,
    columns: columns![
        defaultModelId: Id => default_model_id [nullable true], theme: Text,
        sendShortcut: Text => send_shortcut, version: Number, updatedAt: Number => updated_at,
    ],
};
const LEGACY_FOLDERS: Table = Table {
    key: "folders",
    name: "folders",
    scoped: true,
    columns: columns![
        id: Id, parentId: Id => parent_id [nullable true], name: Text, nameKey: Text => name_key,
        version: Number, createdAt: Number => created_at, updatedAt: Number => updated_at,
    ],
};
const LEGACY_CONVERSATIONS: Table = Table {
    key: "conversations",
    name: "conversations",
    scoped: true,
    columns: columns![
        id: Id, folderId: Id => folder_id [nullable true], title: Text, titleSource: Text => title_source, pinned: Flag,
        archivedAt: Number => archived_at [nullable true], modelId: Id => model_id [nullable true],
        presetId: Id => preset_id [nullable true], systemPrompt: Text => system_prompt, params: Object => params_json,
        historyTurnLimit: Number => history_turn_limit, nextTurnNo: Number => next_turn_no, version: Number,
        createdAt: Number => created_at, updatedAt: Number => updated_at, lastActivityAt: Number => last_activity_at,
    ],
};

const LEGACY_TABLES: &[Table] = &[
    LEGACY_SETTINGS,
    TABLES[1],
    TABLES[2],
    TABLES[3],
    LEGACY_FOLDERS,
    LEGACY_CONVERSATIONS,
    TABLES[6],
    TABLES[7],
    TABLES[8],
    TABLES[9],
];

pub(super) fn tables(version: u32) -> &'static [Table] {
    if version < 3 {
        LEGACY_TABLES
    } else {
        TABLES
    }
}

// Only historical display metadata survives. The execution snapshot also contains credential bindings.
const CALL_FIELDS: &[&str] = &[
    "providerName",
    "modelName",
    "upstreamModelId",
    "protocol",
    "providerRevision",
    "modelRouteRevision",
];

impl Table {
    pub fn export_sql(&self) -> String {
        let fields = self.columns.iter().map(|column| {
            let sql = column.sql;
            let value = match sql {
                "prepared_call_json" => {
                    let safe = CALL_FIELDS.iter().map(|key| format!("'{key}', json_extract(prepared_call_json, '$.{key}')")).collect::<Vec<_>>().join(", ");
                    format!("json_object({safe})")
                }
                "state" => format!("CASE WHEN state IN ('queued','running') THEN 'interrupted' ELSE {sql} END"),
                "body" if self.name == "runs" => "COALESCE(body, (SELECT group_concat(text_delta, '' ORDER BY revision) FROM run_chunks WHERE run_id = runs.id), '')".into(),
                "error_code" => "CASE WHEN state IN ('queued','running') THEN 'RUN_INTERRUPTED' ELSE error_code END".into(),
                "finished_at" => "COALESCE(finished_at, updated_at)".into(),
                _ => match column.kind {
                    Kind::Flag => format!("json(CASE {sql} WHEN 1 THEN 'true' ELSE 'false' END)"),
                    Kind::Object | Kind::StringArray => format!("json({sql})"),
                    _ => sql.to_owned(),
                },
            };
            format!("'{}', {value}", column.field)
        }).collect::<Vec<_>>().join(", ");
        let order = match self.name {
            "drafts" => "conversation_id",
            "run_context_items" => "run_id, position",
            "settings" => "workspace_id",
            _ => "id",
        };
        format!(
            "SELECT json_object({fields}) FROM {} ORDER BY {order}",
            self.name
        )
    }

    fn column_names(&self) -> String {
        self.columns
            .iter()
            .map(|column| column.sql)
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn import_sql(&self) -> String {
        let (columns, workspace) = if self.scoped {
            ("workspace_id, ", "?2, ")
        } else {
            ("", "")
        };
        let values = self
            .columns
            .iter()
            .map(|column| format!("json_extract(?1, '$.{}')", column.field))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "INSERT INTO {} ({columns}{}) VALUES ({workspace}{values})",
            self.name,
            self.column_names()
        )
    }

    pub fn copy_sql(&self) -> String {
        let (columns, workspace) = if self.scoped {
            ("workspace_id, ", "?1, ")
        } else {
            ("", "")
        };
        let names = self.column_names();
        let table = self.name;
        format!("INSERT INTO main.{table} ({columns}{names}) SELECT {workspace}{names} FROM incoming.{table}")
    }

    fn validate(&self, row: &Map<String, Value>) -> Result<(), String> {
        if row.len() != self.columns.len() {
            return Err(format!("unexpected fields in {}", self.key));
        }
        for column in self.columns {
            let valid = row.get(column.field).is_some_and(|value| {
                (column.optional && value.is_null())
                    || match column.kind {
                        Kind::Id => value.as_str().is_some_and(|id| {
                            Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
                        }),
                        Kind::Text => value.is_string(),
                        Kind::Number => value.is_i64(),
                        Kind::Flag => value.is_boolean(),
                        Kind::Object => value.is_object(),
                        Kind::StringArray => value
                            .as_array()
                            .is_some_and(|items| items.iter().all(Value::is_string)),
                    }
            });
            if !valid {
                return Err(format!("invalid {}.{}", self.key, column.field));
            }
        }
        self.validate_record(row)
            .then_some(())
            .ok_or_else(|| format!("invalid {} record", self.key))
    }

    fn validate_record(&self, row: &Map<String, Value>) -> bool {
        match self.name {
            "providers" => {
                let Ok(provider) = serde_json::from_value::<ProviderWrite>(Value::Object(
                    [
                        "name",
                        "protocol",
                        "baseUrl",
                        "connectionKind",
                        "authKind",
                        "compatOptions",
                        "enabled",
                        "presetId",
                        "presetVersion",
                    ]
                    .into_iter()
                    .map(|key| (key.to_owned(), row[key].clone()))
                    .collect(),
                )) else {
                    return false;
                };
                crate::providers::validate_provider_write(provider).is_ok_and(|value| {
                    row["baseUrl"] == value.base_url && row["name"] == value.name
                })
            }
            "folders" | "assistants" => {
                let name = row["name"].as_str().unwrap_or_default();
                crate::workspace::clean_label(name, 160).is_ok_and(|clean| clean == name)
                    && row["nameKey"] == crate::workspace::name_key(name)
                    && (self.name != "assistants"
                        || row["systemPrompt"]
                            .as_str()
                            .is_some_and(crate::chat::valid_text))
            }
            "assistant_presets" | "conversations" => {
                serde_json::from_value::<GenerationParams>(row["params"].clone())
                    .is_ok_and(GenerationParams::is_valid)
            }
            "runs" => validate_run(row),
            _ => true,
        }
    }
}

fn validate_run(row: &Map<String, Value>) -> bool {
    let call = row["preparedCall"].as_object().expect("validated object");
    let plan = row["inputPlan"].as_object().expect("validated object");
    let digest = row["requestDigest"].as_str().unwrap_or_default();
    matches!(
        row["state"].as_str(),
        Some("succeeded" | "stopped" | "failed" | "interrupted")
    ) && digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        && call.iter().all(|(key, value)| {
            CALL_FIELDS.contains(&key.as_str())
                && (value.is_null()
                    || if key.ends_with("Revision") {
                        value.as_i64().is_some_and(|version| version > 0)
                    } else {
                        value.is_string()
                    })
        })
        && (plan.is_empty()
            || (plan.get("schemaVersion").and_then(Value::as_u64) == Some(2)
                && serde_json::from_value::<ContextPlan>(row["inputPlan"].clone()).is_ok_and(
                    |plan| {
                        plan.params.is_valid()
                            && matches!(plan.policy_version, 1..=3)
                            && plan.projection_version == 1
                    },
                )))
        && (row["reasoning"].is_null()
            || (row["reasoning"].get("endedAt").is_some()
                && row["reasoning"].get("answerStartedAt").is_some()
                && serde_json::from_value::<crate::runs::StoredReasoning>(
                    row["reasoning"].clone(),
                )
                .is_ok_and(|reasoning| reasoning.is_valid())))
        && (row["usage"].is_null()
            || serde_json::from_value::<RunUsage>(row["usage"].clone()).is_ok())
}

pub(super) struct Record(pub usize, pub String);

pub(super) fn version(file: &mut std::fs::File) -> Result<u32, BackupError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Header {
        format_version: u32,
    }

    // Read only the header fields and skip the workspace without buffering it.
    let header: Header =
        serde_json::from_reader(BufReader::new(&mut *file)).map_err(parse_error)?;
    if !(1..=BACKUP_FORMAT_VERSION).contains(&header.format_version) {
        return Err(BackupError::UnsupportedFormat);
    }
    file.rewind().map_err(storage)?;
    Ok(header.format_version)
}

fn parse_error(error: serde_json::Error) -> BackupError {
    if error.is_io() {
        storage(error)
    } else {
        BackupError::Invalid(error.to_string())
    }
}

pub(super) fn read(
    file: std::fs::File,
    sender: mpsc::Sender<Record>,
    version: u32,
) -> Result<(), BackupError> {
    let mut parser = serde_json::Deserializer::from_reader(BufReader::new(file));
    (&mut parser)
        .deserialize_map(BackupVisitor {
            sender: &sender,
            version,
        })
        .and_then(|()| parser.end())
        .map_err(parse_error)
}

struct BackupVisitor<'a> {
    sender: &'a mpsc::Sender<Record>,
    version: u32,
}

impl<'de> Visitor<'de> for BackupVisitor<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a workspace backup object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let (mut version, mut exported, mut workspace) = (false, false, false);
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "formatVersion" if !version => {
                    version = true;
                    if map.next_value::<u32>()? != self.version {
                        return Err(de::Error::custom("unsupported formatVersion"));
                    }
                }
                "exportedAt" if !exported => {
                    exported = true;
                    if map.next_value::<i64>()? < 0 {
                        return Err(de::Error::custom("invalid exportedAt"));
                    }
                }
                "workspace" if !workspace => {
                    workspace = true;
                    map.next_value_seed(WorkspaceVisitor(self.sender, self.version))?;
                }
                _ => return Err(de::Error::custom("unknown or repeated backup field")),
            }
        }
        if version && exported && workspace {
            Ok(())
        } else {
            Err(de::Error::custom("incomplete backup"))
        }
    }
}

struct WorkspaceVisitor<'a>(&'a mpsc::Sender<Record>, u32);
impl<'de> DeserializeSeed<'de> for WorkspaceVisitor<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, parser: D) -> Result<(), D::Error> {
        parser.deserialize_map(self)
    }
}
impl<'de> Visitor<'de> for WorkspaceVisitor<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("workspace records")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let tables = tables(self.1);
        let mut seen = vec![false; tables.len()];
        while let Some(key) = map.next_key::<String>()? {
            let index = tables
                .iter()
                .position(|table| table.key == key)
                .ok_or_else(|| de::Error::custom("unknown workspace field"))?;
            if std::mem::replace(&mut seen[index], true) {
                return Err(de::Error::custom("repeated workspace field"));
            }
            let rows = Rows {
                index,
                sender: self.0,
                version: self.1,
            };
            if key == "settings" {
                rows.send(map.next_value::<Map<String, Value>>()?)?;
            } else {
                map.next_value_seed(rows)?;
            }
        }
        if seen.into_iter().all(|present| present) {
            Ok(())
        } else {
            Err(de::Error::custom("incomplete workspace"))
        }
    }
}

struct Rows<'a> {
    index: usize,
    sender: &'a mpsc::Sender<Record>,
    version: u32,
}
impl Rows<'_> {
    fn send<E: de::Error>(&self, mut value: Map<String, Value>) -> Result<(), E> {
        let table = &tables(self.version)[self.index];
        if self.version == 1
            && table.name == "runs"
            && value.insert("reasoning".into(), Value::Null).is_some()
        {
            return Err(E::custom("unexpected reasoning field in v1 backup"));
        }
        table.validate(&value).map_err(E::custom)?;
        let json = serde_json::to_string(&value).map_err(E::custom)?;
        self.sender
            .blocking_send(Record(self.index, json))
            .map_err(|_| E::custom("validation ended"))
    }
}
impl<'de> DeserializeSeed<'de> for Rows<'_> {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(self, parser: D) -> Result<(), D::Error> {
        parser.deserialize_seq(self)
    }
}
impl<'de> Visitor<'de> for Rows<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of backup records")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(row) = seq.next_element()? {
            self.send(row)?;
        }
        Ok(())
    }
}
