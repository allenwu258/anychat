use anychat_core::{
    Highlight, MarkdownExport, Page, SearchHit, SearchQuery, SearchService, WorkspaceError,
};
use async_trait::async_trait;
use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::{pool::PoolConnection, Connection, QueryBuilder, Sqlite, SqliteConnection};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;
use uuid::Uuid;

use crate::{
    workspace::{page_limit, require_folder, storage},
    Infrastructure,
};

pub(crate) fn normalize_search(text: &str) -> String {
    text.nfc()
        .case_fold()
        .nfc()
        .map(|ch| if ch == '\0' { '\u{fffd}' } else { ch })
        .collect()
}

pub(crate) async fn index_answer(
    connection: &mut SqliteConnection,
    conversation: &str,
    turn: &str,
    run: &str,
    body: &str,
    activity: i64,
) -> Result<(), sqlx::Error> {
    if body.is_empty() {
        return Ok(());
    }
    sqlx::query("INSERT INTO search_documents (conversation_id, turn_id, run_id, kind, normalized_text, activity_at) VALUES (?, ?, ?, 'assistant', ?, ?) ON CONFLICT(run_id) WHERE kind = 'assistant' DO UPDATE SET normalized_text = excluded.normalized_text, activity_at = excluded.activity_at")
        .bind(conversation).bind(turn).bind(run).bind(normalize_search(body)).bind(activity)
        .execute(connection).await?;
    Ok(())
}

impl Infrastructure {
    pub(crate) async fn initialize_search_projection(&self) -> Result<(), sqlx::Error> {
        let mut write = self.begin_write().await?;
        let connection = write.connection();
        let ready: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM search_projection WHERE version = 1)")
                .fetch_one(&mut *connection)
                .await?;
        if ready {
            return write.commit().await;
        }
        rebuild_search_projection(connection).await?;
        write.commit().await
    }
}

pub(crate) async fn rebuild_search_projection(
    connection: &mut SqliteConnection,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM search_documents")
        .execute(&mut *connection)
        .await?;
    let sources = [
            "SELECT id AS source, id, NULL, NULL, title, last_activity_at FROM conversations",
            "SELECT id AS source, conversation_id, id, NULL, user_text, created_at FROM turns",
            "SELECT id AS source, conversation_id, turn_id, id, body, COALESCE(finished_at,updated_at) FROM runs WHERE body IS NOT NULL AND body <> ''",
        ];
    for (kind, source) in ["title", "user", "assistant"].into_iter().zip(sources) {
        let mut cursor = String::new();
        loop {
            let statement =
                format!("SELECT * FROM ({source}) WHERE source > ? ORDER BY source LIMIT 8");
            let rows: Vec<ProjectionSource> = sqlx::query_as(&statement)
                .bind(&cursor)
                .fetch_all(&mut *connection)
                .await?;
            let done = rows.len() < 8;
            for (id, conversation, turn, run, body, activity) in rows {
                sqlx::query("INSERT INTO search_documents (conversation_id, turn_id, run_id, kind, normalized_text, activity_at) VALUES (?, ?, ?, ?, ?, ?)")
                        .bind(conversation).bind(turn).bind(run).bind(kind).bind(normalize_search(&body)).bind(activity)
                        .execute(&mut *connection).await?;
                cursor = id;
            }
            if done {
                break;
            }
        }
    }
    sqlx::query("INSERT INTO search_fts(search_fts) VALUES ('rebuild')")
        .execute(&mut *connection)
        .await?;
    sqlx::query("INSERT OR IGNORE INTO search_projection(version) VALUES (1)")
        .execute(connection)
        .await?;
    Ok(())
}

type ProjectionSource = (String, String, Option<String>, Option<String>, String, i64);
type MatchRow = (
    i64,
    i64,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
);

struct SearchConnection {
    connection: PoolConnection<Sqlite>,
    active: Arc<AtomicBool>,
}

impl Drop for SearchConnection {
    fn drop(&mut self) {
        if self.active.swap(false, Ordering::Relaxed) {
            // Interrupt a dropped request, then discard its connection and progress handler.
            self.connection.close_on_drop();
        }
    }
}

#[async_trait]
impl SearchService for Infrastructure {
    async fn search(&self, query: SearchQuery) -> Result<Page<SearchHit>, WorkspaceError> {
        let text = query.q.trim();
        if text.is_empty() || text.chars().count() > 128 || text.contains('\0') {
            return Err(WorkspaceError::InvalidInput);
        }
        let normalized = normalize_search(text);
        let scope = query
            .scope
            .as_deref()
            .unwrap_or(if query.folder_id.is_some() {
                "folder"
            } else {
                "all"
            });
        let recursive = query.recursive.unwrap_or(false);
        let archived = query.archived.unwrap_or(false);
        match (scope, query.folder_id, recursive) {
            ("root" | "all", None, false) | ("folder", Some(_), _) => {}
            _ => return Err(WorkspaceError::InvalidInput),
        }
        let limit = page_limit(query.limit)?;
        let scope_key = format!(
            "search:{scope}:{:?}:{recursive}:{archived}:{:x}",
            query.folder_id,
            Sha256::digest(&normalized)
        );
        let boundary: Option<(i64, i64)> = self.read_cursor(&scope_key, query.cursor.as_deref())?;
        let workspace = self.workspace_info().id;
        let mut search = SearchConnection {
            connection: self.pool.acquire().await.map_err(storage)?,
            active: Arc::new(AtomicBool::new(true)),
        };
        let active = Arc::clone(&search.active);
        search
            .connection
            .lock_handle()
            .await
            .map_err(storage)?
            .set_progress_handler(1024, move || active.load(Ordering::Relaxed));
        let mut read = search.connection.begin().await.map_err(storage)?;
        require_folder(&mut read, workspace, query.folder_id).await?;
        let mut statement = QueryBuilder::<Sqlite>::new("");
        if let Some(folder) = query.folder_id.filter(|_| recursive) {
            statement.push("WITH RECURSIVE descendants(id) AS (SELECT ").push_bind(folder.to_string())
                .push(" UNION SELECT f.id FROM folders f JOIN descendants d ON d.id = f.parent_id WHERE f.workspace_id = ")
                .push_bind(workspace.to_string()).push(") ");
        }
        statement.push(
            "SELECT d.id,d.activity_at,d.kind,d.conversation_id,c.title,d.turn_id,d.run_id FROM ",
        );
        let use_fts = normalized.chars().count() >= 3;
        if use_fts {
            statement.push("search_fts JOIN search_documents d ON d.id = search_fts.rowid ");
        } else if scope == "all" {
            // Scan the ordered index for short global queries so frequent terms
            // stop at the page limit instead of sorting every matching document.
            statement.push("search_documents d INDEXED BY search_activity_idx CROSS ");
        } else {
            statement.push("search_documents d ");
        }
        statement
            .push("JOIN conversations c ON c.id = d.conversation_id WHERE c.workspace_id = ")
            .push_bind(workspace.to_string())
            .push(" AND (c.archived_at IS NOT NULL) = ")
            .push_bind(archived);
        match (scope, query.folder_id, recursive) {
            ("root", _, _) => {
                statement.push(" AND c.folder_id IS NULL");
            }
            ("folder", _, true) => {
                statement.push(" AND c.folder_id IN (SELECT id FROM descendants)");
            }
            ("folder", Some(folder), false) => {
                statement
                    .push(" AND c.folder_id = ")
                    .push_bind(folder.to_string());
            }
            _ => {}
        }
        if use_fts {
            statement
                .push(" AND search_fts MATCH ")
                .push_bind(format!("\"{}\"", normalized.replace('"', "\"\"")));
        }
        statement
            .push(" AND instr(d.normalized_text, ")
            .push_bind(&normalized)
            .push(") > 0");
        if let Some((activity, id)) = boundary {
            statement
                .push(" AND (d.activity_at,d.id) < (")
                .push_bind(activity)
                .push(",")
                .push_bind(id)
                .push(")");
        }
        statement
            .push(" ORDER BY d.activity_at DESC,d.id DESC LIMIT ")
            .push_bind(limit as i64 + 1);
        let mut rows = statement
            .build_query_as::<MatchRow>()
            .fetch_all(&mut *read)
            .await
            .map_err(storage)?;
        let next_cursor = if rows.len() > limit {
            rows.pop();
            let last = &rows[limit - 1];
            Some(self.token(&scope_key, &(last.1, last.0))?)
        } else {
            None
        };
        let mut items = Vec::with_capacity(rows.len());
        for (_, _, kind, conversation, title, turn, run) in rows {
            let original = match (turn.as_deref(), run.as_deref()) {
                (_, Some(id)) => sqlx::query_scalar("SELECT body FROM runs WHERE id = ?")
                    .bind(id)
                    .fetch_one(&mut *read)
                    .await
                    .map_err(storage)?,
                (Some(id), None) => sqlx::query_scalar("SELECT user_text FROM turns WHERE id = ?")
                    .bind(id)
                    .fetch_one(&mut *read)
                    .await
                    .map_err(storage)?,
                _ => title.clone(),
            };
            let (snippet, highlights) = snippet(&original, &normalized);
            items.push(SearchHit {
                kind,
                conversation_title: title,
                conversation_id: Uuid::parse_str(&conversation).map_err(storage)?,
                turn_id: optional_uuid(turn)?,
                run_id: optional_uuid(run)?,
                snippet,
                highlights,
            });
        }
        read.commit().await.map_err(storage)?;
        search
            .connection
            .lock_handle()
            .await
            .map_err(storage)?
            .remove_progress_handler();
        search.active.store(false, Ordering::Relaxed);
        Ok(Page { items, next_cursor })
    }

    async fn export_markdown(&self, id: Uuid) -> Result<MarkdownExport, WorkspaceError> {
        let mut read = self.pool.begin().await.map_err(storage)?;
        let title: String =
            sqlx::query_scalar("SELECT title FROM conversations WHERE id = ? AND workspace_id = ?")
                .bind(id.to_string())
                .bind(self.workspace_info().id.to_string())
                .fetch_optional(&mut *read)
                .await
                .map_err(storage)?
                .ok_or(WorkspaceError::NotFound)?;
        let filename = export_filename(&title);
        // Take one active answer snapshot before starting the export stream.
        let active = sqlx::query_scalar::<_, String>(
            "SELECT id FROM runs WHERE conversation_id = ? AND state = 'running'",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *read)
        .await
        .map_err(storage)?;
        let active = active
            .and_then(|id| Uuid::parse_str(&id).ok())
            .and_then(|id| {
                self.run_output
                    .lock()
                    .expect("active output registry")
                    .get(&id)
                    .filter(|output| !output.text.is_empty())
                    .map(|output| (id.to_string(), output.text.clone()))
            });
        let stream = async_stream::try_stream! {
            let active_id = active.as_ref().map(|(id, _)| id.as_str());
            yield format!("# {}\n\n", markdown_heading(&title));
            let mut rows = sqlx::query_as::<_, ExportTurn>(
                "SELECT t.turn_no,t.user_text,r.state,r.id,
                    COALESCE(r.body,(SELECT group_concat(text_delta,'' ORDER BY revision) FROM run_chunks WHERE run_id=r.id)),
                    r.finish_reason
                 FROM turns t LEFT JOIN runs r ON r.id = COALESCE(t.selected_run_id,
                    (SELECT a.id FROM runs a WHERE a.turn_id=t.id AND
                      (a.body <> '' OR a.id = ? OR EXISTS(SELECT 1 FROM run_chunks WHERE run_id=a.id)) ORDER BY a.attempt_no DESC LIMIT 1),
                    (SELECT a.id FROM runs a WHERE a.turn_id=t.id ORDER BY a.attempt_no DESC LIMIT 1))
                 WHERE t.conversation_id=? ORDER BY t.turn_no"
            ).bind(active_id).bind(id.to_string()).fetch(&mut *read);
            while let Some((number, user, state, run_id, answer, finish)) = rows.try_next().await.map_err(storage)? {
                yield format!("## 第 {number} 轮\n\n### 用户\n\n{}", literal_markdown(&user));
                if let Some(state) = state {
                    let status = match (state.as_str(), finish.as_deref()) {
                        ("succeeded", Some("length")) => Some("回答达到输出上限"),
                        ("succeeded", _) => None,
                        ("stopped", _) => Some("已停止"),
                        ("failed", _) => Some("生成失败"),
                        ("interrupted", _) => Some("已中断"),
                        _ => Some("导出时生成尚未完成"),
                    };
                    let marker = status.map(|label| format!("> {label}\n\n")).unwrap_or_default();
                    let answer = active.as_ref()
                        .filter(|(id, _)| Some(id) == run_id.as_ref())
                        .map(|(_, text)| text.as_str())
                        .or(answer.as_deref());
                    let body = answer.filter(|answer| !answer.is_empty()).map_or_else(String::new, |answer| format!("{answer}\n\n"));
                    yield format!("### 助手\n\n{marker}{body}");
                }
                yield "---\n\n".to_owned();
            }
            drop(rows);
            read.commit().await.map_err(storage)?;
        };
        Ok(MarkdownExport {
            filename,
            stream: Box::pin(stream),
        })
    }
}

type ExportTurn = (
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn optional_uuid(id: Option<String>) -> Result<Option<Uuid>, WorkspaceError> {
    id.as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(storage)
}

fn snippet(original: &str, needle: &str) -> (String, Vec<Highlight>) {
    let folded = normalize_search(original);
    let Some(match_start) = folded.find(needle) else {
        return (original.chars().take(180).collect(), Vec::new());
    };
    let match_end = match_start + needle.len();
    let mut offset = 0;
    let mut start = None;
    let mut end = original.len();
    for (byte, grapheme) in original.grapheme_indices(true) {
        offset += normalize_search(grapheme).len();
        if offset > match_start {
            start.get_or_insert(byte);
        }
        if offset >= match_end {
            end = byte + grapheme.len();
            break;
        }
    }
    let start = start.unwrap_or(0);
    let begin = original[..start]
        .char_indices()
        .rev()
        .nth(59)
        .map_or(0, |(position, _)| position);
    let finish = original[end..]
        .char_indices()
        .nth(80)
        .map_or(original.len(), |(position, _)| end + position);
    let finish = finish.min(
        original[begin..]
            .char_indices()
            .nth(420)
            .map_or(original.len(), |(position, _)| begin + position),
    );
    let fragment = &original[begin..finish];
    let prefix = if begin > 0 { "…" } else { "" };
    let suffix = if finish < original.len() { "…" } else { "" };
    let mut ranges = Vec::new();
    let mut utf16 = prefix.len().min(1);
    let mut folded_offset = 0;
    for grapheme in fragment.graphemes(true) {
        let folded_end = folded_offset + normalize_search(grapheme).len();
        let utf16_end = utf16 + grapheme.encode_utf16().count();
        ranges.push((folded_offset, folded_end, utf16, utf16_end));
        folded_offset = folded_end;
        utf16 = utf16_end;
    }
    let mut highlights: Vec<Highlight> = Vec::new();
    for (position, found) in normalize_search(fragment).match_indices(needle).take(16) {
        let first = ranges.iter().find(|part| part.1 > position);
        let last = ranges.iter().find(|part| part.1 >= position + found.len());
        if let (Some(first), Some(last)) = (first, last) {
            if let Some(previous) = highlights
                .last_mut()
                .filter(|previous| previous.end > first.2)
            {
                previous.end = previous.end.max(last.3);
            } else {
                highlights.push(Highlight {
                    start: first.2,
                    end: last.3,
                });
            }
        }
    }
    (format!("{prefix}{fragment}{suffix}"), highlights)
}

fn export_filename(title: &str) -> String {
    let name: String = title
        .chars()
        .take(80)
        .map(|ch| {
            if ch.is_control() || "\\/:*?\"<>|".contains(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect();
    format!("对话-{}.md", name.trim_matches([' ', '.']))
}

fn markdown_heading(title: &str) -> String {
    let mut heading = String::new();
    for ch in title.chars() {
        if ch.is_ascii_punctuation() {
            heading.push('\\');
        }
        heading.push(if ch.is_control() { ' ' } else { ch });
    }
    heading
}

fn literal_markdown(text: &str) -> String {
    let fence = "~".repeat(3.max(text.split(|ch| ch != '~').map(str::len).max().unwrap_or(0) + 1));
    let newline = if text.ends_with('\n') { "" } else { "\n" };
    format!("{fence}text\n{text}{newline}{fence}\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use anychat_core::{ConversationCreate, FolderWrite, WorkspaceService};
    use futures_util::TryStreamExt;

    fn query(text: &str) -> SearchQuery {
        SearchQuery {
            q: text.into(),
            scope: None,
            folder_id: None,
            recursive: None,
            archived: None,
            cursor: None,
            limit: None,
        }
    }

    #[test]
    fn snippet_retains_original_text_and_utf16_offsets_after_normalization() {
        let (text, ranges) = snippet("🚀 场景 e\u{301} Straße", "é strasse");
        assert_eq!(text, "🚀 场景 e\u{301} Straße");
        assert_eq!((ranges[0].start, ranges[0].end), (6, 15));
        let (text, ranges) = snippet("🧪中文 / 中文", "中文");
        assert_eq!(text, "🧪中文 / 中文");
        assert_eq!(
            ranges
                .iter()
                .map(|match_| (match_.start, match_.end))
                .collect::<Vec<_>>(),
            [(2, 4), (7, 9)]
        );
    }

    #[tokio::test]
    async fn search_rebuilds_legacy_sources_and_export_keeps_selected_answers() {
        let temporary = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(temporary.path()).await.unwrap();
        let parent = service
            .create_folder(FolderWrite {
                name: "项目".into(),
                parent_id: None,
            })
            .await
            .unwrap();
        let child = service
            .create_folder(FolderWrite {
                name: "子目录".into(),
                parent_id: Some(parent.id),
            })
            .await
            .unwrap();
        let conversation = service
            .create_conversation_in(ConversationCreate {
                title: Some("中文报告 Café".into()),
                folder_id: Some(child.id),
                model_id: None,
            })
            .await
            .unwrap();
        let conversation_id = conversation.id.to_string();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let mut transaction = service.begin_write().await.unwrap();
        for (number, id) in [(1, first), (2, second)] {
            sqlx::query("INSERT INTO turns(id,conversation_id,turn_no,user_text,created_at) VALUES(?,?,?,?,10)")
                .bind(id.to_string()).bind(&conversation_id).bind(number).bind("中文符号 C++ 和 \"字词\"")
                .execute(transaction.connection()).await.unwrap();
        }
        let selected = Uuid::new_v4();
        let unselected = Uuid::new_v4();
        let partial = Uuid::new_v4();
        for (id, turn, attempt, state, body) in [
            (selected, first, 1, "succeeded", "**已选内容**"),
            (unselected, first, 2, "succeeded", "另一个成功回答"),
            (partial, second, 1, "interrupted", "中文中断内容"),
        ] {
            sqlx::query("INSERT INTO runs(id,conversation_id,turn_id,attempt_no,client_request_id,request_kind,request_digest,state,body,prepared_call_json,system_prompt,input_plan_json,created_at,updated_at,finished_at) VALUES (?,?,?,?,?,'send',?,?,?,'{}','internal prompt','{}',10,12,12)")
                .bind(id.to_string()).bind(&conversation_id).bind(turn.to_string()).bind(attempt)
                .bind(Uuid::new_v4().to_string()).bind("0".repeat(64)).bind(state).bind(body)
                .execute(transaction.connection()).await.unwrap();
        }
        sqlx::query("UPDATE turns SET selected_run_id=? WHERE id=?")
            .bind(selected.to_string())
            .bind(first.to_string())
            .execute(transaction.connection())
            .await
            .unwrap();
        sqlx::query("DELETE FROM search_projection")
            .execute(transaction.connection())
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        drop(service);

        let service = Infrastructure::open(temporary.path()).await.unwrap();
        assert_eq!(
            service.search(query("cafe\u{301}")).await.unwrap().items[0].kind,
            "title"
        );
        assert_eq!(service.search(query("c++")).await.unwrap().items.len(), 2);
        assert_eq!(
            service.search(query("\"字词\"")).await.unwrap().items.len(),
            2
        );
        let search_in_parent = |recursive| SearchQuery {
            scope: Some("folder".into()),
            folder_id: Some(parent.id),
            recursive: Some(recursive),
            ..query("中断")
        };
        assert!(service
            .search(search_in_parent(false))
            .await
            .unwrap()
            .items
            .is_empty());
        assert_eq!(
            service.search(search_in_parent(true)).await.unwrap().items[0].run_id,
            Some(partial)
        );
        let first_page = service
            .search(SearchQuery {
                limit: Some(1),
                ..query("中文")
            })
            .await
            .unwrap();
        let cursor = first_page.next_cursor.unwrap();
        assert!(matches!(
            service
                .search(SearchQuery {
                    cursor: Some(cursor.clone()),
                    ..query("中断")
                })
                .await,
            Err(WorkspaceError::InvalidCursor)
        ));
        let next_page = service
            .search(SearchQuery {
                cursor: Some(cursor),
                ..query("中文")
            })
            .await
            .unwrap();
        assert_eq!(next_page.items.len(), 3);
        let export = service.export_markdown(conversation.id).await.unwrap();
        let text = export
            .stream
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .concat();
        assert!(text.contains("**已选内容**"));
        assert!(text.contains("> 已中断\n\n中文中断内容"));
        assert!(!text.contains("另一个成功回答") && !text.contains("internal prompt"));
        service
            .delete_conversation(conversation.id, conversation.version)
            .await
            .unwrap();
        assert!(service
            .search(query("中文"))
            .await
            .unwrap()
            .items
            .is_empty());
        assert!(service
            .search(query("中断内容"))
            .await
            .unwrap()
            .items
            .is_empty());
    }
}
