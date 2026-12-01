//! Chats inside a session. Everyone in the session sees the same list; each
//! chat is its own thread of messages, while the people, files, tasks and
//! activity stay shared. The first chat ("Main") has the empty id and no row.

use serde::Serialize;
use serde_json::json;

use crate::AppState;

/// What a chat title is sealed as (see `store::seal_text`).
const TITLE_TEXT: &str = "chat_title";
const MAX_TITLE_CHARS: usize = 48;
const MAX_OPEN_CHATS: i64 = 50;
const DEFAULT_TITLE: &str = "New chat";
const CLOSED_CHATS_SHOWN: i64 = 10;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Chat {
    pub id: String,
    pub title: String,
    pub created_by: String,
    /// The newest message in it (0 when it has none): lets someone who
    /// reconnects tell which chats moved on without them.
    #[sqlx(default)]
    pub last_id: i64,
}

/// A client-made id is kept only if it is short and plain.
fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// One line, trimmed and capped; the default when nothing is left.
pub fn clean_title(title: &str) -> String {
    let line: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = crate::guard::clean_chat(&line);
    let short: String = line.chars().take(MAX_TITLE_CHARS).collect();
    if short.trim().is_empty() { DEFAULT_TITLE.to_string() } else { short.trim().to_string() }
}

/// The session's open chats, oldest first (without "Main").
pub async fn list(state: &AppState, session_id: &str) -> Vec<Chat> {
    let rows: Result<Vec<Chat>, sqlx::Error> = sqlx::query_as(
        "SELECT id, title, created_by, \
         (SELECT COALESCE(MAX(m.id), 0) FROM chat_messages m \
          WHERE m.session_id = session_chats.session_id AND m.chat_id = session_chats.id) AS last_id \
         FROM session_chats WHERE session_id = ? AND closed = 0 ORDER BY created_at, id",
    )
    .bind(session_id)
    .fetch_all(&state.pool)
    .await;
    let mut chats = match rows {
        Ok(chats) => chats,
        Err(error) => {
            eprintln!("chats: listing for {session_id} failed: {error}");
            return Vec::new();
        }
    };
    if let Ok(mut conn) = state.pool.acquire().await {
        let _ = crate::store::open_texts(&mut conn, session_id, TITLE_TEXT, chats.iter_mut().map(|chat| &mut chat.title)).await;
    }
    chats
}

/// The chats closed most recently, newest first: the ones worth offering
/// to reopen.
pub async fn closed(state: &AppState, session_id: &str) -> Vec<Chat> {
    let rows: Result<Vec<Chat>, sqlx::Error> = sqlx::query_as(
        "SELECT id, title, created_by FROM session_chats WHERE session_id = ? AND closed = 1 \
         ORDER BY closed_at DESC, created_at DESC LIMIT ?",
    )
    .bind(session_id)
    .bind(CLOSED_CHATS_SHOWN)
    .fetch_all(&state.pool)
    .await;
    let mut chats = rows.unwrap_or_default();
    if let Ok(mut conn) = state.pool.acquire().await {
        let _ = crate::store::open_texts(&mut conn, session_id, TITLE_TEXT, chats.iter_mut().map(|chat| &mut chat.title)).await;
    }
    chats
}

pub async fn broadcast(state: &AppState, session_id: &str) {
    let chats = list(state, session_id).await;
    let closed = closed(state, session_id).await;
    state.hub.broadcast(session_id, &json!({"type": "chats", "chats": chats, "closed": closed})).await;
}

/// The chat a message goes to: the one asked for when it is open here,
/// else the first one.
pub async fn known(state: &AppState, session_id: &str, chat_id: Option<String>) -> String {
    let Some(chat_id) = chat_id.filter(|id| !id.is_empty()) else {
        return String::new();
    };
    let open: Option<i64> = sqlx::query_scalar("SELECT 1 FROM session_chats WHERE session_id = ? AND id = ? AND closed = 0")
        .bind(session_id)
        .bind(&chat_id)
        .fetch_optional(&state.pool)
        .await
        .unwrap_or_default();
    if open.is_some() { chat_id } else { String::new() }
}

async fn seal_title(state: &AppState, session_id: &str, title: &str) -> Result<String, String> {
    let mut conn = state.pool.acquire().await.map_err(|error| error.to_string())?;
    crate::store::seal_text(&mut conn, session_id, TITLE_TEXT, &clean_title(title))
        .await
        .map_err(|error| error.to_string())
}

pub async fn create(state: &AppState, session_id: &str, user_id: &str, id: &str, title: &str) -> Result<(), String> {
    if !valid_id(id) {
        return Err("that chat can't be made".to_string());
    }
    let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_chats WHERE session_id = ? AND closed = 0")
        .bind(session_id)
        .fetch_one(&state.pool)
        .await
        .map_err(|error| error.to_string())?;
    if open >= MAX_OPEN_CHATS {
        return Err(format!("a session holds {MAX_OPEN_CHATS} open chats; close one first"));
    }
    let sealed = seal_title(state, session_id, title).await?;
    sqlx::query("INSERT OR IGNORE INTO session_chats (id, session_id, title, created_by) VALUES (?, ?, ?, ?)")
        .bind(id)
        .bind(session_id)
        .bind(sealed)
        .bind(user_id)
        .execute(&state.pool)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Anyone in the session may name a chat: the first message names it.
pub async fn rename(state: &AppState, session_id: &str, id: &str, title: &str) -> Result<(), String> {
    let sealed = seal_title(state, session_id, title).await?;
    let done = sqlx::query("UPDATE session_chats SET title = ? WHERE session_id = ? AND id = ? AND closed = 0")
        .bind(sealed)
        .bind(session_id)
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(|error| error.to_string())?;
    if done.rows_affected() == 0 { Err("that chat isn't open".to_string()) } else { Ok(()) }
}

/// Closing hides a chat for everyone (its messages are kept), so only the
/// person who started it or the session's owner may.
pub async fn close(state: &AppState, session_id: &str, user_id: &str, is_owner: bool, id: &str) -> Result<(), String> {
    let created_by: Option<String> = sqlx::query_scalar("SELECT created_by FROM session_chats WHERE session_id = ? AND id = ? AND closed = 0")
        .bind(session_id)
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|error| error.to_string())?;
    let Some(created_by) = created_by else {
        return Err("that chat isn't open".to_string());
    };
    if created_by != user_id && !is_owner {
        return Err("only the person who started this chat, or the session's owner, can close it".to_string());
    }
    sqlx::query("UPDATE session_chats SET closed = 1, closed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE session_id = ? AND id = ?")
        .bind(session_id)
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Brings a closed chat back for everyone, with everything said in it. The
/// same people who may close it may reopen it.
pub async fn reopen(state: &AppState, session_id: &str, user_id: &str, is_owner: bool, id: &str) -> Result<(), String> {
    let created_by: Option<String> = sqlx::query_scalar("SELECT created_by FROM session_chats WHERE session_id = ? AND id = ? AND closed = 1")
        .bind(session_id)
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|error| error.to_string())?;
    let Some(created_by) = created_by else {
        return Err("that chat isn't closed".to_string());
    };
    if created_by != user_id && !is_owner {
        return Err("only the person who started this chat, or the session's owner, can reopen it".to_string());
    }
    let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_chats WHERE session_id = ? AND closed = 0")
        .bind(session_id)
        .fetch_one(&state.pool)
        .await
        .map_err(|error| error.to_string())?;
    if open >= MAX_OPEN_CHATS {
        return Err(format!("a session holds {MAX_OPEN_CHATS} open chats; close one first"));
    }
    sqlx::query("UPDATE session_chats SET closed = 0, closed_at = NULL WHERE session_id = ? AND id = ?")
        .bind(session_id)
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_one_short_line() {
        assert_eq!(clean_title("  Checkout\n redesign  "), "Checkout redesign");
        assert_eq!(clean_title("   "), DEFAULT_TITLE);
        assert_eq!(clean_title(&"x".repeat(200)).chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn only_plain_ids_are_kept() {
        assert!(valid_id("3f2c9a1e-77aa-4b0c-9d1e-000000000001"));
        assert!(!valid_id("short"));
        assert!(!valid_id("has space in the id"));
        assert!(!valid_id("'; DROP TABLE chats; --"));
    }
}
