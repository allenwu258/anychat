use anychat_core::{
    ConversationTurn, Page, PageQuery, RunSnapshot, TurnListQuery, TurnPage, WorkspaceError,
};
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::{
    runs::load_run_snapshot,
    workspace::{page_limit, storage},
    Infrastructure,
};

const PAGE_BYTES: usize = 1024 * 1024;

type TurnRow = (String, i64, String, Option<String>, i64, Option<String>);
const TURN_PROJECTION: &str = "SELECT t.id, t.turn_no, t.user_text, t.selected_run_id, (SELECT count(*) FROM runs r WHERE r.turn_id = t.id), COALESCE(t.selected_run_id, (SELECT r.id FROM runs r WHERE r.turn_id = t.id ORDER BY r.attempt_no DESC LIMIT 1)) FROM turns t WHERE t.conversation_id = ?";

impl Infrastructure {
    pub(crate) async fn history_turns(
        &self,
        id: Uuid,
        query: TurnListQuery,
    ) -> Result<TurnPage, WorkspaceError> {
        if query.cursor.is_some() && query.around_turn_id.is_some() {
            return Err(WorkspaceError::InvalidInput);
        }
        let limit = page_limit(query.limit)?;
        let scope = format!("turns:{id}");
        let mut read = self.pool.begin().await.map_err(storage)?;
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ? AND workspace_id = ?)",
        )
        .bind(id.to_string())
        .bind(self.workspace_info().id.to_string())
        .fetch_one(&mut *read)
        .await
        .map_err(storage)?;
        if !exists {
            return Err(WorkspaceError::NotFound);
        }
        let mut newer = Vec::new();
        let mut window_limit = limit;
        let boundary = if let Some(target) = query.around_turn_id {
            let position: i64 = sqlx::query_scalar(
                "SELECT turn_no FROM turns WHERE id = ? AND conversation_id = ?",
            )
            .bind(target.to_string())
            .bind(id.to_string())
            .fetch_optional(&mut *read)
            .await
            .map_err(storage)?
            .ok_or(WorkspaceError::NotFound)?;
            newer = sqlx::query_as::<_, TurnRow>(&format!(
                "{TURN_PROJECTION} AND t.turn_no > ? ORDER BY t.turn_no ASC LIMIT ?"
            ))
            .bind(id.to_string())
            .bind(position)
            .bind((limit.saturating_sub(1) / 2) as i64)
            .fetch_all(&mut *read)
            .await
            .map_err(storage)?;
            window_limit -= newer.len();
            Some(position.saturating_add(1))
        } else {
            self.read_cursor(&scope, query.cursor.as_deref())?
        };
        let rows = sqlx::query_as::<_, TurnRow>(&format!(
            "{TURN_PROJECTION} AND (? IS NULL OR t.turn_no < ?) ORDER BY t.turn_no DESC LIMIT ?"
        ))
        .bind(id.to_string())
        .bind(boundary)
        .bind(boundary)
        .bind(window_limit as i64 + 1)
        .fetch_all(&mut *read)
        .await
        .map_err(storage)?;
        let mut remaining = PAGE_BYTES;
        let mut items = Vec::new();
        let mut has_older = rows.len() > window_limit;
        for row in rows.into_iter().take(window_limit) {
            let item = turn_with_answer(&mut read, row).await?;
            if !include(&item, items.is_empty(), &mut remaining)? {
                has_older = true;
                break;
            }
            items.push(item);
        }
        let next_cursor = if has_older {
            items
                .last()
                .map(|item| self.token(&scope, &item.turn_no))
                .transpose()?
        } else {
            None
        };
        items.reverse();
        for row in newer {
            let item = turn_with_answer(&mut read, row).await?;
            if !include(&item, false, &mut remaining)? {
                break;
            }
            items.push(item);
        }
        Ok(TurnPage {
            page: Page { items, next_cursor },
            target_turn_id: query.around_turn_id,
        })
    }

    pub(crate) async fn history_runs(
        &self,
        turn_id: Uuid,
        query: PageQuery,
    ) -> Result<Page<RunSnapshot>, WorkspaceError> {
        let limit = page_limit(query.limit)?;
        let scope = format!("answers:{turn_id}");
        let boundary: Option<i64> = self.read_cursor(&scope, query.cursor.as_deref())?;
        let mut read = self.pool.begin().await.map_err(storage)?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM turns t JOIN conversations c ON c.id = t.conversation_id WHERE t.id = ? AND c.workspace_id = ?)")
            .bind(turn_id.to_string()).bind(self.workspace_info().id.to_string()).fetch_one(&mut *read).await.map_err(storage)?;
        if !exists {
            return Err(WorkspaceError::NotFound);
        }
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM runs WHERE turn_id = ? AND attempt_no > ? ORDER BY attempt_no LIMIT ?",
        )
        .bind(turn_id.to_string())
        .bind(boundary.unwrap_or(0))
        .bind(limit as i64 + 1)
        .fetch_all(&mut *read)
        .await
        .map_err(storage)?;
        let mut has_more = ids.len() > limit;
        let mut remaining = PAGE_BYTES;
        let mut items = Vec::new();
        for id in ids.into_iter().take(limit) {
            let snapshot =
                load_run_snapshot(&mut read, Uuid::parse_str(&id).map_err(storage)?, false)
                    .await
                    .map_err(storage)?
                    .ok_or(WorkspaceError::NotFound)?;
            if !include(&snapshot, items.is_empty(), &mut remaining)? {
                has_more = true;
                break;
            }
            items.push(snapshot);
        }
        let next_cursor = if has_more {
            items
                .last()
                .map(|item| self.token(&scope, &item.attempt_no))
                .transpose()?
        } else {
            None
        };
        Ok(Page { items, next_cursor })
    }
}

async fn turn_with_answer(
    connection: &mut SqliteConnection,
    row: TurnRow,
) -> Result<ConversationTurn, WorkspaceError> {
    let (id, turn_no, user_text, selected, run_count, displayed) = row;
    let mut runs = Vec::with_capacity(1);
    if let Some(id) = displayed {
        let snapshot = load_run_snapshot(connection, Uuid::parse_str(&id).map_err(storage)?, false)
            .await
            .map_err(storage)?;
        runs.extend(snapshot);
    }
    Ok(ConversationTurn {
        id: Uuid::parse_str(&id).map_err(storage)?,
        turn_no,
        user_text,
        runs,
        run_count,
        selected_run_id: selected
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(storage)?,
    })
}

fn include(
    item: &impl serde::Serialize,
    first: bool,
    remaining: &mut usize,
) -> Result<bool, WorkspaceError> {
    let size = serde_json::to_vec(item).map_err(storage)?.len() + 1;
    if !first && size > *remaining {
        return Ok(false);
    }
    // An individual legal answer may exceed the target. Return it on its own so the cursor always advances.
    *remaining = remaining.saturating_sub(size);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anychat_core::{ConversationCreate, WorkspaceService};

    #[tokio::test]
    async fn history_keeps_whole_selected_answers_and_advances_after_an_oversize_item() {
        let temp = tempfile::tempdir().unwrap();
        let service = Infrastructure::open(temp.path()).await.unwrap();
        let id = service
            .create_conversation_in(service.workspace_info().id, ConversationCreate::default())
            .await
            .unwrap()
            .id;
        let mut write = service.begin_write().await.unwrap();
        let mut turns = Vec::new();
        let long = "\u{1}".repeat(200_000);
        for turn_no in 1..=3 {
            let turn = Uuid::new_v4();
            turns.push(turn);
            sqlx::query("INSERT INTO turns (id, conversation_id, turn_no, user_text, created_at) VALUES (?, ?, ?, '输入', 0)")
                .bind(turn.to_string()).bind(id.to_string()).bind(turn_no).execute(write.connection()).await.unwrap();
            for attempt in 1..=2 {
                let run = Uuid::new_v4();
                sqlx::query("INSERT INTO runs (id, conversation_id, turn_id, attempt_no, client_request_id, request_kind, request_digest, state, body, prepared_call_json, system_prompt, input_plan_json, created_at, updated_at, finished_at) VALUES (?, ?, ?, ?, ?, 'send', ?, 'succeeded', ?, '{}', '', '{}', 0, 0, 0)")
                    .bind(run.to_string()).bind(id.to_string()).bind(turn.to_string()).bind(attempt)
                    .bind(Uuid::new_v4().to_string()).bind("0".repeat(64))
                    .bind(if turn_no == 3 { long.as_str() } else { "回答" }).execute(write.connection()).await.unwrap();
                if attempt == 1 {
                    sqlx::query("UPDATE turns SET selected_run_id = ? WHERE id = ?")
                        .bind(run.to_string())
                        .bind(turn.to_string())
                        .execute(write.connection())
                        .await
                        .unwrap();
                }
            }
        }
        write.commit().await.unwrap();
        let head = service
            .page_turns(id, TurnListQuery::default())
            .await
            .unwrap()
            .page;
        assert_eq!(head.items.len(), 1);
        assert_eq!(head.items[0].runs[0].text, long);
        assert_eq!(head.items[0].runs.len(), 1);
        assert_eq!(head.items[0].run_count, 2);
        let older = service
            .page_turns(
                id,
                TurnListQuery {
                    cursor: head.next_cursor,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .page;
        assert_eq!(
            older
                .items
                .iter()
                .map(|item| item.turn_no)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        let around = service
            .page_turns(
                id,
                TurnListQuery {
                    around_turn_id: Some(turns[1]),
                    limit: Some(3),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(around.page.items.iter().any(|item| item.id == turns[1]));
        assert_eq!(around.target_turn_id, Some(turns[1]));
        let runs = service
            .page_turn_runs(turns[2], PageQuery::default())
            .await
            .unwrap();
        assert_eq!(runs.items.len(), 1);
        let more = service
            .page_turn_runs(
                turns[2],
                PageQuery {
                    cursor: runs.next_cursor,
                    limit: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(more.items[0].attempt_no, 2);
        let version = service.get_conversation(id).await.unwrap().version;
        service.delete_conversation(id, version).await.unwrap();
        assert!(matches!(
            service.page_turn_runs(turns[2], PageQuery::default()).await,
            Err(WorkspaceError::NotFound)
        ));
    }
}
