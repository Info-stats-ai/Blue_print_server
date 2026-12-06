use std::collections::HashMap;

use axum::extract::{Extension, Path, Query, State};
use axum::Json;
use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::email;
use crate::errors::AppError;
use crate::models::{
    Contract, ContractResponse, CreatePlanRequest, CreateContractRequest, CreateIntentRequest,
    CreateSessionRequest, ExecutionPlan, Intent, IntentResponse, InviteRequest, ListQuery,
    AnswerJoinRequest, JoinRequestInfo, JoinResponse, JoinSessionRequest, OkResponse, PlanResponse, RejectPlanRequest, Session, SessionResponse, UpdateContractRequest,
    UpdateIntentRequest,
};
use crate::AppState;

pub(crate) async fn require_member(
    state: &AppState,
    session_id: &str,
    user_id: &str,
) -> Result<(), AppError> {
    let membership: Option<(String,)> = sqlx::query_as(
        "SELECT user_id FROM session_members WHERE session_id = ? AND user_id = ?",
    )
    .bind(session_id)
    .bind(user_id)
    .fetch_optional(&state.pool)
    .await?;

    membership
        .map(|_| ())
        .ok_or_else(|| AppError::Unauthorized("not a member of this session".into()))
}

async fn require_session_owner(
    state: &AppState,
    session_id: &str,
    user_id: &str,
) -> Result<(), AppError> {
    let owner: Option<(String,)> = sqlx::query_as("SELECT owner_id FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_optional(&state.pool)
        .await?;

    match owner {
        Some((owner_id,)) if owner_id == user_id => Ok(()),
        Some(_) => Err(AppError::Unauthorized("only the session owner can do this".into())),
        None => Err(AppError::NotFound("session not found".into())),
    }
}

async fn broadcast_delta(
    state: &AppState,
    event_type: &str,
    session_id: &str,
    author_id: &str,
    data: serde_json::Value,
) {
    state
        .hub
        .broadcast(
            session_id,
            &json!({
                "type": event_type,
                "data": data,
                "author_id": author_id,
                "session_id": session_id,
                "timestamp": Utc::now(),
            }),
        )
        .await;
}

// ---- Sessions ----

pub async fn create_session(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Json(payload): Json<CreateSessionRequest>,
) -> Result<Json<SessionResponse>, AppError> {
    if payload.name.trim().is_empty() {
        return Err(AppError::BadRequest("name is required".into()));
    }

    let id = Uuid::new_v4().to_string();
    let invite_token = Uuid::new_v4().simple().to_string();
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO sessions (id, name, owner_id, created_at, has_leader, goal, invite_token) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&payload.name)
    .bind(&user_id)
    .bind(now)
    .bind(payload.has_leader)
    .bind(&payload.goal)
    .bind(&invite_token)
    .execute(&state.pool)
    .await?;

    sqlx::query(
        "INSERT INTO session_members (session_id, user_id, role, joined_at) VALUES (?, ?, 'owner', ?)",
    )
    .bind(&id)
    .bind(&user_id)
    .bind(now)
    .execute(&state.pool)
    .await?;

    let session = Session {
        id,
        name: payload.name,
        owner_id: user_id,
        created_at: now,
        has_leader: payload.has_leader,
        goal: payload.goal,
    };

    Ok(Json(SessionResponse { session, invite_token }))
}

pub async fn list_sessions(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
) -> Result<Json<Vec<Session>>, AppError> {
    let sessions: Vec<Session> = sqlx::query_as(
        "SELECT s.* FROM sessions s \
         JOIN session_members m ON m.session_id = s.id \
         WHERE m.user_id = ? AND s.ended_at IS NULL",
    )
    .bind(&user_id)
    .fetch_all(&state.pool)
    .await?;

    Ok(Json(sessions))
}

pub async fn join_session(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path(session_id): Path<String>,
    payload: Option<Json<JoinSessionRequest>>,
) -> Result<Json<JoinResponse>, AppError> {
    let session: Option<(Option<String>, String, String)> =
        sqlx::query_as("SELECT invite_token, owner_id, name FROM sessions WHERE id = ?")
            .bind(&session_id)
            .fetch_optional(&state.pool)
            .await?;
    let Some((invite_token, owner_id, name)) = session else {
        return Err(AppError::NotFound("session not found".into()));
    };
    if crate::ws::session_has_ended(&state.pool, &session_id).await {
        return Err(AppError::BadRequest(crate::ws::SESSION_ENDED.into()));
    }
    let already_member: Option<(String,)> =
        sqlx::query_as("SELECT user_id FROM session_members WHERE session_id = ? AND user_id = ?")
            .bind(&session_id)
            .bind(&user_id)
            .fetch_optional(&state.pool)
            .await?;
    if already_member.is_some() {
        return Ok(Json(JoinResponse { ok: true, pending: false, name: Some(name) }));
    }
    let offered = payload.and_then(|Json(payload)| payload.invite);
    if !invite_matches(invite_token.as_deref(), offered.as_deref()) {
        // The same answer as an unknown session, so a guessed or leaked id
        // doesn't confirm that the session exists.
        return Err(AppError::NotFound("session not found, or the invite isn't valid".into()));
    }

    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM session_join_requests WHERE session_id = ? AND user_id = ?")
            .bind(&session_id)
            .bind(&user_id)
            .fetch_optional(&state.pool)
            .await?;
    match status.as_deref() {
        Some("declined") => {
            return Err(AppError::Unauthorized("the session owner declined this request".into()));
        }
        Some(_) => {}
        None => {
            sqlx::query(
                "INSERT INTO session_join_requests (session_id, user_id, status, requested_at) VALUES (?, ?, 'pending', ?)",
            )
            .bind(&session_id)
            .bind(&user_id)
            .bind(Utc::now())
            .execute(&state.pool)
            .await?;
            notify_owner_of_requests(&state, &session_id, &owner_id).await;
        }
    }
    Ok(Json(JoinResponse { ok: true, pending: true, name: None }))
}

/// Who is waiting to be let in. Their emails only go to the owner.
pub async fn pending_join_requests(pool: &sqlx::SqlitePool, session_id: &str) -> Vec<JoinRequestInfo> {
    sqlx::query_as(
        "SELECT r.user_id, u.email FROM session_join_requests r JOIN users u ON u.id = r.user_id \
         WHERE r.session_id = ? AND r.status = 'pending' ORDER BY r.requested_at",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

async fn notify_owner_of_requests(state: &AppState, session_id: &str, owner_id: &str) {
    let requests = pending_join_requests(&state.pool, session_id).await;
    state
        .hub
        .send_to_user(session_id, owner_id, &serde_json::json!({"type": "join_requests", "requests": requests}))
        .await;
}

/// `PUT /sessions/{id}/join-requests/{user_id}`: the owner lets someone in or
/// turns them away.
pub async fn answer_join_request(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path((session_id, requester_id)): Path<(String, String)>,
    Json(payload): Json<AnswerJoinRequest>,
) -> Result<Json<OkResponse>, AppError> {
    let owner_id: Option<String> = sqlx::query_scalar("SELECT owner_id FROM sessions WHERE id = ?")
        .bind(&session_id)
        .fetch_optional(&state.pool)
        .await?;
    if owner_id.as_deref() != Some(user_id.as_str()) {
        return Err(AppError::Unauthorized("only the session owner can answer join requests".into()));
    }
    let pending: Option<String> = sqlx::query_scalar(
        "SELECT user_id FROM session_join_requests WHERE session_id = ? AND user_id = ? AND status = 'pending'",
    )
    .bind(&session_id)
    .bind(&requester_id)
    .fetch_optional(&state.pool)
    .await?;
    if pending.is_none() {
        return Err(AppError::NotFound("no such join request".into()));
    }
    if payload.approve {
        sqlx::query(
            "INSERT OR IGNORE INTO session_members (session_id, user_id, role, joined_at) VALUES (?, ?, 'member', ?)",
        )
        .bind(&session_id)
        .bind(&requester_id)
        .bind(Utc::now())
        .execute(&state.pool)
        .await?;
        sqlx::query("DELETE FROM session_join_requests WHERE session_id = ? AND user_id = ?")
            .bind(&session_id)
            .bind(&requester_id)
            .execute(&state.pool)
            .await?;
    } else {
        sqlx::query("UPDATE session_join_requests SET status = 'declined' WHERE session_id = ? AND user_id = ?")
            .bind(&session_id)
            .bind(&requester_id)
            .execute(&state.pool)
            .await?;
    }
    notify_owner_of_requests(&state, &session_id, &user_id).await;
    Ok(Json(OkResponse { ok: true }))
}

/// `POST /sessions/{id}/invite` — emails `payload.email` the session id and
/// plain instructions for pasting it into "Join Session" (see `email.rs`
/// for why it's not a one-click deep link). Any existing member can invite
/// someone, same authority anyone already has by just handing the session
/// id to a person directly — this is a convenience wrapper around that,
/// not a new permission boundary.
/// `POST /sessions/{id}/phone-link`: where this person can follow the session
/// on their phone, as a path on this server. What follows the "#" (the
/// session and a pass that works for twelve hours) never reaches a server
/// in a request: the page reads it and connects with it.
pub async fn phone_link(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    require_member(&state, &session_id, &user_id).await?;
    let pass = crate::auth::create_phone_pass(&user_id, &session_id, &state.jwt_secret)?;
    Ok(Json(serde_json::json!({ "path": format!("/phone#{session_id}.{pass}") })))
}

pub async fn invite_to_session(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path(session_id): Path<String>,
    Json(payload): Json<InviteRequest>,
) -> Result<Json<OkResponse>, AppError> {
    require_member(&state, &session_id, &user_id).await?;

    let session_name: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT name, invite_token FROM sessions WHERE id = ?")
            .bind(&session_id)
            .fetch_optional(&state.pool)
            .await?;
    let Some((session_name, invite_token)) = session_name else {
        return Err(AppError::NotFound("session not found".into()));
    };
    let inviter_email: Option<(String,)> = sqlx::query_as("SELECT email FROM users WHERE id = ?")
        .bind(&user_id)
        .fetch_optional(&state.pool)
        .await?;
    let inviter_email = inviter_email.map(|(email,)| email).unwrap_or(user_id);

    // The short code; the long invite only if no code could be made.
    let code = match ensure_join_code(&state.pool, &session_id).await {
        Some(code) => code,
        None => invite_code(&session_id, invite_token.as_deref()),
    };
    email::send_invite(&state.http_client, &payload.email, &inviter_email, &session_name, &code)
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?;

    Ok(Json(OkResponse { ok: true }))
}

/// What an invite carries: the session id and its secret, "<id>.<secret>".
pub fn invite_code(session_id: &str, invite_token: Option<&str>) -> String {
    match invite_token {
        Some(token) => format!("{session_id}.{token}"),
        None => session_id.to_string(),
    }
}

/// Letters and digits that can't be mistaken for each other when read out
/// or typed (no I, L, O, 0 or 1).
const JOIN_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
/// Six characters: short enough to say aloud. A code only gets someone as
/// far as asking the owner, and guesses are rate-limited like sign-ins.
const JOIN_CODE_LENGTH: usize = 6;

fn new_join_code() -> String {
    let random = Uuid::new_v4();
    random.as_bytes()[..JOIN_CODE_LENGTH]
        .iter()
        .map(|byte| JOIN_CODE_ALPHABET[*byte as usize % JOIN_CODE_ALPHABET.len()] as char)
        .collect()
}

/// A typed code as stored: upper case, without the dash or spaces. `None`
/// for anything that can't be a join code.
pub fn normalize_join_code(typed: &str) -> Option<String> {
    let code: String = typed.chars().filter(|c| !matches!(c, '-' | ' ')).map(|c| c.to_ascii_uppercase()).collect();
    (code.len() == JOIN_CODE_LENGTH && code.bytes().all(|byte| JOIN_CODE_ALPHABET.contains(&byte))).then_some(code)
}

/// How a join code is shown: as it is, "K7QF3M".
pub fn shown_join_code(code: &str) -> String {
    code.to_string()
}

/// The short link for a session: a web page that opens the app on it.
pub async fn short_join_page(Path(code): Path<String>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(code) = normalize_join_code(&code) else {
        return (axum::http::StatusCode::NOT_FOUND, "Not found").into_response();
    };
    let link = format!("i-ide://i-mode/join/{code}");
    axum::response::Html(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <title>Join in I</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:28rem;margin:4rem auto;padding:0 1rem;line-height:1.5;background:#0b0c0f;color:#e8e8ea}}\
         a.button{{display:inline-block;padding:.6rem 1.1rem;border-radius:8px;background:#e8e8ea;color:#0b0c0f;text-decoration:none}}\
         code{{background:#1b1d22;padding:.15rem .4rem;border-radius:4px;letter-spacing:.08em}}p.small{{color:#9a9ca3}}</style>\
         <script>window.addEventListener('load',function(){{location.href='{link}'}})</script></head><body>\
         <h1>Join the session</h1>\
         <p><a class=\"button\" href=\"{link}\">Open in I</a></p>\
         <p class=\"small\">Nothing happened? Open I, choose Join, and type <code>{code}</code></p>\
         </body></html>"
    ))
    .into_response()
}

/// The session's short join code, made the first time it's asked for.
pub async fn ensure_join_code(pool: &sqlx::SqlitePool, session_id: &str) -> Option<String> {
    let existing: Option<String> = sqlx::query_scalar("SELECT join_code FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_optional(pool)
        .await
        .ok()?
        .flatten();
    if existing.is_some() {
        return existing.as_deref().map(shown_join_code);
    }
    // A clash with another session's code is all but impossible; try again
    // rather than fail if it happens.
    for _ in 0..4 {
        let code = new_join_code();
        let stored = sqlx::query("UPDATE sessions SET join_code = ? WHERE id = ? AND join_code IS NULL")
            .bind(&code)
            .bind(session_id)
            .execute(pool)
            .await;
        if stored.is_ok() {
            let now: Option<String> = sqlx::query_scalar("SELECT join_code FROM sessions WHERE id = ?")
                .bind(session_id)
                .fetch_optional(pool)
                .await
                .ok()?
                .flatten();
            return now.as_deref().map(shown_join_code);
        }
    }
    None
}

/// Turns a short join code into the invite it stands for. An unknown code
/// gets the same answer as a malformed one.
pub async fn resolve_join_code(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path(code): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    if !may_try_join_code(&user_id) {
        return Err(AppError::BadRequest("too many wrong join codes; wait a few minutes and try again".into()));
    }
    let not_found = || AppError::NotFound("that join code isn't valid".into());
    let Some(code) = normalize_join_code(&code) else {
        note_wrong_join_code(&user_id);
        return Err(not_found());
    };
    let session: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT id, invite_token FROM sessions WHERE join_code = ?")
            .bind(&code)
            .fetch_optional(&state.pool)
            .await?;
    let Some((session_id, invite_token)) = session else {
        note_wrong_join_code(&user_id);
        return Err(not_found());
    };
    if crate::ws::session_has_ended(&state.pool, &session_id).await {
        return Err(AppError::BadRequest(crate::ws::SESSION_ENDED.into()));
    }
    Ok(Json(serde_json::json!({ "invite": invite_code(&session_id, invite_token.as_deref()) })))
}

/// Wrong join codes each person typed lately. A few typos are fine; a
/// stream of them is someone guessing, and a short code must not be
/// guessable.
static WRONG_JOIN_CODES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, (std::time::Instant, u32)>>> =
    std::sync::LazyLock::new(Default::default);
const WRONG_JOIN_CODES_ALLOWED: u32 = 8;
const WRONG_JOIN_CODES_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);

fn may_try_join_code(user_id: &str) -> bool {
    let mut wrong = WRONG_JOIN_CODES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    wrong.retain(|_, (since, _)| since.elapsed() < WRONG_JOIN_CODES_WINDOW);
    wrong.get(user_id).is_none_or(|(_, count)| *count < WRONG_JOIN_CODES_ALLOWED)
}

fn note_wrong_join_code(user_id: &str) {
    let mut wrong = WRONG_JOIN_CODES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = wrong.entry(user_id.to_string()).or_insert((std::time::Instant::now(), 0));
    entry.1 += 1;
}

fn invite_matches(expected: Option<&str>, offered: Option<&str>) -> bool {
    let (Some(expected), Some(offered)) = (expected, offered) else {
        return false;
    };
    // Compared without stopping at the first difference.
    expected.len() == offered.len()
        && expected
            .bytes()
            .zip(offered.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

// ---- Contracts ----

pub async fn create_contract(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Json(payload): Json<CreateContractRequest>,
) -> Result<Json<ContractResponse>, AppError> {
    require_member(&state, &payload.session_id, &user_id).await?;

    let id = Uuid::new_v4().to_string();
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO contracts (id, session_id, owner_id, name, content, version, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(&id)
    .bind(&payload.session_id)
    .bind(&user_id)
    .bind(&payload.name)
    .bind(&payload.content)
    .bind(now)
    .bind(now)
    .execute(&state.pool)
    .await?;

    let contract = Contract {
        id,
        session_id: payload.session_id.clone(),
        owner_id: user_id.clone(),
        name: payload.name,
        content: payload.content,
        version: 1,
        created_at: now,
        updated_at: now,
    };

    broadcast_delta(
        &state,
        "contract_created",
        &payload.session_id,
        &user_id,
        serde_json::to_value(&contract).unwrap(),
    )
    .await;

    Ok(Json(ContractResponse { contract }))
}

pub async fn update_contract(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path(contract_id): Path<String>,
    Json(payload): Json<UpdateContractRequest>,
) -> Result<Json<ContractResponse>, AppError> {
    let existing: Contract = sqlx::query_as("SELECT * FROM contracts WHERE id = ?")
        .bind(&contract_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::NotFound("contract not found".into()))?;

    require_member(&state, &existing.session_id, &user_id).await?;

    let name = payload.name.unwrap_or(existing.name);
    let content = payload.content.unwrap_or(existing.content);
    let version = existing.version + 1;
    let now = Utc::now();

    sqlx::query(
        "UPDATE contracts SET name = ?, content = ?, version = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&name)
    .bind(&content)
    .bind(version)
    .bind(now)
    .bind(&contract_id)
    .execute(&state.pool)
    .await?;

    let contract = Contract {
        id: contract_id,
        session_id: existing.session_id.clone(),
        owner_id: existing.owner_id,
        name,
        content,
        version,
        created_at: existing.created_at,
        updated_at: now,
    };

    broadcast_delta(
        &state,
        "contract_updated",
        &existing.session_id,
        &user_id,
        serde_json::to_value(&contract).unwrap(),
    )
    .await;

    Ok(Json(ContractResponse { contract }))
}

pub async fn list_contracts(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<Contract>>, AppError> {
    require_member(&state, &query.session_id, &user_id).await?;

    let contracts: Vec<Contract> = sqlx::query_as("SELECT * FROM contracts WHERE session_id = ?")
        .bind(&query.session_id)
        .fetch_all(&state.pool)
        .await?;

    Ok(Json(contracts))
}

// ---- Intents ----

pub async fn create_intent(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Json(payload): Json<CreateIntentRequest>,
) -> Result<Json<IntentResponse>, AppError> {
    require_member(&state, &payload.session_id, &user_id).await?;

    let id = Uuid::new_v4().to_string();
    let now = Utc::now();

    sqlx::query(
        "INSERT INTO intents (id, session_id, user_id, description, status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'active', ?, ?)",
    )
    .bind(&id)
    .bind(&payload.session_id)
    .bind(&user_id)
    .bind(&payload.description)
    .bind(now)
    .bind(now)
    .execute(&state.pool)
    .await?;

    let intent = Intent {
        id,
        session_id: payload.session_id.clone(),
        user_id: user_id.clone(),
        description: payload.description,
        status: "active".to_string(),
        created_at: now,
        updated_at: now,
    };

    broadcast_delta(
        &state,
        "intent_created",
        &payload.session_id,
        &user_id,
        serde_json::to_value(&intent).unwrap(),
    )
    .await;

    Ok(Json(IntentResponse { intent }))
}

pub async fn update_intent(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path(intent_id): Path<String>,
    Json(payload): Json<UpdateIntentRequest>,
) -> Result<Json<IntentResponse>, AppError> {
    let existing: Intent = sqlx::query_as("SELECT * FROM intents WHERE id = ?")
        .bind(&intent_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::NotFound("intent not found".into()))?;

    require_member(&state, &existing.session_id, &user_id).await?;

    let description = payload.description.unwrap_or(existing.description);
    let status = payload.status.unwrap_or(existing.status);
    let now = Utc::now();

    sqlx::query("UPDATE intents SET description = ?, status = ?, updated_at = ? WHERE id = ?")
        .bind(&description)
        .bind(&status)
        .bind(now)
        .bind(&intent_id)
        .execute(&state.pool)
        .await?;

    let intent = Intent {
        id: intent_id,
        session_id: existing.session_id.clone(),
        user_id: existing.user_id,
        description,
        status,
        created_at: existing.created_at,
        updated_at: now,
    };

    broadcast_delta(
        &state,
        "intent_updated",
        &existing.session_id,
        &user_id,
        serde_json::to_value(&intent).unwrap(),
    )
    .await;

    Ok(Json(IntentResponse { intent }))
}

pub async fn list_intents(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<Intent>>, AppError> {
    require_member(&state, &query.session_id, &user_id).await?;

    let intents: Vec<Intent> = sqlx::query_as("SELECT * FROM intents WHERE session_id = ?")
        .bind(&query.session_id)
        .fetch_all(&state.pool)
        .await?;

    Ok(Json(intents))
}

// ---- Execution Plans ----

pub async fn create_plan(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Json(payload): Json<CreatePlanRequest>,
) -> Result<Json<PlanResponse>, AppError> {
    require_member(&state, &payload.session_id, &user_id).await?;

    let id = Uuid::new_v4().to_string();
    let now = Utc::now();
    // Snapshot every synced file at this moment, not just the free-text
    // description — this is what makes "approve"/"restore" operate on the
    // actual code state instead of a note about it. `files` being a plain
    // JSON column (not a new table per file) keeps a snapshot atomic: one
    // row read back is the whole state, nothing to join or go stale.
    // Kept as chunk lists in the encrypted store, not a plain copy.
    let files = {
        let mut conn = state.pool.acquire().await?;
        crate::history::snapshot_save(&mut conn, &payload.session_id, &state.hub.get_all_files(&payload.session_id).await)
            .await?
    };

    sqlx::query(
        "INSERT INTO execution_plans (id, session_id, author_id, content, status, files, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'pending', ?, ?, ?)",
    )
    .bind(&id)
    .bind(&payload.session_id)
    .bind(&user_id)
    .bind(&payload.content)
    .bind(&files)
    .bind(now)
    .bind(now)
    .execute(&state.pool)
    .await?;

    let plan = ExecutionPlan {
        id,
        session_id: payload.session_id.clone(),
        author_id: user_id.clone(),
        content: payload.content,
        status: "pending".to_string(),
        reviewed_by: None,
        review_note: None,
        files: Some(files),
        // Every plan created through this HTTP path is a reference
        // proposal — `kind` defaults to 'reference' at the DB level too
        // (see the migration), this just mirrors that on the struct this
        // handler hands back. Triage reports are inserted directly by
        // `agent::run_triage_job`, not through this endpoint.
        kind: "reference".to_string(),
        created_at: now,
        updated_at: now,
    };

    state
        .hub
        .broadcast(
            &plan.session_id,
            &json!({
                "type": "plan_submitted",
                "data": serde_json::to_value(&plan).unwrap(),
                "author_id": user_id,
                "timestamp": now,
            }),
        )
        .await;

    Ok(Json(PlanResponse {
        status: plan.status.clone(),
        plan,
    }))
}

pub async fn approve_plan(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path(plan_id): Path<String>,
) -> Result<Json<PlanResponse>, AppError> {
    let existing: ExecutionPlan = sqlx::query_as("SELECT * FROM execution_plans WHERE id = ?")
        .bind(&plan_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::NotFound("plan not found".into()))?;

    require_session_owner(&state, &existing.session_id, &user_id).await?;

    let now = Utc::now();
    sqlx::query(
        "UPDATE execution_plans SET status = 'approved', reviewed_by = ?, review_note = NULL, updated_at = ? WHERE id = ?",
    )
    .bind(&user_id)
    .bind(now)
    .bind(&plan_id)
    .execute(&state.pool)
    .await?;

    let plan = ExecutionPlan {
        status: "approved".to_string(),
        reviewed_by: Some(user_id.clone()),
        review_note: None,
        updated_at: now,
        ..existing
    };

    // Approval is what makes a *reference* plan's content the live
    // reference doc — this is the owner-authority gate every path that
    // wants to update the shared reference now goes through (see ws.rs's
    // handling of "@agent blueprint" and the client's BYOK
    // generate-reference flow), rather than any session member being able
    // to overwrite it directly. A 'triage' plan's content is a report
    // about many files, not a document meant to replace the reference
    // doc — approving one just acknowledges it (the status update above),
    // it must never land in `blueprint`.
    if plan.kind == "reference" {
        state.hub.set_blueprint(&plan.session_id, plan.content.clone()).await;
        state
            .hub
            .broadcast(
                &plan.session_id,
                &json!({"type": "blueprint_update", "content": plan.content}),
            )
            .await;
    }

    state
        .hub
        .broadcast(
            &plan.session_id,
            &json!({
                "type": "plan_approved",
                "plan_id": plan.id,
                "reviewed_by": user_id,
                "timestamp": now,
            }),
        )
        .await;

    Ok(Json(PlanResponse {
        status: plan.status.clone(),
        plan,
    }))
}

pub async fn reject_plan(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path(plan_id): Path<String>,
    Json(payload): Json<RejectPlanRequest>,
) -> Result<Json<PlanResponse>, AppError> {
    let existing: ExecutionPlan = sqlx::query_as("SELECT * FROM execution_plans WHERE id = ?")
        .bind(&plan_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::NotFound("plan not found".into()))?;

    require_session_owner(&state, &existing.session_id, &user_id).await?;

    let now = Utc::now();
    sqlx::query(
        "UPDATE execution_plans SET status = 'rejected', reviewed_by = ?, review_note = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&user_id)
    .bind(&payload.note)
    .bind(now)
    .bind(&plan_id)
    .execute(&state.pool)
    .await?;

    let plan = ExecutionPlan {
        status: "rejected".to_string(),
        reviewed_by: Some(user_id.clone()),
        review_note: payload.note.clone(),
        updated_at: now,
        ..existing
    };

    state
        .hub
        .broadcast(
            &plan.session_id,
            &json!({
                "type": "plan_rejected",
                "plan_id": plan.id,
                "reviewed_by": user_id,
                "note": payload.note,
                "timestamp": now,
            }),
        )
        .await;

    Ok(Json(PlanResponse {
        status: plan.status.clone(),
        plan,
    }))
}

pub async fn list_plans(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<ExecutionPlan>>, AppError> {
    require_member(&state, &query.session_id, &user_id).await?;

    let plans: Vec<ExecutionPlan> =
        sqlx::query_as("SELECT * FROM execution_plans WHERE session_id = ?")
            .bind(&query.session_id)
            .fetch_all(&state.pool)
            .await?;

    Ok(Json(plans))
}

/// Restores a session's live files to exactly what a given plan snapshotted
/// — the "finalize/version" layer's restore step, with no Git/GitHub
/// involved. Owner-only, same as approve/reject: this overwrites what
/// everyone in the session currently sees, so it needs the same authority
/// as accepting a change in the first place, not just session membership.
/// Nothing is destructively lost by restoring an old plan: every prior plan
/// row stays in `execution_plans` untouched, so restoring is just "make
/// this earlier, already-recorded state current again," not a delete.
pub async fn restore_plan(
    State(state): State<AppState>,
    Extension(AuthUser(user_id)): Extension<AuthUser>,
    Path(plan_id): Path<String>,
) -> Result<Json<PlanResponse>, AppError> {
    let plan: ExecutionPlan = sqlx::query_as("SELECT * FROM execution_plans WHERE id = ?")
        .bind(&plan_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| AppError::NotFound("plan not found".into()))?;

    require_session_owner(&state, &plan.session_id, &user_id).await?;

    let files: HashMap<String, String> = match plan.files.as_deref() {
        Some(json) => {
            let mut conn = state.pool.acquire().await?;
            crate::history::snapshot_load(&mut conn, &plan.session_id, json)
                .await
                .map_err(|error| AppError::Internal(format!("couldn't read the plan's snapshot: {error}")))?
        }
        None => HashMap::new(),
    };

    for (path, content) in &files {
        state.hub.restore_file(&plan.session_id, path.clone(), content.clone()).await;
    }

    state
        .hub
        .broadcast(
            &plan.session_id,
            &json!({
                "type": "files_restored",
                "plan_id": plan.id,
                "restored_by": user_id,
                "paths": files.keys().collect::<Vec<_>>(),
                "timestamp": Utc::now(),
            }),
        )
        .await;

    Ok(Json(PlanResponse { status: plan.status.clone(), plan }))
}

#[cfg(test)]
mod invite_tests {
    use super::*;

    #[test]
    fn joining_needs_the_exact_secret() {
        assert!(invite_matches(Some("abc123"), Some("abc123")));
        assert!(!invite_matches(Some("abc123"), Some("abc124")));
        assert!(!invite_matches(Some("abc123"), Some("abc")));
        assert!(!invite_matches(Some("abc123"), None));
        assert!(!invite_matches(None, Some("abc123")));
        assert_eq!(invite_code("id", Some("secret")), "id.secret");
        // A join code is six clear characters, however it's typed.
        let code = new_join_code();
        assert_eq!(code.len(), 6);
        assert_eq!(normalize_join_code(&shown_join_code(&code).to_lowercase()), Some(code.clone()));
        assert_eq!(normalize_join_code("k7q f3m"), Some("K7QF3M".to_string()));
        assert_eq!(normalize_join_code("K7Q-F3"), None, "too short");
        assert_eq!(normalize_join_code("K7QF3-MXP2A"), None, "the old long kind");
        assert_eq!(normalize_join_code("K7QF3O"), None, "O isn't used");
        // A few wrong codes are typos; many are guessing, and are stopped.
        for _ in 0..WRONG_JOIN_CODES_ALLOWED {
            assert!(may_try_join_code("guesser"));
            note_wrong_join_code("guesser");
        }
        assert!(!may_try_join_code("guesser"));
        assert!(may_try_join_code("someone else"));
    }

    #[tokio::test]
    async fn an_invite_only_gets_someone_as_far_as_the_owners_answer() {
        let directory = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", directory.path().join("test.db").display());
        let pool = crate::db::init_pool(&url).await.unwrap();
        for user in ["owner", "guest", "stranger"] {
            sqlx::query("INSERT INTO users (id, email, password_hash, created_at) VALUES (?, ?, 'h', 'now')")
                .bind(user)
                .bind(format!("{user}@x"))
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO sessions (id, name, owner_id, created_at, has_leader, goal, invite_token) \
             VALUES ('s', 'n', 'owner', 'now', 0, '', 'secret')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let state = crate::test_state(pool.clone());
        let join = |user: &'static str| {
            let state = state.clone();
            async move {
                join_session(
                    State(state),
                    Extension(AuthUser(user.to_string())),
                    Path("s".to_string()),
                    Some(Json(JoinSessionRequest { invite: Some("secret".to_string()) })),
                )
                .await
            }
        };
        let answer = |user: &'static str, requester: &'static str, approve: bool| {
            let state = state.clone();
            async move {
                answer_join_request(
                    State(state),
                    Extension(AuthUser(user.to_string())),
                    Path(("s".to_string(), requester.to_string())),
                    Json(AnswerJoinRequest { approve }),
                )
                .await
            }
        };
        let is_member = |user: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT user_id FROM session_members WHERE session_id = 's' AND user_id = ?")
                    .bind(user)
                    .fetch_optional(&pool)
                    .await
                    .unwrap()
                    .is_some()
            }
        };

        assert!(join("guest").await.unwrap().0.pending);
        assert!(!is_member("guest").await, "a valid invite alone doesn't make a member");
        assert_eq!(pending_join_requests(&pool, "s").await[0].email, "guest@x");

        assert!(answer("guest", "guest", true).await.is_err(), "people can't approve themselves");
        assert!(!is_member("guest").await);

        let _ = answer("owner", "guest", true).await.unwrap();
        assert!(is_member("guest").await);
        assert!(!join("guest").await.unwrap().0.pending);

        let _ = join("stranger").await.unwrap();
        let _ = answer("owner", "stranger", false).await.unwrap();
        assert!(!is_member("stranger").await);
        assert!(join("stranger").await.is_err(), "declined stays declined");
        assert!(pending_join_requests(&pool, "s").await.is_empty());
    }
}
